//! Undo Claude Code auto-memory writes from turns removed by a rollback.
//!
//! Claude Code's auto-memory lives under `<claude-config>/projects/<project>/memory/` outside the
//! workspace and is read by every later session. Because it is written with ordinary Write/Edit
//! tool calls, the transcript records each write's prior content.

use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaudeAutoMemoryRestore {
    pub file_path: String,
    /// What the newest removed write left on disk; anything else means another session wrote since.
    pub expected: String,
    /// The content before the oldest removed write, or `None` when that write created the file.
    pub restore: Option<String>,
}

struct FileWrite {
    file_path: String,
    before: Option<String>,
    after: String,
}

fn file_write(result: &Value) -> Option<FileWrite> {
    let file_path = result.get("filePath")?.as_str()?.to_owned();
    let original_file = result.get("originalFile")?;
    let before = if original_file.is_null() {
        None
    } else {
        Some(original_file.as_str()?.to_owned())
    };
    if let Some(written) = result.get("content").and_then(Value::as_str) {
        return Some(FileWrite {
            file_path,
            before,
            after: written.to_owned(),
        });
    }
    let before_str = before.as_deref()?;
    let old_string = result.get("oldString").and_then(Value::as_str)?;
    let new_string = result.get("newString").and_then(Value::as_str)?;
    let replace_all = result.get("replaceAll").and_then(Value::as_bool) == Some(true);
    let after = if replace_all {
        before_str.replace(old_string, new_string)
    } else {
        before_str.replacen(old_string, new_string, 1)
    };
    Some(FileWrite {
        file_path,
        before,
        after,
    })
}

/// Claude Code stamps a note's frontmatter `modified:` line on every write, after the content the
/// transcript records.
fn without_modified_stamp(content: &str) -> String {
    if !content.starts_with("---\n") {
        return content.to_owned();
    }
    let Some(rel_end) = content[3..].find("\n---") else {
        return content.to_owned();
    };
    let end = 3 + rel_end;
    let frontmatter = &content[..end];
    let mut out = String::with_capacity(content.len());
    for (idx, line) in frontmatter.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start_matches([' ', '\t']);
        if !trimmed.starts_with("modified:") {
            out.push_str(line);
        }
    }
    out.push_str(&content[end..]);
    out
}

pub(crate) fn is_unchanged_since_removed_write(
    current: Option<&str>,
    restore: &ClaudeAutoMemoryRestore,
) -> bool {
    current.is_some_and(|text| {
        without_modified_stamp(text) == without_modified_stamp(&restore.expected)
    })
}

/// Walks the active branch from `head_uuid` back to `cursor_uuid` (exclusive; `None` walks to the
/// session start) and returns how to undo the memory writes on it.
pub(crate) fn claude_auto_memory_restores(
    transcript_lines: &[&str],
    head_uuid: Option<&str>,
    cursor_uuid: Option<&str>,
    is_memory_path: impl Fn(&str) -> bool,
) -> Vec<ClaudeAutoMemoryRestore> {
    let mut entries: HashMap<String, Value> = HashMap::new();
    let mut last_uuid: Option<String> = None;
    for line in transcript_lines {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(uuid) = entry.get("uuid").and_then(Value::as_str) else {
            continue;
        };
        last_uuid = Some(uuid.to_owned());
        entries.insert(uuid.to_owned(), entry);
    }

    let mut removed: Vec<FileWrite> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut current_uuid = head_uuid.map(str::to_owned).or(last_uuid);
    while let Some(uuid) = current_uuid.clone() {
        if cursor_uuid == Some(uuid.as_str()) || !visited.insert(uuid.clone()) {
            break;
        }
        let Some(entry) = entries.get(&uuid) else {
            break;
        };
        if let Some(result) = entry.get("toolUseResult")
            && let Some(write) = file_write(result)
            && is_memory_path(&write.file_path)
        {
            removed.push(write);
        }
        current_uuid = entry
            .get("parentUuid")
            .and_then(Value::as_str)
            .or_else(|| entry.get("logicalParentUuid").and_then(Value::as_str))
            .map(str::to_owned);
    }
    // Without reaching the cursor the walk cannot tell removed turns from kept ones.
    if cursor_uuid.is_some() && current_uuid.as_deref() != cursor_uuid {
        return Vec::new();
    }

    let mut order: Vec<String> = Vec::new();
    let mut restores: HashMap<String, ClaudeAutoMemoryRestore> = HashMap::new();
    // Another session wrote between two removed writes; undo only the removed writes after it.
    let mut interleaved: HashSet<String> = HashSet::new();
    for write in removed {
        if interleaved.contains(&write.file_path) {
            continue;
        }
        if let Some(newer) = restores.get(&write.file_path) {
            let matches_prior = newer.restore.as_deref().is_some_and(|prior| {
                without_modified_stamp(prior) == without_modified_stamp(&write.after)
            });
            if !matches_prior {
                interleaved.insert(write.file_path);
                continue;
            }
            let expected = newer.expected.clone();
            restores.insert(
                write.file_path.clone(),
                ClaudeAutoMemoryRestore {
                    file_path: write.file_path,
                    expected,
                    restore: write.before,
                },
            );
        } else {
            order.push(write.file_path.clone());
            restores.insert(
                write.file_path.clone(),
                ClaudeAutoMemoryRestore {
                    file_path: write.file_path,
                    expected: write.after,
                    restore: write.before,
                },
            );
        }
    }
    order
        .into_iter()
        .filter_map(|path| restores.remove(&path))
        .collect()
}

fn is_projects_memory_path(projects_dir: &Path, file_path: &str) -> bool {
    let resolved_projects = normalize_path(projects_dir);
    let resolved_file = normalize_path(Path::new(file_path));
    let Ok(relative) = resolved_file.strip_prefix(&resolved_projects) else {
        return false;
    };
    let mut components = relative.components();
    let Some(Component::Normal(_project)) = components.next() else {
        return false;
    };
    let Some(Component::Normal(folder)) = components.next() else {
        return false;
    };
    folder == "memory" && components.next().is_some()
}

fn normalize_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Best-effort rollback of auto-memory files written by removed turns. Blocking: call off-runtime.
pub(crate) fn undo_removed_auto_memory_writes(
    projects_dir: &Path,
    native_thread_id: &str,
    head_uuid: Option<&str>,
    cursor_uuid: Option<&str>,
) {
    let Some(transcript_path) = crate::transcript::locate(projects_dir, native_thread_id) else {
        return;
    };
    let Ok(raw) = std::fs::read_to_string(&transcript_path) else {
        return;
    };
    let lines: Vec<&str> = raw.split('\n').collect();
    let restores = claude_auto_memory_restores(&lines, head_uuid, cursor_uuid, |file_path| {
        is_projects_memory_path(projects_dir, file_path)
    });
    for restore in restores {
        let current = std::fs::read_to_string(&restore.file_path).ok();
        if !is_unchanged_since_removed_write(current.as_deref(), &restore) {
            continue;
        }
        let result = match &restore.restore {
            None => std::fs::remove_file(&restore.file_path),
            Some(content) => std::fs::write(&restore.file_path, content),
        };
        if let Err(error) = result {
            eprintln!(
                "conn-provider-claude: failed to roll back auto-memory {}: {error}",
                restore.file_path
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MEMORY: &str = "/home/u/.claude/projects/-repo/memory";

    fn line(uuid: &str, parent_uuid: Option<&str>, tool_use_result: Option<Value>) -> String {
        let mut obj = json!({
            "type": "user",
            "uuid": uuid,
            "parentUuid": parent_uuid,
            "isSidechain": false,
        });
        if let Some(res) = tool_use_result {
            obj["toolUseResult"] = res;
        }
        obj.to_string()
    }

    fn restores(
        lines: &[String],
        cursor_uuid: Option<&str>,
        head_uuid: Option<&str>,
    ) -> Vec<ClaudeAutoMemoryRestore> {
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let prefix = format!("{MEMORY}/");
        claude_auto_memory_restores(&refs, head_uuid, cursor_uuid, |p| p.starts_with(&prefix))
    }

    fn sample_transcript() -> Vec<String> {
        vec![
            line(
                "a",
                None,
                Some(json!({
                    "type": "create",
                    "filePath": format!("{MEMORY}/kept.md"),
                    "content": "kept",
                    "originalFile": null,
                })),
            ),
            line("cursor", Some("a"), None),
            line(
                "b",
                Some("cursor"),
                Some(json!({
                    "type": "create",
                    "filePath": format!("{MEMORY}/MEMORY.md"),
                    "content": "- pineapple\n",
                    "originalFile": null,
                })),
            ),
            line(
                "c",
                Some("b"),
                Some(json!({
                    "type": "update",
                    "filePath": "/repo/a.txt",
                    "content": "alpha\nbeta\n",
                    "originalFile": "alpha\n",
                })),
            ),
            line(
                "d",
                Some("c"),
                Some(json!({
                    "filePath": format!("{MEMORY}/MEMORY.md"),
                    "oldString": "pineapple",
                    "newString": "mango",
                    "originalFile": "- pineapple\n",
                })),
            ),
            line(
                "e",
                Some("d"),
                Some(json!({
                    "type": "update",
                    "filePath": format!("{MEMORY}/kept.md"),
                    "content": "kept, then pineapple",
                    "originalFile": "kept",
                })),
            ),
            "not json".to_owned(),
        ]
    }

    #[test]
    fn undoes_only_memory_writes_after_cursor_back_to_prior_state() {
        let transcript = sample_transcript();
        assert_eq!(
            restores(&transcript, Some("cursor"), None),
            vec![
                ClaudeAutoMemoryRestore {
                    file_path: format!("{MEMORY}/kept.md"),
                    expected: "kept, then pineapple".to_owned(),
                    restore: Some("kept".to_owned()),
                },
                ClaudeAutoMemoryRestore {
                    file_path: format!("{MEMORY}/MEMORY.md"),
                    expected: "- mango\n".to_owned(),
                    restore: None,
                },
            ]
        );
    }

    #[test]
    fn walks_whole_active_branch_for_thread_start_reset() {
        let transcript = sample_transcript();
        let got: Vec<Option<String>> = restores(&transcript, None, None)
            .into_iter()
            .map(|r| r.restore)
            .collect();
        assert_eq!(got, vec![None, None]);
    }

    #[test]
    fn follows_pinned_head_instead_of_rolled_back_branch() {
        let mut abandoned = sample_transcript();
        abandoned.push(line(
            "x",
            Some("a"),
            Some(json!({
                "type": "create",
                "filePath": format!("{MEMORY}/other.md"),
                "content": "other",
                "originalFile": null,
            })),
        ));
        assert_eq!(restores(&abandoned, Some("cursor"), Some("e")).len(), 2);
        assert!(restores(&abandoned, Some("cursor"), None).is_empty());
    }

    #[test]
    fn ignores_modified_stamp_claude_adds_to_note_but_not_other_changes() {
        let restore = ClaudeAutoMemoryRestore {
            file_path: format!("{MEMORY}/note.md"),
            expected: "---\nmetadata:\n  modified: 2026-01-01T00:00:00Z\n---\npineapple\n"
                .to_owned(),
            restore: None,
        };
        let stamped = "---\nmetadata:\n  modified: 2026-01-01T00:00:09Z\n---\npineapple\n";
        assert!(is_unchanged_since_removed_write(Some(stamped), &restore));
        assert!(!is_unchanged_since_removed_write(
            Some(&stamped.replace("pineapple", "mango")),
            &restore,
        ));
        assert!(!is_unchanged_since_removed_write(None, &restore));
        let body = ClaudeAutoMemoryRestore {
            expected: "pineapple\nmodified: false\n".to_owned(),
            ..restore
        };
        assert!(!is_unchanged_since_removed_write(
            Some("pineapple\nmodified: true\n"),
            &body,
        ));
    }

    #[test]
    fn keeps_another_sessions_write_that_landed_between_two_removed_writes() {
        let interleaved = vec![
            line("cursor", None, None),
            line(
                "a",
                Some("cursor"),
                Some(json!({
                    "type": "update",
                    "filePath": format!("{MEMORY}/MEMORY.md"),
                    "content": "a",
                    "originalFile": "old",
                })),
            ),
            line(
                "b",
                Some("a"),
                Some(json!({
                    "type": "update",
                    "filePath": format!("{MEMORY}/MEMORY.md"),
                    "content": "c",
                    "originalFile": "b",
                })),
            ),
        ];
        assert_eq!(
            restores(&interleaved, Some("cursor"), None),
            vec![ClaudeAutoMemoryRestore {
                file_path: format!("{MEMORY}/MEMORY.md"),
                expected: "c".to_owned(),
                restore: Some("b".to_owned()),
            }]
        );
    }
}
