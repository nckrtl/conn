//! Check a warm query's last emitted messages against recent root transcript entries.
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// `claudeTranscriptState(...) === "conversation"`: a transcript of `native` in any project
/// under `projects` holds a user or assistant line, so Claude can resume it. A metadata-only,
/// unreadable or missing transcript does not count. Blocking: call it off the runtime thread.
pub(super) fn has_conversation(projects: &Path, native: &str) -> bool {
    if native.is_empty()
        || !native
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return false;
    }
    let Ok(projects) = std::fs::read_dir(projects) else {
        return false;
    };
    let name = format!("{native}.jsonl");
    projects.flatten().any(|project| {
        let Ok(file) = File::open(project.path().join(&name)) else {
            return false;
        };
        BufReader::new(file)
            .split(b'\n')
            .map_while(Result::ok)
            .any(|line| {
                serde_json::from_slice::<Value>(&line)
                    .is_ok_and(|row| matches!(row["type"].as_str(), Some("user" | "assistant")))
            })
    })
}

pub(super) fn locate(root: &Path, native: &str) -> Option<PathBuf> {
    if native.is_empty()
        || !native
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let name = format!("{native}.jsonl");
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path().join(&name);
            let meta = path.metadata().ok()?;
            meta.is_file().then_some((meta.modified().ok()?, path))
        })
        .max_by_key(|(mtime, _)| *mtime)
        .map(|(_, path)| path)
}

pub(super) fn extended(root: &Path, native: &str, emitted: &VecDeque<String>) -> Option<bool> {
    if emitted.is_empty() {
        return None;
    }
    let path = locate(root, native)?;
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    for cap in [2 * 1024 * 1024, 32 * 1024 * 1024] {
        let start = size.saturating_sub(cap);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(size - start)
            .read_to_end(&mut bytes)
            .ok()?;
        let mut lines = bytes.split(|b| *b == b'\n');
        lines.next_back();
        if start != 0 {
            lines.next();
        }
        let mut unseen = None;
        let mut refusal = false;
        for line in lines {
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if !matches!(row["type"].as_str(), Some("user" | "assistant"))
                || row["message"]["content"].is_null()
            {
                continue;
            }
            let Some(uuid) = row["uuid"].as_str() else {
                continue;
            };
            if emitted.iter().any(|id| id == uuid) {
                unseen = Some(false);
                refusal = false;
                continue;
            }
            if unseen.is_none()
                || row["isMeta"] == true
                || row["isSidechain"] == true
                || row["isCompactSummary"] == true
            {
                continue;
            }
            let content = &row["message"]["content"];
            let interrupted = |text: &str| {
                matches!(
                    text,
                    "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
                )
            };
            let stop = row["type"] == "user"
                && (content.as_str().is_some_and(interrupted)
                    || content.as_array().is_some_and(|v| {
                        !v.is_empty()
                            && v.iter()
                                .all(|b| b["text"].as_str().is_some_and(interrupted))
                    }));
            if stop {
                refusal = false;
                continue;
            }
            if row["type"] == "user"
                && content.as_array().is_some_and(|v| {
                    !v.is_empty()
                        && v.iter().all(|b| {
                            b["type"] == "tool_result"
                                && b["is_error"] == true
                                && b["content"].as_str().is_some_and(|s| {
                                    s.starts_with(
                                        "The user doesn't want to proceed with this tool use.",
                                    )
                                })
                        })
                })
            {
                refusal = true;
                continue;
            }
            unseen = Some(true);
        }
        if let Some(unseen) = unseen {
            return Some(unseen || refusal);
        }
        if start == 0 {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_transcript_with_a_message_holds_a_conversation() {
        let root =
            std::env::temp_dir().join(format!("conn-transcript-state-{}", conn_support::uuid_v4()));
        let projects = root.join("projects");
        assert!(!has_conversation(&projects, "abc"), "no projects folder");
        std::fs::create_dir_all(projects.join("a")).unwrap();
        std::fs::create_dir_all(projects.join("b")).unwrap();
        std::fs::write(projects.join("stray.txt"), "").unwrap();
        std::fs::write(
            projects.join("a/abc.jsonl"),
            "{\"type\":\"summary\"}\nnot json\n",
        )
        .unwrap();
        assert!(!has_conversation(&projects, "abc"), "metadata only");
        std::fs::write(projects.join("b/abc.jsonl"), "{\"type\":\"assistant\"}").unwrap();
        assert!(has_conversation(&projects, "abc"), "any copy counts");
        assert!(!has_conversation(&projects, "other"));
        assert!(!has_conversation(&projects, "../b/abc"), "not a native id");
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn only_a_new_root_message_after_a_known_anchor_restarts_the_query() {
        let root =
            std::env::temp_dir().join(format!("conn-transcript-{}", conn_support::uuid_v4()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let entry = |id: &str| json!({"type":"user","uuid":id,"message":{"content":"test"}});
        let mut external = entry("external");
        external["isSidechain"] = json!(true);
        let mut lines = vec![entry("old"), entry("seen"), external];
        let emitted = VecDeque::from(["seen".to_owned()]);
        let write = |rows: &[Value]| {
            std::fs::write(
                repo.join("native.jsonl"),
                rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
            )
            .unwrap()
        };
        write(&lines);
        assert_eq!(extended(&root, "native", &emitted), Some(false));
        lines.push(entry("terminal"));
        write(&lines);
        assert_eq!(extended(&root, "native", &emitted), Some(true));
        std::fs::remove_dir_all(root).unwrap();
    }
}
