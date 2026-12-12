//! Read native Antigravity trajectories and child transcripts in an agy app-data folder (a
//! thread's slot, `antigravity_slot`). The `profile` parameters name that folder.
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const STEP_BYTES: i64 = 1024 * 1024;
const SCAN_BYTES: i64 = 8 * STEP_BYTES;
const MAX_ROWS: i64 = 200;
const MAX_MESSAGE_FILES: usize = 8_192;
const MAX_INBOX_DIRECTORY_FILES: usize = 16_384;
const MAX_DETACHED_CHILDREN: usize = 1_024;
const BATCH: &str = "Antigravity subagent batch";
// agy writes one of these to the parent when a server restart or the user's Stop ends every
// subagent and background task. It leaves the stopped children's records ALIVE.
const STOP_NOTICE_REASONS: [&str; 2] = [
    "stopped due to server restart",
    "stopped due to user force cancellation",
];

fn native_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn managed_file(root: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut path = root.canonicalize().ok()?;
    for (n, part) in parts.iter().enumerate() {
        if Path::new(part).components().count() != 1
            || !matches!(
                Path::new(part).components().next(),
                Some(std::path::Component::Normal(_))
            )
        {
            return None;
        }
        path.push(part);
        let stat = path.symlink_metadata().ok()?;
        if stat.is_symlink()
            || if n + 1 == parts.len() {
                !stat.is_file()
            } else {
                !stat.is_dir()
            }
        {
            return None;
        }
    }
    (path.canonicalize().ok()? == path).then_some(path)
}

fn database(profile: &Path, session: &str) -> Option<Connection> {
    if !native_id(session) {
        return None;
    }
    let path = managed_file(profile, &["conversations", &format!("{session}.db")])?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_millis(100))
        .ok()?;
    Some(db)
}

pub(crate) fn last_step(profile: &Path, session: &str) -> Option<i64> {
    database(profile, session)?
        .query_row("SELECT coalesce(max(idx),-1) FROM steps", [], |r| r.get(0))
        .ok()
}

const PLANNER_RESPONSE_STEP_TYPE: i64 = 15;
const DONE_STEP_STATUS: i64 = 3;

fn planner_step_has_tool_calls(bytes: &[u8]) -> Option<bool> {
    Some(!parts(part(bytes, 20)?, 7)?.is_empty())
}

/// Whether the last step after `after` is a DONE `PLANNER_RESPONSE` with no tool calls.
/// A DONE planner step with tool calls still expects tool execution, not turn completion.
pub(crate) fn planner_final(profile: &Path, session: &str, after: i64) -> bool {
    let Some(db) = database(profile, session) else {
        return false;
    };
    let mut columns = HashSet::new();
    if let Ok(mut stmt) = db.prepare("SELECT name FROM pragma_table_info('steps')")
        && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
    {
        for name in rows.flatten() {
            columns.insert(name);
        }
    }
    let has_status = columns.contains("status");
    let has_format = columns.contains("step_format");
    let sql = format!(
        "SELECT idx, step_type, {}, {} FROM steps WHERE idx > ?1 ORDER BY idx DESC LIMIT 1",
        if has_status { "status" } else { "NULL" },
        if has_format { "step_format" } else { "NULL" },
    );
    let Ok(Some((idx, kind, status, format))) = db
        .query_row(&sql, [after], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })
        .optional()
    else {
        return false;
    };
    if kind != PLANNER_RESPONSE_STEP_TYPE || status != Some(DONE_STEP_STATUS) {
        return false;
    }
    if !has_format {
        return true;
    }
    if format != Some(0) {
        return false;
    }
    let Ok(Some(payload)) = db
        .query_row(
            "SELECT step_payload FROM steps WHERE idx = ?1 AND length(step_payload) <= ?2",
            [idx, STEP_BYTES],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
    else {
        return false;
    };
    planner_step_has_tool_calls(&payload) == Some(false)
}

/// A turn that created the file after dispatch also owns its first step.
pub(crate) fn terminal_error(
    profile: &Path,
    session: &str,
    after: i64,
    refusal: bool,
) -> Option<crate::antigravity_outcome::Failure> {
    let db = database(profile, session)?;
    let (kind, bytes): (i64, Option<Vec<u8>>) = db.query_row(
        "SELECT step_type, substr(step_payload, 1, 16384) FROM steps WHERE idx > ?1 ORDER BY idx DESC LIMIT 1",
        [after], |row| Ok((row.get(0)?, row.get(1)?))
    ).optional().ok()??;
    if kind != 17 {
        return None;
    }
    let reached_model: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM steps WHERE idx > ?1 AND step_type = 15)",
            [after],
            |row| row.get(0),
        )
        .ok()?;
    Some(crate::antigravity_outcome::classify(
        &String::from_utf8_lossy(&bytes.unwrap_or_default()),
        refusal,
        reached_model,
        conn_support::time::now_ms(),
    ))
}

fn varint(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}
fn fields(mut data: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut out = Vec::new();
    while !data.is_empty() {
        let tag = varint(&mut data)?;
        let field = tag >> 3;
        if field == 0 {
            return None;
        }
        match tag & 7 {
            0 => {
                varint(&mut data)?;
            }
            1 => data = data.get(8..)?,
            2 => {
                let size = usize::try_from(varint(&mut data)?).ok()?;
                let (v, rest) = data.split_at_checked(size)?;
                data = rest;
                out.push((field, v));
            }
            5 => data = data.get(4..)?,
            _ => return None,
        }
    }
    Some(out)
}
fn parts(data: &[u8], number: u64) -> Option<Vec<&[u8]>> {
    Some(
        fields(data)?
            .into_iter()
            .filter_map(|(f, b)| (f == number).then_some(b))
            .collect(),
    )
}
fn part(data: &[u8], number: u64) -> Option<&[u8]> {
    parts(data, number)?.first().copied()
}
fn text(data: &[u8], number: u64) -> Option<&str> {
    std::str::from_utf8(part(data, number)?).ok()
}

fn planner_ids(db: &Connection, index: i64) -> Option<Vec<String>> {
    let bytes:Vec<u8>=db.query_row("SELECT step_payload FROM steps WHERE idx=?1 AND step_format=0 AND length(step_payload)<=?2",[index,STEP_BYTES],|r|r.get(0)).ok()?;
    Some(
        parts(part(&bytes, 20)?, 7)?
            .into_iter()
            .filter(|c| text(c, 2) == Some("invoke_subagent"))
            .filter_map(|c| text(c, 1).map(str::to_owned))
            .collect(),
    )
}

struct Child {
    role: String,
    prompt: String,
    id: String,
    log: Option<String>,
}
fn decode_record(data: &[u8]) -> Option<(Option<String>, Vec<Child>)> {
    let call = part(data, 5)
        .and_then(|v| part(v, 4))
        .and_then(|v| text(v, 1))
        .map(str::to_owned);
    let invoke = part(data, 143)?;
    let launches = parts(invoke, 9)?;
    let children = parts(invoke, 10)?;
    if launches.len() != children.len() || children.is_empty() || children.len() > 16 {
        return None;
    }
    let children = launches
        .into_iter()
        .zip(children)
        .map(|(launch, child)| {
            let id = text(child, 1)?;
            if !native_id(id) {
                return None;
            }
            Some(Child {
                id: id.to_owned(),
                role: text(launch, 2)?.to_owned(),
                prompt: text(launch, 3)?.to_owned(),
                log: text(child, 2).filter(|s| !s.is_empty()).map(str::to_owned),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((call, children))
}

fn describe(children: &[Child]) -> (String, String) {
    if let [c] = children {
        return (c.role.clone(), c.prompt.clone());
    }
    (
        children
            .iter()
            .map(|c| c.role.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        children
            .iter()
            .map(|c| format!("{}\n{}", c.role, c.prompt))
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

/// Detached workers in recent agy versions live in the parent's subagents directory.
/// Require both the parent descriptor and the launch message addressed to that child.
fn read_json(path: &Path) -> Option<Value> {
    if path.metadata().ok()?.len() > STEP_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(STEP_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > STEP_BYTES as usize {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn managed_dir(root: &Path, parts: &[&str]) -> Option<PathBuf> {
    let mut path = root.canonicalize().ok()?;
    for part in parts {
        path.push(part);
        let stat = path.symlink_metadata().ok()?;
        if stat.is_symlink() || !stat.is_dir() {
            return None;
        }
    }
    (path.canonicalize().ok()? == path).then_some(path)
}

/// Reads one direct file inside an already-verified managed directory without following symlinks.
fn read_managed_child_bytes(
    dir: &Path,
    name: &str,
    max_bytes: u64,
    budget: Option<&mut u64>,
) -> Option<Vec<u8>> {
    if Path::new(name).components().count() != 1
        || !matches!(
            Path::new(name).components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return None;
    }
    let path = dir.join(name);
    let stat = path.symlink_metadata().ok()?;
    if stat.is_symlink() || !stat.is_file() || stat.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || opened.len() > max_bytes {
        return None;
    }
    if let Some(budget) = budget {
        *budget = budget.checked_sub(opened.len())?;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    Some(bytes)
}

fn read_managed_child_json(dir: &Path, name: &str, budget: Option<&mut u64>) -> Option<Value> {
    let bytes = read_managed_child_bytes(dir, name, STEP_BYTES as u64, budget)?;
    serde_json::from_slice(&bytes).ok()
}

fn detached(profile: &Path, session: &str, task: &str) -> Option<Vec<Child>> {
    let parent = ["brain", session, ".system_generated", "subagents"];
    let parent_dir = managed_dir(profile, &parent)?;
    let mut found = Vec::new();
    let mut is_swarm = true;
    let mut children = 0usize;
    let mut budget = SCAN_BYTES as u64;
    for entry in parent_dir.read_dir().ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        let Some(child) = name.strip_suffix(".json").filter(|s| native_id(s)) else {
            continue;
        };
        children += 1;
        if children > MAX_DETACHED_CHILDREN {
            return None;
        }
        let inbox_parts = ["brain", child, ".system_generated", "messages"];
        let Some(inbox_dir) = managed_dir(profile, &inbox_parts) else {
            continue;
        };
        let mut count = 0;
        for message in inbox_dir.read_dir().ok()? {
            let message = message.ok()?;
            let file = message.file_name();
            let file = file.to_str()?;
            if file == "read.json" || !file.ends_with(".json") {
                continue;
            }
            count += 1;
            if count > MAX_MESSAGE_FILES {
                return None;
            }
            let message = read_managed_child_json(&inbox_dir, file, Some(&mut budget))?;
            let meta = &message["sourceMetadata"]["tool"];
            let call = &meta["toolCall"];
            if message["sender"] != session
                || meta["conversationId"]
                    .as_str()
                    .is_some_and(|s| s != session)
                || call["id"] != task
                || !matches!(call["name"].as_str(), Some("invoke_subagent" | "swarm"))
            {
                continue;
            }
            let desc = read_managed_child_json(&parent_dir, name, None)?;
            if desc["conversationId"].as_str().is_some_and(|s| s != child) {
                return None;
            }
            let args: Value = call["argumentsJson"]
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let descriptor = desc["subagentDescriptor"]["role"].as_str().unwrap_or("");
            let label = descriptor
                .strip_prefix("Swarm Worker (")
                .and_then(|v| v.strip_suffix(')'))
                .map(|n| format!("@{n}"));
            let role = label
                .or_else(|| args["Role"].as_str().map(str::to_owned))
                .unwrap_or_else(|| descriptor.into());
            let prompt = args["Prompt"]
                .as_str()
                .or_else(|| message["content"].as_str())
                .unwrap_or("");
            found.push(Child {
                role,
                prompt: prompt.into(),
                id: child.into(),
                log: None,
            });
            is_swarm &= call["name"] == "swarm";
            break;
        }
    }
    if found.is_empty() || found.len() > 1 && !is_swarm {
        return None;
    }
    found.sort_by(|a, b| a.role.cmp(&b.role));
    Some(found)
}

/// `agy` names the model a session ran only on its `PLANNER_RESPONSE` transcript steps.
fn latest_planner_model(data: &[u8]) -> Option<String> {
    for line in data.split(|b| *b == b'\n').rev() {
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if step["type"] == "PLANNER_RESPONSE"
            && let Some(model) = step["model"]
                .as_str()
                .map(str::trim)
                .filter(|m| !m.is_empty())
        {
            return Some(model.to_owned());
        }
    }
    None
}

fn project(profile: &Path, children: Vec<Child>) -> Vec<Value> {
    let cap = (512 * 1024 / children.len()).min(256 * 1024);
    children
        .into_iter()
        .map(|child| {
            let (steps, truncated, model) = transcript(profile, &child, cap)
                .map_or((None, false, None), |(steps, truncated, model)| {
                    (Some(steps), truncated, model)
                });
            json!({
                "conversationId": child.id,
                "role": child.role,
                "prompt": child.prompt,
                "steps": steps,
                "truncated": truncated,
                "model": model,
            })
        })
        .collect()
}

fn query(
    profile: &Path,
    session: &str,
    task: &str,
    launch: &Value,
    siblings: &[Value],
) -> Option<Vec<Value>> {
    if !native_id(session) {
        return None;
    }
    if let Some(children) = detached(profile, session, task) {
        return Some(project(profile, children));
    }
    let db = database(profile, session)?;
    let planner = |id: &str| {
        let (prefix, idx) = id.rsplit_once(':')?;
        let idx = idx.parse::<i64>().ok()?;
        Some(if prefix == session { idx } else { -1 })
    };
    let idx = planner(task);
    let (call, after) = if let Some(idx) = idx {
        if idx < 0 {
            return None;
        }
        let calls = planner_ids(&db, idx)?;
        if calls.len() != 1 {
            return None;
        }
        (calls.into_iter().next(), idx)
    } else {
        (None, -1)
    };
    let mut claimed = Vec::new();
    if call.is_none() {
        for sibling in siblings {
            if launch["title"] == sibling["title"] && launch["prompt"] == sibling["prompt"] {
                return None;
            }
            match planner(sibling["nativeTaskId"].as_str()?) {
                Some(id) if id >= 0 => claimed.extend(planner_ids(&db, id)?),
                None if sibling["title"] == BATCH
                    || sibling["title"]
                        .as_str()
                        .is_some_and(|t| t.contains("[Earlier output truncated]"))
                    || sibling["prompt"]
                        .as_str()
                        .is_some_and(|t| t.contains("[Earlier output truncated]")) =>
                {
                    return None;
                }
                _ => {}
            }
        }
    }
    let (rows,size,largest,unknown):(i64,i64,i64,i64)=db.query_row("SELECT count(*),coalesce(sum(length(step_payload)),0),coalesce(max(length(step_payload)),0),coalesce(sum(step_format!=0),0) FROM steps WHERE step_type=127 AND idx>?1",[after],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).ok()?;
    if rows > MAX_ROWS || size > SCAN_BYTES || largest > STEP_BYTES || unknown > 0 {
        return None;
    }
    let mut statement = db
        .prepare(
            "SELECT step_payload FROM steps WHERE step_type=127 AND idx>?1 ORDER BY idx LIMIT 200",
        )
        .ok()?;
    let mut rows = statement.query([after]).ok()?;
    let mut found = None;
    while let Some(row) = rows.next().ok()? {
        let bytes: Vec<u8> = row.get(0).ok()?;
        let (record, children) = decode_record(&bytes)?;
        let matched = if let Some(call) = &call {
            record.as_ref() == Some(call)
        } else {
            let (title, prompt) = describe(&children);
            !record.as_ref().is_some_and(|r| claimed.contains(r))
                && launch["title"] == title
                && launch["prompt"] == prompt
        };
        if matched && found.replace(children).is_some() {
            return None;
        }
    }
    let children = found?;
    Some(project(profile, children))
}

fn transcript(
    profile: &Path,
    child: &Child,
    cap: usize,
) -> Option<(Vec<Value>, bool, Option<String>)> {
    let path = managed_file(
        profile,
        &[
            "brain",
            &child.id,
            ".system_generated",
            "logs",
            "transcript.jsonl",
        ],
    )?;
    if let Some(uri) = &child.log
        && Path::new(uri.strip_prefix("file://")?)
            .canonicalize()
            .ok()?
            != path
    {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(cap as u64);
    f.seek(SeekFrom::Start(start.saturating_sub(1))).ok()?;
    let mut bytes = Vec::new();
    f.take(cap as u64 + 1).read_to_end(&mut bytes).ok()?;
    let data = if start > 0 {
        bytes
            .iter()
            .position(|b| *b == b'\n')
            .and_then(|i| bytes.get(i + 1..))
            .unwrap_or(&[])
    } else {
        &bytes
    };
    let mut steps = Vec::new();
    for line in data.split(|b| *b == b'\n') {
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let (Some(index), Some(kind)) = (step["step_index"].as_u64(), step["type"].as_str()) else {
            continue;
        };
        if index == 0
            && kind == "SYSTEM_MESSAGE"
            && !child.prompt.trim().is_empty()
            && step["content"]
                .as_str()
                .is_some_and(|c| c.contains(child.prompt.trim()))
        {
            continue;
        }
        let bounded = |s: &str, max: usize| {
            let mut chars = s.chars();
            let mut text: String = chars.by_ref().take(max).collect();
            if chars.next().is_some() {
                text.push('…')
            }
            text
        };
        let tools: Vec<_> = step["tool_calls"]
            .as_array()
            .iter()
            .flat_map(|a| a.iter())
            .filter_map(|t| {
                let name = t["name"].as_str()?;
                let mut args = t.get("args").cloned().unwrap_or_else(|| json!({}));
                if let Some(fields) = args.as_object_mut() {
                    for value in fields.values_mut() {
                        if let Some(parsed) =
                            value.as_str().and_then(|s| serde_json::from_str(s).ok())
                        {
                            *value = parsed
                        }
                    }
                }
                Some(json!({"name":name,"input":bounded(&args.to_string(),1000)}))
            })
            .collect();
        steps.push(json!({"index":index,"type":kind,"status":step["status"],"text":step["content"].as_str().or_else(||step["error"].as_str()).map(|s|bounded(s,4000)),"toolCalls":tools}));
    }
    Some((steps, start > 0, latest_planner_model(data)))
}

/// Returns the model reported by each running detached subagent's `PLANNER_RESPONSE` transcript
/// steps, naming a model for a multi-child batch only when all reporting children agree.
pub(crate) fn child_models(profile: &Path, root: &str, ids: &[String]) -> HashMap<String, String> {
    let mut result = HashMap::new();
    if !native_id(root) || ids.is_empty() {
        return result;
    }
    for task_id in ids {
        let Some(children) = detached(profile, root, task_id) else {
            continue;
        };
        let cap = (512 * 1024 / children.len()).min(256 * 1024);
        let mut models = HashSet::new();
        for child in &children {
            if let Some((_, _, Some(model))) = transcript(profile, child, cap) {
                models.insert(model);
            }
        }
        if models.len() == 1
            && let Some(model) = models.into_iter().next()
        {
            result.insert(task_id.clone(), model);
        }
    }
    result
}

pub(crate) fn children(
    profile: &Path,
    session: &str,
    task: &str,
    launch: &Value,
    siblings: &[Value],
) -> Vec<Value> {
    query(profile, session, task, launch, siblings).unwrap_or_default()
}

fn for_each_inbox_message(
    root: &Path,
    session: &str,
    budget: &mut u64,
    mut on_message: impl FnMut(Value),
) -> Option<()> {
    let parts = ["brain", session, ".system_generated", "messages"];
    let Some(dir) = managed_dir(root, &parts) else {
        return Some(());
    };
    let mut count = 0usize;
    for entry in dir.read_dir().ok()? {
        let name = entry.ok()?.file_name();
        let file = name.to_str()?;
        if file == "read.json" || !file.ends_with(".json") {
            continue;
        }
        count += 1;
        if count > MAX_MESSAGE_FILES {
            return None;
        }
        on_message(read_managed_child_json(&dir, file, Some(budget))?);
    }
    Some(())
}

fn inbox(root: &Path, session: &str, budget: &mut u64) -> Option<Vec<Value>> {
    let mut messages = Vec::new();
    for_each_inbox_message(root, session, budget, |msg| messages.push(msg))?;
    Some(messages)
}

fn message_time_ms(message: &Value, missing: i64) -> i64 {
    message["timestamp"]
        .as_str()
        .and_then(conn_support::time::millis_from_iso)
        .unwrap_or(missing)
}

/// A child's idle report quotes its last response, so only a notice that names no child counts.
fn is_stop_notice(message: &Value) -> bool {
    message["sender"] == "system"
        && message["sourceMetadata"]["conversationId"].is_null()
        && message["content"].as_str().is_some_and(|content| {
            content.starts_with("[Notice]")
                && STOP_NOTICE_REASONS
                    .iter()
                    .any(|reason| content.contains(reason))
        })
}

struct ParentInbox {
    reported: HashMap<String, i64>,
    stopped_at: Option<i64>,
}

/// Latest report per child in the parent's inbox (an undated report counts as the latest), and
/// when `agy` last told the parent that it stopped all of its subagents.
fn read_parent_inbox(root: &Path, session: &str, budget: &mut u64) -> Option<ParentInbox> {
    let mut reported: HashMap<String, i64> = HashMap::new();
    let mut stopped_at: Option<i64> = None;
    for_each_inbox_message(root, session, budget, |m| {
        // A child that ends its turn without send_message is reported by the runtime's
        // "has gone idle" notice, which names the child only in its metadata.
        let child_id = if m["sender"] == "system" {
            m["sourceMetadata"]["conversationId"].as_str()
        } else {
            m["sender"].as_str()
        };
        if let Some(child_id) = child_id {
            let time = message_time_ms(&m, i64::MAX);
            reported
                .entry(child_id.to_owned())
                .and_modify(|prev| *prev = (*prev).max(time))
                .or_insert(time);
        }
        if is_stop_notice(&m)
            && let Some(notice_at) = m["timestamp"]
                .as_str()
                .and_then(conn_support::time::millis_from_iso)
        {
            stopped_at = Some(stopped_at.map_or(notice_at, |prev| prev.max(notice_at)));
        }
    })?;
    Some(ParentInbox {
        reported,
        stopped_at,
    })
}

/// A reported child is at work again once the parent writes to it (e.g. `send_message`) after its report.
fn instructed_since_report(
    reported: &HashMap<String, i64>,
    child_id: &str,
    child_inbox: &[Value],
    root: &str,
) -> bool {
    let Some(&last_report) = reported.get(child_id) else {
        return true;
    };
    child_inbox
        .iter()
        .any(|msg| msg["sender"] == root && message_time_ms(msg, i64::MIN) > last_report)
}

fn read_last_transcript_line(profile: &Path, session: &str) -> Option<Value> {
    let path = managed_file(
        profile,
        &[
            "brain",
            session,
            ".system_generated",
            "logs",
            "transcript.jsonl",
        ],
    )?;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    for cap in [65536u64, STEP_BYTES as u64] {
        let start = len.saturating_sub(cap);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        (&mut file).take(cap).read_to_end(&mut bytes).ok()?;
        while matches!(bytes.last(), Some(b'\r' | b'\n')) {
            bytes.pop();
        }
        let newline = bytes.iter().rposition(|b| *b == b'\n');
        if start > 0 && newline.is_none() {
            continue;
        }
        return serde_json::from_slice(&bytes[newline.map_or(0, |i| i + 1)..]).ok();
    }
    None
}

/// Whether a high-priority message waits unread; `None` when the inbox cannot be read in full.
fn read_unread_waking_inbox_message(profile: &Path, session: &str) -> Option<bool> {
    let parts = ["brain", session, ".system_generated", "messages"];
    let Some(dir) = managed_dir(profile, &parts) else {
        return Some(false);
    };
    let mut entries = Vec::new();
    let mut has_read_json = false;
    for item in dir.read_dir().ok()? {
        let item = item.ok()?;
        let name = item.file_name();
        let name = name.to_str()?.to_owned();
        if name == "read.json" {
            has_read_json = true;
            continue;
        }
        if name.ends_with(".json") {
            entries.push(name);
            if entries.len() > MAX_INBOX_DIRECTORY_FILES {
                return None;
            }
        }
    }
    if entries.is_empty() {
        return Some(false);
    }
    let receipts = if has_read_json {
        read_managed_child_json(&dir, "read.json", None)?
    } else {
        json!({})
    };
    if !receipts.as_object()?.values().all(Value::is_boolean) {
        return None;
    }
    let unread_names: Vec<String> = entries
        .into_iter()
        .filter(|name| {
            name.strip_suffix(".json")
                .is_none_or(|id| receipts[id] != true)
        })
        .collect();
    if unread_names.is_empty() {
        return Some(false);
    }
    if unread_names.len() > MAX_MESSAGE_FILES {
        return None;
    }
    let mut budget = SCAN_BYTES as u64;
    let mut unreadable = false;
    for name in &unread_names {
        let Some(msg) = read_managed_child_json(&dir, name, Some(&mut budget)) else {
            unreadable = true;
            continue;
        };
        if msg["id"].as_str().is_some_and(|id| receipts[id] == true) {
            continue;
        }
        if msg["priority"] == "MESSAGE_PRIORITY_HIGH" {
            return Some(true);
        }
    }
    if unreadable { None } else { Some(false) }
}

/// `agy` keeps a stopped child ALIVE and resumes it only on a waking message, whatever its last
/// step. So a child is stopped when its newest step predates the stop notice and nothing woke it
/// since. `created_at` has whole seconds: a step in the notice's second, or an unreadable record,
/// stays at work.
fn stopped_by_notice(
    profile: &Path,
    child_id: &str,
    child_inbox: &[Value],
    stopped_at: Option<i64>,
) -> bool {
    let Some(stopped_at) = stopped_at else {
        return false;
    };
    let stopped_second = stopped_at.div_euclid(1000) * 1000;
    // A low-priority notice (e.g. its killed task's report) arrives after the stop without waking it.
    let woken_since = child_inbox.iter().any(|message| {
        message["priority"] != "MESSAGE_PRIORITY_LOW"
            && message_time_ms(message, i64::MAX) >= stopped_second
    });
    if woken_since {
        return false;
    }
    let Some(last_step) = read_last_transcript_line(profile, child_id) else {
        return false;
    };
    let Some(step_at) = last_step["created_at"]
        .as_str()
        .and_then(conn_support::time::millis_from_iso)
    else {
        return false;
    };
    if step_at >= stopped_second {
        return false;
    }
    if read_unread_waking_inbox_message(profile, child_id) != Some(false) {
        return false;
    }
    // A wake dequeued between the two reads leaves no unread message but appends a step.
    let Some(step_after_inbox) = read_last_transcript_line(profile, child_id) else {
        return false;
    };
    step_after_inbox["step_index"] == last_step["step_index"]
        && step_after_inbox["type"] == last_step["type"]
        && step_after_inbox["status"] == last_step["status"]
}

pub(crate) fn has_running_detached_children(profile: &Path, root: &str) -> bool {
    !scan_active_children(profile, root, None).is_empty()
}

pub(crate) fn active_children(profile: &Path, root: &str, ids: &[String]) -> Vec<String> {
    if ids.is_empty() {
        return Vec::new();
    }
    scan_active_children(profile, root, Some(ids))
}

fn scan_active_children(profile: &Path, root: &str, ids: Option<&[String]>) -> Vec<String> {
    let inspect = || {
        if !native_id(root) {
            return None;
        }
        let mut budget = SCAN_BYTES as u64;
        let parts = ["brain", root, ".system_generated", "subagents"];
        let dir = managed_dir(profile, &parts)?;
        let swarm = managed_file(
            profile,
            &["brain", root, ".system_generated", "swarm", "members.json"],
        )
        .and_then(|p| read_json(&p))
        .unwrap_or(Value::Null);
        let mut parent_inbox: Option<Option<ParentInbox>> = None;
        let mut matches = HashSet::new();
        let mut count = 0usize;
        for entry in dir.read_dir().ok()? {
            let entry = entry.ok()?;
            let file = entry.file_name();
            let file = file.to_str()?;
            let Some(child) = file.strip_suffix(".json").filter(|c| native_id(c)) else {
                continue;
            };
            count += 1;
            if count > MAX_DETACHED_CHILDREN {
                return None;
            }
            let desc = read_managed_child_json(&dir, file, None)?;
            if desc["state"] == "SUBAGENT_STATE_KILLED" {
                continue;
            }
            let swarm_member = swarm["members"]
                .as_object()
                .and_then(|m| m.values().find(|s| s["conversation_id"] == child));
            if let Some(member) = swarm_member
                && (member["desired_state"] == "KILLED"
                    || member["phase"] == "KILLED"
                    || member["phase"] == "PARKED"
                    || member["phase"] == "STOPPED")
            {
                continue;
            }
            let mut child_messages: Option<Vec<Value>> = None;
            // Swarm workers report board notices into the coordinator inbox while still active;
            // live roster state in members.json takes precedence over historical inbox entries.
            if swarm_member.is_none() {
                let parent = parent_inbox
                    .get_or_insert_with(|| read_parent_inbox(profile, root, &mut budget));
                let Some(parent) = parent.as_ref() else {
                    continue;
                };
                if parent.reported.contains_key(child) {
                    let Some(msgs) = inbox(profile, child, &mut budget) else {
                        continue;
                    };
                    if !instructed_since_report(&parent.reported, child, &msgs, root) {
                        continue;
                    }
                    child_messages = Some(msgs);
                }
                if parent.stopped_at.is_some() {
                    if child_messages.is_none() {
                        child_messages = inbox(profile, child, &mut budget);
                    }
                    if let Some(msgs) = child_messages.as_deref()
                        && stopped_by_notice(profile, child, msgs, parent.stopped_at)
                    {
                        continue;
                    }
                }
            }
            let Some(ids) = ids else {
                matches.insert(child.to_owned());
                continue;
            };
            let direct = format!("swarm:{child}");
            if ids.contains(&direct) {
                matches.insert(direct);
            }
            let msgs = match child_messages {
                Some(msgs) => msgs,
                None => match inbox(profile, child, &mut budget) {
                    Some(msgs) => msgs,
                    None => continue,
                },
            };
            for msg in msgs {
                let meta = &msg["sourceMetadata"]["tool"];
                let call = &meta["toolCall"];
                if msg["sender"] == root
                    && meta["conversationId"].as_str().is_none_or(|s| s == root)
                    && matches!(call["name"].as_str(), Some("invoke_subagent" | "swarm"))
                    && let Some(id) = call["id"].as_str()
                    && ids.iter().any(|s| s == id)
                {
                    matches.insert(id.to_owned());
                }
            }
        }
        Some(matches.into_iter().collect())
    };
    inspect().unwrap_or_default()
}

/// An unread high-priority inbox message or an unconsumed system message in
/// the native trajectory means a reply is due after session/prompt settles.
pub(crate) fn pending_reply(profile: &Path, session: &str) -> bool {
    if !native_id(session) {
        return false;
    }
    if read_unread_waking_inbox_message(profile, session) == Some(true) {
        return true;
    }
    let Some(step) = read_last_transcript_line(profile, session) else {
        return false;
    };
    if step["type"] != "SYSTEM_MESSAGE" {
        return false;
    }
    let text = step["content"].as_str().unwrap_or_default();
    text.contains("priority=MESSAGE_PRIORITY_HIGH")
        || !text.contains("priority=MESSAGE_PRIORITY_LOW")
}

/// The model named on the latest `PLANNER_RESPONSE` since the last user prompt in the tail of
/// the session's `transcript.jsonl`: `agy` reports the model it ran only there, not over ACP.
pub(crate) fn executed_model(profile: &Path, session: &str) -> Option<String> {
    if !native_id(session) {
        return None;
    }
    let path = managed_file(
        profile,
        &[
            "brain",
            session,
            ".system_generated",
            "logs",
            "transcript.jsonl",
        ],
    )?;
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(STEP_BYTES as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(STEP_BYTES as u64).read_to_end(&mut bytes).ok()?;
    for line in bytes.split(|b| *b == b'\n').rev() {
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match step["type"].as_str() {
            Some("USER_INPUT") => return None,
            Some("PLANNER_RESPONSE") => {
                if let Some(model) = step["model"]
                    .as_str()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                {
                    return Some(model.to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_folder() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "conn-acp-children-{}",
            conn_provider_support::ids::Env::uuid(&mut conn_provider_support::ids::SystemEnv)
        ));
        std::fs::create_dir(&root).unwrap();
        root
    }
    fn write(root: &Path, relative: &str, bytes: &str) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    #[test]
    fn detached_children_require_the_matching_native_parent_and_call() {
        let dir = test_folder();
        write(
            &dir,
            "brain/root/.system_generated/subagents/child.json",
            r#"{"conversationId":"child","subagentDescriptor":{"role":"researcher"}}"#,
        );
        write(
            &dir,
            "brain/child/.system_generated/messages/1.json",
            r#"{"sender":"root","content":"Inspect the build","sourceMetadata":{"tool":{"conversationId":"root","toolCall":{"name":"invoke_subagent","id":"call"}}}}"#,
        );
        write(
            &dir,
            "brain/child/.system_generated/logs/transcript.jsonl",
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"Finished"}"#,
        );
        let result = children(&dir, "root", "call", &Value::Null, &[]);
        assert_eq!(result[0]["role"], "researcher");
        assert_eq!(result[0]["steps"][0]["text"], "Finished");
        assert!(children(&dir, "other", "call", &Value::Null, &[]).is_empty());
        assert!(children(&dir, "root", "other", &Value::Null, &[]).is_empty());
        assert!(children(&dir, "../root", "call", &Value::Null, &[]).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_native_reply_stays_open_only_for_unread_high_priority_or_a_trailing_system_step() {
        let profile = test_folder();
        let messages = "brain/root/.system_generated/messages";
        let log = "brain/root/.system_generated/logs/transcript.jsonl";
        write(
            &profile,
            &format!("{messages}/1.json"),
            r#"{"id":"m1","priority":"MESSAGE_PRIORITY_HIGH"}"#,
        );
        assert!(pending_reply(&profile, "root"));
        write(&profile, &format!("{messages}/read.json"), r#"{"m1":true}"#);
        assert!(!pending_reply(&profile, "root"));
        write(
            &profile,
            log,
            "{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"priority=MESSAGE_PRIORITY_HIGH\"}\n",
        );
        assert!(pending_reply(&profile, "root"));
        write(
            &profile,
            log,
            "{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"priority=MESSAGE_PRIORITY_LOW\"}\n",
        );
        assert!(!pending_reply(&profile, "root"));
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn the_executed_model_is_the_latest_planner_model_since_the_prompt() {
        let profile = test_folder();
        let log = "brain/root/.system_generated/logs/transcript.jsonl";
        write(
            &profile,
            log,
            concat!(
                "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"old\"}\n",
                "{\"type\":\"USER_INPUT\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-test-high\"}\n",
                "{\"type\":\"PLANNER_RESPONSE\",\"model\":\" \"}\n",
            ),
        );
        assert_eq!(
            executed_model(&profile, "root").as_deref(),
            Some("gemini-test-high")
        );
        write(
            &profile,
            log,
            "{\"type\":\"PLANNER_RESPONSE\",\"model\":\"old\"}\n{\"type\":\"USER_INPUT\"}\n",
        );
        assert_eq!(executed_model(&profile, "root"), None);
        assert_eq!(executed_model(&profile, "../root"), None);
        std::fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn last_turn_error_cannot_leak_into_the_next_turn() {
        let dir = test_folder();
        let parent = dir.join("conversations");
        std::fs::create_dir_all(&parent).unwrap();
        let db = Connection::open(parent.join("root.db")).unwrap();
        db.execute_batch("create table steps(idx integer,step_type integer,step_payload blob); insert into steps values(1,17,cast('Error 503, Message: unavailable' as blob))").unwrap();
        let boundary = last_step(&dir, "root").unwrap();
        assert_eq!(boundary, 1);
        assert!(terminal_error(&dir, "root", boundary, false).is_none());
        assert!(terminal_error(&dir, "root", -1, false).is_some());
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detached_child_reported_idle_by_system_is_no_longer_active() {
        let dir = test_folder();
        let root = "root-session";
        let idle_child = "child-idle";
        let busy_child = "child-busy";
        write(
            &dir,
            &format!("brain/{root}/.system_generated/subagents/{idle_child}.json"),
            &format!(
                r#"{{"conversationId":"{idle_child}","subagentDescriptor":{{"typeName":"self","role":"self"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{idle_child}/.system_generated/messages/launch.json"),
            &format!(
                r#"{{"sender":"{root}","content":"Reply directly with PONG.","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_idle","name":"invoke_subagent"}}}}}}}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{root}/.system_generated/messages/idle.json"),
            &format!(
                r#"{{"id":"idle","recipient":"{root}","sender":"system","priority":"MESSAGE_PRIORITY_HIGH","content":"Subagent {idle_child} has gone idle.","sourceMetadata":{{"conversationId":"{idle_child}","stepIndex":1,"rootConversationId":"{root}","contentKind":"CONTENT_KIND_CONVERSATION"}}}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{root}/.system_generated/subagents/{busy_child}.json"),
            &format!(
                r#"{{"conversationId":"{busy_child}","subagentDescriptor":{{"typeName":"self","role":"self"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{busy_child}/.system_generated/messages/launch.json"),
            &format!(
                r#"{{"sender":"{root}","content":"Still working.","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_busy","name":"invoke_subagent"}}}}}}}}"#
            ),
        );
        assert_eq!(
            active_children(&dir, root, &["call_idle".into()]),
            Vec::<String>::new()
        );
        assert_eq!(
            active_children(&dir, root, &["call_idle".into(), "call_busy".into()]),
            vec!["call_busy".to_owned()]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tracks_detached_children_and_wakes_past_256_messages_and_64_killed_records() {
        let dir = test_folder();
        let root = "root-long";
        let alive = "child-alive";
        write(
            &dir,
            &format!("brain/{root}/.system_generated/subagents/{alive}.json"),
            &format!(
                r#"{{"conversationId":"{alive}","subagentDescriptor":{{"typeName":"research","role":"Researcher"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{alive}/.system_generated/messages/launch.json"),
            &format!(
                r#"{{"sender":"{root}","timestamp":"2026-12-08T16:35:29.000Z","content":"Audit","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_alive","name":"invoke_subagent","argumentsJson":"{{\"Role\":\"Researcher\",\"Prompt\":\"Audit\"}}"}}}}}}}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{alive}/.system_generated/logs/transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Audit complete.\"}\n",
        );

        // 65 killed subagent records exceed the legacy 64-record ceiling.
        for index in 0..65 {
            let killed = format!("killed-{index:04}");
            write(
                &dir,
                &format!("brain/{root}/.system_generated/subagents/{killed}.json"),
                &format!(
                    r#"{{"conversationId":"{killed}","subagentDescriptor":{{"typeName":"research","role":"Old {index}"}},"state":"SUBAGENT_STATE_KILLED"}}"#
                ),
            );
        }

        // 260 read root inbox messages exceed the legacy 256-message ceiling.
        let mut receipts = serde_json::Map::new();
        for index in 0..260 {
            let id = format!("msg-{index}");
            receipts.insert(id.clone(), json!(true));
            write(
                &dir,
                &format!("brain/{root}/.system_generated/messages/{id}.json"),
                &format!(
                    r#"{{"id":"{id}","sender":"{root}/task-{index}","priority":"MESSAGE_PRIORITY_LOW","timestamp":"2026-12-08T16:00:00.000Z"}}"#
                ),
            );
        }
        write(
            &dir,
            &format!("brain/{root}/.system_generated/messages/read.json"),
            &Value::Object(receipts.clone()).to_string(),
        );

        assert_eq!(
            active_children(&dir, root, &["call_alive".into()]),
            vec!["call_alive".to_owned()]
        );
        let projected = children(&dir, root, "call_alive", &Value::Null, &[]);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0]["steps"][0]["text"], "Audit complete.");

        // An unread high-priority wake past 260 read messages still holds the turn open.
        write(
            &dir,
            &format!("brain/{root}/.system_generated/messages/wake-high.json"),
            &format!(
                r#"{{"id":"wake-high","sender":"{root}/task-wake","priority":"MESSAGE_PRIORITY_HIGH","timestamp":"2026-12-08T16:36:00.000Z"}}"#
            ),
        );
        assert!(pending_reply(&dir, root));

        // Once the child reports and the wake is marked read, neither remains active.
        write(
            &dir,
            &format!("brain/{root}/.system_generated/messages/child-report.json"),
            &format!(
                r#"{{"id":"child-report","sender":"{alive}","priority":"MESSAGE_PRIORITY_HIGH","timestamp":"2026-12-08T16:39:44.000Z","content":"Final report"}}"#
            ),
        );
        receipts.insert("wake-high".into(), json!(true));
        receipts.insert("child-report".into(), json!(true));
        write(
            &dir,
            &format!("brain/{root}/.system_generated/messages/read.json"),
            &Value::Object(receipts).to_string(),
        );

        assert!(active_children(&dir, root, &["call_alive".into()]).is_empty());
        assert!(!pending_reply(&dir, root));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn revived_child_messaged_by_parent_after_report_is_active_again() {
        let dir = test_folder();
        let root = "root-revived";
        let revived = "child-revived";
        let done = "child-done";
        for (child, call_id) in [(revived, "call_revived"), (done, "call_done")] {
            write(
                &dir,
                &format!("brain/{root}/.system_generated/subagents/{child}.json"),
                &format!(
                    r#"{{"conversationId":"{child}","subagentDescriptor":{{"typeName":"self","role":"worker"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
                ),
            );
            write(
                &dir,
                &format!("brain/{child}/.system_generated/messages/launch.json"),
                &format!(
                    r#"{{"sender":"{root}","timestamp":"2026-12-04T16:17:25.315Z","content":"Work","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"{call_id}","name":"invoke_subagent"}}}}}}}}"#
                ),
            );
            write(
                &dir,
                &format!("brain/{root}/.system_generated/messages/report-{child}.json"),
                &format!(
                    r#"{{"sender":"{child}","timestamp":"2026-12-04T16:20:41.556Z","content":"37"}}"#
                ),
            );
        }
        // Parent wakes `revived` with `send_message` after its report.
        write(
            &dir,
            &format!("brain/{revived}/.system_generated/messages/wake.json"),
            &format!(
                r#"{{"sender":"{root}","timestamp":"2026-12-04T16:21:22.949Z","content":"Follow up","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_wake","name":"send_message"}}}}}}}}"#
            ),
        );

        assert_eq!(
            active_children(&dir, root, &["call_revived".into(), "call_done".into()]),
            vec!["call_revived".to_owned()]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn child_models_names_batch_model_only_when_children_agree() {
        let dir = test_folder();
        let root = "root-models";
        let child_a = "child-a";
        let child_b = "child-b";
        for (child, role) in [(child_a, "Swarm Worker (a)"), (child_b, "Swarm Worker (b)")] {
            write(
                &dir,
                &format!("brain/{root}/.system_generated/subagents/{child}.json"),
                &format!(
                    r#"{{"conversationId":"{child}","subagentDescriptor":{{"role":"{role}"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
                ),
            );
            write(
                &dir,
                &format!("brain/{child}/.system_generated/messages/launch.json"),
                &format!(
                    r#"{{"sender":"{root}","content":"Work","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_batch","name":"swarm"}}}}}}}}"#
                ),
            );
        }
        write(
            &dir,
            &format!("brain/{child_a}/.system_generated/logs/transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-low\",\"content\":\"Done.\"}\n",
        );
        write(
            &dir,
            &format!("brain/{child_b}/.system_generated/logs/transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-low\",\"content\":\"Done.\"}\n",
        );
        assert_eq!(
            child_models(&dir, root, &["call_batch".into()])
                .get("call_batch")
                .map(String::as_str),
            Some("gemini-4-neon-low")
        );

        // Divergent models across a multi-child batch omit the batch model.
        write(
            &dir,
            &format!("brain/{child_b}/.system_generated/logs/transcript.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-high\",\"content\":\"Done.\"}\n",
        );
        assert!(child_models(&dir, root, &["call_batch".into()]).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detached_child_ended_by_stop_notice_is_no_longer_active_unless_revived() {
        let root = "root-stop";
        let child = "child-stop";
        let stopped_at = "2026-12-06T23:14:17.452478Z";
        let before_stop = "2026-12-06T23:14:10Z";
        let launch_step = r#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-06T23:13:53Z","content":"Run the task."}"#;
        let stop_notice = |reason: &str| {
            format!(
                r#"{{"id":"stop-notice","recipient":"{root}","sender":"system","priority":"MESSAGE_PRIORITY_LOW","timestamp":"{stopped_at}","content":"[Notice] All your subagents and background tasks have been stopped due to {reason}. If you want a subagent to continue working, it needs to be revived by sending it a new message."}}"#
            )
        };

        type ExtraMessage<'a> = (&'a str, &'a str, bool);
        let cases: &[(&str, &str, &str, Option<ExtraMessage<'_>>)] = &[
            (
                "waiting on killed background task",
                "user force cancellation",
                &format!(
                    r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"{before_stop}"}}"#
                ),
                Some((
                    "task-killed",
                    &format!(
                        r#"{{"id":"task-killed","sender":"{child}/task-2","recipient":"{child}","priority":"MESSAGE_PRIORITY_LOW","timestamp":"2026-12-06T23:14:17.467040Z","content":"Background task task-2 was stopped."}}"#
                    ),
                    true,
                )),
            ),
            (
                "canceled tool call",
                "user force cancellation",
                &format!(
                    r#"{{"step_index":1,"type":"GENERIC","status":"CANCELED","created_at":"{before_stop}"}}"#
                ),
                None,
            ),
            (
                "canceled planner response",
                "user force cancellation",
                &format!(
                    r#"{{"step_index":1,"type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"{before_stop}"}}"#
                ),
                None,
            ),
            (
                "dequeued wake never answered",
                "server restart",
                &format!(
                    r#"{{"step_index":1,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"{before_stop}","content":"<SYSTEM_MESSAGE>[Message] sender={child}/task-2 priority=MESSAGE_PRIORITY_HIGH content=Background task task-2 finished.</SYSTEM_MESSAGE>"}}"#
                ),
                Some((
                    "task-wake",
                    &format!(
                        r#"{{"id":"task-wake","sender":"{child}/task-2","recipient":"{child}","priority":"MESSAGE_PRIORITY_HIGH","timestamp":"2026-12-06T23:14:10.120Z","content":"Background task task-2 finished."}}"#
                    ),
                    false,
                )),
            ),
        ];

        for (name, reason, last_step, extra_msg) in cases {
            let dir = test_folder();
            write(
                &dir,
                &format!("brain/{root}/.system_generated/subagents/{child}.json"),
                &format!(
                    r#"{{"conversationId":"{child}","subagentDescriptor":{{"typeName":"self","role":"self"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
                ),
            );
            write(
                &dir,
                &format!("brain/{child}/.system_generated/messages/launch.json"),
                &format!(
                    r#"{{"id":"launch","sender":"{root}","recipient":"{child}","priority":"MESSAGE_PRIORITY_HIGH","timestamp":"2026-12-06T23:13:53.264Z","content":"Run the task.","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_child","name":"invoke_subagent"}}}}}}}}"#
                ),
            );
            let mut receipts = serde_json::Map::new();
            receipts.insert("launch".into(), json!(true));
            if let Some((msg_id, msg_body, unread)) = extra_msg {
                write(
                    &dir,
                    &format!("brain/{child}/.system_generated/messages/{msg_id}.json"),
                    msg_body,
                );
                receipts.insert((*msg_id).into(), json!(!unread));
            }
            write(
                &dir,
                &format!("brain/{child}/.system_generated/messages/read.json"),
                &Value::Object(receipts).to_string(),
            );
            write(
                &dir,
                &format!("brain/{child}/.system_generated/logs/transcript.jsonl"),
                &format!("{launch_step}\n{last_step}\n"),
            );
            write(
                &dir,
                &format!("brain/{root}/.system_generated/messages/stop-notice.json"),
                &stop_notice(reason),
            );

            assert!(
                active_children(&dir, root, &["call_child".into()]).is_empty(),
                "expected stopped child for case: {name}"
            );
            std::fs::remove_dir_all(dir).unwrap();
        }

        // A child revived by the parent after the stop notice remains active.
        let dir = test_folder();
        write(
            &dir,
            &format!("brain/{root}/.system_generated/subagents/{child}.json"),
            &format!(
                r#"{{"conversationId":"{child}","subagentDescriptor":{{"typeName":"self","role":"self"}},"state":"SUBAGENT_STATE_ALIVE"}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{child}/.system_generated/messages/launch.json"),
            &format!(
                r#"{{"id":"launch","sender":"{root}","recipient":"{child}","priority":"MESSAGE_PRIORITY_HIGH","timestamp":"2026-12-06T23:13:53.264Z","content":"Run the task.","sourceMetadata":{{"tool":{{"conversationId":"{root}","toolCall":{{"id":"call_child","name":"invoke_subagent"}}}}}}}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{child}/.system_generated/messages/revive.json"),
            &format!(
                r#"{{"id":"revive","sender":"{root}","recipient":"{child}","priority":"MESSAGE_PRIORITY_HIGH","timestamp":"2026-12-06T23:15:02.004Z","content":"Pick the task up again."}}"#
            ),
        );
        write(
            &dir,
            &format!("brain/{child}/.system_generated/messages/read.json"),
            r#"{"launch":true,"revive":true}"#,
        );
        write(
            &dir,
            &format!("brain/{child}/.system_generated/logs/transcript.jsonl"),
            &format!(
                "{launch_step}\n{{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"{before_stop}\"}}\n"
            ),
        );
        write(
            &dir,
            &format!("brain/{root}/.system_generated/messages/stop-notice.json"),
            &stop_notice("user force cancellation"),
        );
        assert_eq!(
            active_children(&dir, root, &["call_child".into()]),
            vec!["call_child".to_owned()]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
