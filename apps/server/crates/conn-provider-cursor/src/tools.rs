//! A Grok Build SDK `ToolCall` as a turn item: the helpers around `emitToolArtifacts` in T3's
//! `adapter.ts` (`cursorToolFailed`, `cursorToolOutput`, `cursorToolOutputText`,
//! `cursorToolName`, `cursorToolFileName`, `cursorToolSearchPattern`,
//! `cursorToolSearchResults`, `cursorTodoSteps`, `toolCallsFromConversationSteps`), with
//! `formatReadToolLabel`, `formatSearchToolLabel` and `mcpToolPresentation`.

use serde_json::{Map, Value, json};

fn success(tool: &Value) -> Option<&Value> {
    (tool["result"]["status"] == "success").then(|| &tool["result"]["value"])
}

/// `cursorToolFailed`.
pub(crate) fn failed(tool: &Value) -> bool {
    if tool["result"]["status"] == "error" {
        return true;
    }
    let Some(value) = success(tool) else {
        return false;
    };
    match tool["type"].as_str() {
        // The SDK reports a shell command that exits non-zero as a success.
        Some("shell") => value["exitCode"].as_i64() != Some(0),
        Some("mcp") => value["isError"] == true,
        _ => false,
    }
}

/// `cursorToolOutput`.
fn output(tool: &Value) -> Option<Value> {
    let result = tool.get("result").filter(|r| !r.is_null())?;
    if tool["type"] == "mcp"
        && let Some(value) = success(tool)
    {
        let content: Vec<Value> = value["content"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .flat_map(|part| {
                        let mut out = Vec::new();
                        if let Some(text) = part["text"]["text"].as_str() {
                            out.push(json!({"type": "text", "text": text}));
                        }
                        if part["image"].is_object() {
                            out.push(json!({"type": "image", "mimeType": part["image"]["mimeType"], "data": part["image"]["data"]}));
                        }
                        out
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut out = value.clone();
        out["content"] = Value::Array(content);
        return Some(out);
    }
    if result["status"] == "success" {
        result.get("value").cloned()
    } else {
        result.get("error").cloned()
    }
}

/// `stableJson`: `JSON.stringify(value, null, 2)`.
fn stable_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// `cursorToolOutputText`.
fn output_text(tool: &Value) -> String {
    if let Some(value) = success(tool) {
        match tool["type"].as_str() {
            Some("shell") => {
                return [value["stdout"].as_str(), value["stderr"].as_str()]
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            Some("mcp") => {
                return value["content"]
                    .as_array()
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|part| part["text"]["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
            }
            _ => {}
        }
    }
    match output(tool) {
        None => String::new(),
        Some(Value::String(s)) => s,
        Some(other) => stable_json(&other),
    }
}

/// `cursorToolName`.
pub(crate) fn tool_name(tool: &Value) -> String {
    let kind = tool["type"].as_str().unwrap_or_default();
    if kind != "mcp" {
        return kind.to_owned();
    }
    let provider = tool["args"]["providerIdentifier"].as_str().unwrap_or("mcp");
    let name = tool["args"]["toolName"].as_str().unwrap_or("unknown");
    format!("mcp__{provider}__{name}")
}

/// `cursorToolFileName`.
fn file_name(tool: &Value) -> String {
    match tool["type"].as_str() {
        Some("write" | "delete" | "read" | "edit" | "ls") => {
            tool["args"]["path"].as_str().unwrap_or_default().to_owned()
        }
        Some("generateImage") => tool["args"]["filePath"]
            .as_str()
            .unwrap_or("generated-image")
            .to_owned(),
        _ => tool_name(tool),
    }
}

/// `cursorToolSearchPattern`.
fn search_pattern(tool: &Value) -> Option<String> {
    let args = &tool["args"];
    match tool["type"].as_str()? {
        "glob" => args["globPattern"].as_str().map(str::to_owned),
        "grep" => args["pattern"].as_str().map(str::to_owned),
        "semSearch" => args["query"].as_str().map(str::to_owned),
        "ls" => args["path"].as_str().map(str::to_owned),
        "readLints" => Some(
            args["paths"]
                .as_array()
                .map(|p| {
                    p.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default(),
        ),
        _ => None,
    }
}

/// `path.join(dir, name)` for the POSIX paths Cursor reports.
fn join_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_owned();
    }
    let mut parts: Vec<&str> = Vec::new();
    let absolute = dir.starts_with('/');
    for part in dir.split('/').chain(name.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// `cursorLsSearchResults`, depth-bounded.
fn ls_results(node: &Value, depth: usize, out: &mut Vec<Value>) {
    if depth > 64 || out.len() > 10_000 {
        return;
    }
    let dir = node["absPath"].as_str().unwrap_or_default();
    for file in node["childrenFiles"].as_array().into_iter().flatten() {
        out.push(json!({"fileName": join_path(dir, file["name"].as_str().unwrap_or_default())}));
    }
    for child in node["childrenDirs"].as_array().into_iter().flatten() {
        ls_results(child, depth + 1, out);
    }
}

/// `cursorToolSearchResults`.
fn search_results(tool: &Value) -> Vec<Value> {
    let Some(value) = success(tool) else {
        return Vec::new();
    };
    match tool["type"].as_str().unwrap_or_default() {
        "glob" => value["files"]
            .as_array()
            .map(|f| f.iter().map(|name| json!({"fileName": name})).collect())
            .unwrap_or_default(),
        "grep" => value["workspaceResults"]
            .as_object()
            .map(|workspaces| {
                workspaces
                    .values()
                    .flat_map(|result| -> Vec<Value> { match result["type"].as_str() {
                        Some("files") => result["output"]["files"]
                            .as_array()
                            .map(|f| f.iter().map(|name| json!({"fileName": name})).collect())
                            .unwrap_or_default(),
                        Some("count") => result["output"]["counts"]
                            .as_array()
                            .map(|c| {
                                c.iter()
                                    .map(|entry| {
                                        let count = entry["count"].as_i64().unwrap_or(0);
                                        json!({"fileName": entry["file"], "preview": format!("{count} {}", if count == 1 { "match" } else { "matches" })})
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        _ => result["output"]["matches"]
                            .as_array()
                            .map(|m| {
                                m.iter()
                                    .map(|entry| {
                                        let mut row = json!({"fileName": entry["file"]});
                                        if let Some(line) = entry.get("lineNumber").filter(|l| !l.is_null()) {
                                            row["line"] = line.clone();
                                        }
                                        row["preview"] = entry["line"].clone();
                                        row
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                    }})
                    .collect()
            })
            .unwrap_or_default(),
        "ls" => {
            let mut out = Vec::new();
            ls_results(&value["directoryTreeRoot"], 0, &mut out);
            out
        }
        "readLints" => value["fileDiagnostics"]
            .as_array()
            .map(|files| {
                files
                    .iter()
                    .flat_map(|file| {
                        file["diagnostics"].as_array().into_iter().flatten().map(move |d| {
                            let mut row = json!({"fileName": file["path"]});
                            let line = d["range"]["start"]["line"].as_i64().filter(|l| *l >= 0);
                            if let Some(line) = line {
                                row["line"] = json!(line + 1);
                                if let Some(column) = d["range"]["start"]["character"].as_i64().filter(|c| *c >= 0) {
                                    row["column"] = json!(column + 1);
                                }
                            }
                            row["preview"] = d["message"].clone();
                            row
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "semSearch" => vec![json!({"fileName": "semantic-search", "preview": value["results"]})],
        _ => Vec::new(),
    }
}

/// `cursorTodoSteps`.
pub(crate) fn todo_steps(tool: &Value) -> Vec<Value> {
    let todos = success(tool)
        .and_then(|v| v["todos"].as_array())
        .or_else(|| tool["args"]["todos"].as_array());
    todos
        .into_iter()
        .flatten()
        .filter(|todo| {
            todo["status"] != "cancelled"
                && todo["content"]
                    .as_str()
                    .is_some_and(|c| !c.trim().is_empty())
        })
        .enumerate()
        .map(|(index, todo)| {
            json!({
                "id": format!("todo-{}", index + 1),
                "text": todo["content"],
                "status": match todo["status"].as_str() {
                    Some("inProgress") => "running",
                    Some("completed") => "completed",
                    _ => "pending",
                },
            })
        })
        .collect()
}

fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `formatSearchToolLabel({ input: args, pattern })`.
fn search_label(args: &Value, pattern: Option<&str>) -> Option<String> {
    let first = |record: &Value, keys: &[&str]| keys.iter().find_map(|k| trimmed(&record[*k]));
    let has_keys = args.as_object().is_some_and(|o| !o.is_empty());
    let fallback = json!({"pattern": pattern});
    let input = if has_keys { args } else { &fallback };
    let query = first(
        input,
        &["pattern", "query", "searchTerm", "regex", "grep", "needle"],
    );
    let glob = first(
        input,
        &[
            "glob",
            "globPattern",
            "glob_pattern",
            "include",
            "filePattern",
            "file_pattern",
        ],
    );
    let target = first(
        input,
        &[
            "path",
            "target_directory",
            "targetDirectory",
            "directory",
            "cwd",
            "root",
        ],
    )
    .and_then(|t| {
        t.split(['/', '\\'])
            .rfind(|p| !p.is_empty() && *p != ".")
            .map(str::to_owned)
    });
    match (query, glob, target) {
        (Some(q), _, Some(t)) => Some(format!("Searched {q} in {t}")),
        (_, Some(g), Some(t)) => Some(format!("Searched files {g} in {t}")),
        (_, Some(g), None) => Some(format!("Searched files {g}")),
        (Some(q), None, None) => Some(format!("Searched {q}")),
        (None, None, Some(t)) => Some(format!("Searched in {t}")),
        (None, None, None) => None,
    }
}

/// `formatReadToolLabel(path)`.
fn read_label(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        "Read file".to_owned()
    } else {
        format!("Read {path}")
    }
}

/// Conn's and T3's own `/mcp` servers: their tools get no presentation.
const OWN_SERVERS: &[&str] = &[
    "conn",
    "conn-direct",
    "conn_direct",
    "t3-code",
    "t3_code",
    "t3code",
    "t3-code-direct",
    "t3_code_direct",
];

fn mcp_text(text: &str) -> Option<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = text.chars().count();
    (count > 0 && count <= 160).then_some(text)
}

/// `tool.replace(/[_-]+/gu, " ")`.
fn spaced_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if c == '_' || c == '-' {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// `mcpToolPresentation({ serverName, toolName })`: title and source.
fn mcp_presentation(server: Option<&str>, tool: Option<&str>) -> Vec<(&'static str, Value)> {
    let server = server.and_then(mcp_text);
    let tool = tool.and_then(mcp_text);
    if let (Some(server), Some(_)) = (&server, &tool)
        && OWN_SERVERS.contains(&server.to_lowercase().as_str())
    {
        return Vec::new();
    }
    let title = match (&server, &tool) {
        (Some(_), Some(tool)) => mcp_text(&spaced_runs(tool)),
        _ => None,
    };
    let mut out = Vec::new();
    if let Some(title) = title {
        out.push(("title", json!(title)));
    }
    if let Some(server) = server {
        let name = mcp_text(&spaced_runs(&server)).unwrap_or_else(|| server.clone());
        out.push((
            "toolSource",
            json!({"key": format!("mcp:{}", server.to_lowercase()), "name": name, "kind": "integration"}),
        ));
    }
    out
}

/// The turn item's own fields (`type` and the rest), after `emitToolArtifacts`'s switch.
/// `streamed` is the tail of the live shell output, used when the result has none.
pub(crate) fn view(tool: &Value, streamed: &str) -> Vec<(&'static str, Value)> {
    let args = &tool["args"];
    let text = output_text(tool);
    let text = if text.is_empty() {
        streamed.to_owned()
    } else {
        text
    };
    let kind = tool["type"].as_str().unwrap_or_default();
    let mut fields: Vec<(&'static str, Value)> = Vec::new();
    match kind {
        "shell" => {
            fields.push(("type", json!("command_execution")));
            fields.push(("input", args["command"].clone()));
            if !text.is_empty() {
                fields.push(("output", json!(text)));
            }
            if let Some(value) = success(tool) {
                fields.push(("exitCode", value["exitCode"].clone()));
            }
        }
        "write" | "delete" | "edit" | "generateImage" => {
            fields.push(("type", json!("file_change")));
            fields.push(("fileName", json!(file_name(tool))));
            let edited = (kind == "edit").then(|| success(tool)).flatten();
            if let Some(added) = edited
                .and_then(|v| v.get("linesAdded"))
                .filter(|v| !v.is_null())
            {
                fields.push(("additions", added.clone()));
            }
            if let Some(removed) = edited
                .and_then(|v| v.get("linesRemoved"))
                .filter(|v| !v.is_null())
            {
                fields.push(("deletions", removed.clone()));
            }
            if let Some(diff) = edited
                .and_then(|v| v.get("diffString"))
                .filter(|v| !v.is_null())
            {
                fields.push(("diffStr", diff.clone()));
            } else if tool["result"]["status"] == "error" && !text.trim().is_empty() {
                fields.push(("diffStr", json!(text)));
            }
            if kind == "write" {
                fields.push(("newStr", args["fileText"].clone()));
            }
        }
        "read" => {
            fields.push((
                "title",
                json!(read_label(args["path"].as_str().unwrap_or_default())),
            ));
            fields.push(("type", json!("dynamic_tool")));
            fields.push(("toolName", json!("Read")));
            fields.push(("input", args.clone()));
            if let Some(out) = output(tool) {
                fields.push(("output", out));
            }
        }
        "glob" | "grep" | "ls" | "readLints" | "semSearch" => {
            let pattern = search_pattern(tool);
            let search_path = match kind {
                "grep" => args["path"].as_str().map(str::to_owned),
                "glob" => args["targetDirectory"].as_str().map(str::to_owned),
                "semSearch" => args["targetDirectories"].as_array().map(|d| {
                    d.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                }),
                _ => pattern.clone(),
            };
            let results = if tool["result"]["status"] == "error" && !text.trim().is_empty() {
                let file = search_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .unwrap_or(".");
                vec![json!({"fileName": file, "preview": text})]
            } else {
                search_results(tool)
            };
            fields.push(("title", json!(search_label(args, pattern.as_deref()))));
            fields.push(("type", json!("file_search")));
            if let Some(pattern) = pattern {
                fields.push(("pattern", json!(pattern)));
            }
            if !results.is_empty() {
                fields.push(("results", Value::Array(results)));
            }
        }
        _ => {
            fields.push(("type", json!("dynamic_tool")));
            if kind == "mcp" {
                fields.extend(mcp_presentation(
                    args["providerIdentifier"].as_str(),
                    args["toolName"].as_str(),
                ));
            }
            fields.push(("toolName", json!(tool_name(tool))));
            let input = if kind == "mcp" {
                args.get("args")
                    .filter(|a| !a.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({}))
            } else {
                args.clone()
            };
            fields.push(("input", input));
            if let Some(out) = output(tool) {
                fields.push(("output", out));
            }
        }
    }
    fields
}

// ---- tool calls saved in a subagent's conversation (`toolCallsFromConversationSteps`) ----

/// `nestedToolResult`.
fn nested_result(raw: &Value, map: impl FnOnce(&Value) -> Value) -> Value {
    let Some(result) = raw.as_object() else {
        return Value::Null;
    };
    if let Some(success) = result.get("success").filter(|s| s.is_object()) {
        return json!({"status": "success", "value": map(success)});
    }
    let error = result
        .get("error")
        .filter(|e| !e.is_null())
        .or_else(|| result.get("permissionDenied").filter(|e| !e.is_null()))
        .cloned()
        .unwrap_or_else(|| raw.clone());
    json!({"status": "error", "error": error})
}

fn str_or<'a>(value: &'a Value, default: &'a str) -> &'a str {
    value.as_str().unwrap_or(default)
}

fn num_or(value: &Value) -> Value {
    if value.is_number() {
        value.clone()
    } else {
        json!(0)
    }
}

fn strings(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .map(|a| a.iter().filter(|v| v.is_string()).cloned().collect())
        .unwrap_or_default()
}

/// `nestedLsDirectory`, depth-bounded.
fn nested_ls(node: &Value, depth: usize) -> Value {
    let children = if depth > 64 {
        Vec::new()
    } else {
        node["childrenDirs"]
            .as_array()
            .map(|d| d.iter().map(|c| nested_ls(c, depth + 1)).collect())
            .unwrap_or_default()
    };
    let counts: Map<String, Value> = node["fullSubtreeExtensionCounts"]
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, v)| v.is_number())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    json!({
        "absPath": str_or(&node["absPath"], ""),
        "childrenDirs": children,
        "childrenFiles": node["childrenFiles"].as_array().map(|f| f.iter().filter_map(|file| file["name"].as_str().map(|n| json!({"name": n}))).collect::<Vec<_>>()).unwrap_or_default(),
        "childrenWereProcessed": node["childrenWereProcessed"] == true,
        "fullSubtreeExtensionCounts": counts,
        "numFiles": num_or(&node["numFiles"]),
    })
}

/// `nestedGrepWorkspaceResults`.
fn nested_grep(success: &Value) -> Value {
    let Some(workspaces) = success["workspaceResults"].as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for (workspace, result) in workspaces {
        let content = &result["content"];
        let mut matches = Vec::new();
        for file_match in content["matches"].as_array().into_iter().flatten() {
            let file = str_or(&file_match["file"], "");
            for line_match in file_match["matches"].as_array().into_iter().flatten() {
                let Some(line) = line_match["content"].as_str() else {
                    continue;
                };
                if file.is_empty() || !line_match.is_object() {
                    continue;
                }
                let mut row = json!({"file": file, "line": line});
                if line_match["lineNumber"].is_number() {
                    row["lineNumber"] = line_match["lineNumber"].clone();
                }
                matches.push(row);
            }
        }
        let total = if content["totalMatchedLines"].is_number() {
            content["totalMatchedLines"].clone()
        } else {
            json!(matches.len())
        };
        out.insert(
            workspace.clone(),
            json!({"type": "content", "output": {"matches": matches, "totalMatches": total}}),
        );
    }
    Value::Object(out)
}

/// `nestedToolCallFromEnvelope`.
fn nested_from_envelope(envelope: &Map<String, Value>) -> Option<(String, Value)> {
    let call_id = envelope.get("toolCallId").and_then(Value::as_str);
    let (wrapper, raw) = envelope.iter().find(|(key, _)| key.ends_with("ToolCall"))?;
    let call = raw.as_object()?;
    let empty = json!({});
    let args = call.get("args").filter(|a| a.is_object()).unwrap_or(&empty);
    let result = call.get("result").cloned().unwrap_or(Value::Null);
    let call_id = call_id.map_or_else(|| format!("nested-{wrapper}"), str::to_owned);
    let tool = match wrapper.as_str() {
        "readToolCall" => {
            let path = args["path"]
                .as_str()
                .or_else(|| result["success"]["path"].as_str())
                .unwrap_or("<unknown path>");
            json!({"type": "read", "args": {"path": path}, "result": nested_result(&result, |v| json!({
                "content": str_or(&v["content"], ""), "totalLines": num_or(&v["totalLines"]), "fileSize": num_or(&v["fileSize"]),
            }))})
        }
        "globToolCall" => {
            let mut tool_args = json!({"globPattern": str_or(&args["globPattern"], "**/*")});
            if let Some(dir) = args["targetDirectory"].as_str() {
                tool_args["targetDirectory"] = json!(dir);
            }
            json!({"type": "glob", "args": tool_args, "result": nested_result(&result, |v| json!({
                "files": strings(&v["files"]), "totalFiles": num_or(&v["totalFiles"]),
                "clientTruncated": false, "ripgrepTruncated": false,
            }))})
        }
        "grepToolCall" => {
            let mut tool_args = json!({"pattern": str_or(&args["pattern"], "")});
            for key in ["path", "glob", "outputMode"] {
                if let Some(v) = args[key].as_str() {
                    tool_args[key] = json!(v);
                }
            }
            for key in ["caseInsensitive", "multiline"] {
                if args[key].is_boolean() {
                    tool_args[key] = args[key].clone();
                }
            }
            if args["offset"].is_number() {
                tool_args["offset"] = args["offset"].clone();
            }
            json!({"type": "grep", "args": tool_args, "result": nested_result(&result, |v| json!({"workspaceResults": nested_grep(v)}))})
        }
        "shellToolCall" => {
            let command = args["command"]
                .as_str()
                .or_else(|| result["permissionDenied"]["command"].as_str())
                .unwrap_or("<unknown command>");
            json!({"type": "shell", "args": {"command": command}, "result": nested_result(&result, |v| json!({
                "stdout": str_or(&v["stdout"], ""), "stderr": str_or(&v["stderr"], ""),
                "exitCode": num_or(&v["exitCode"]), "signal": str_or(&v["signal"], ""),
                "executionTime": num_or(&v["executionTime"]),
            }))})
        }
        "lsToolCall" => {
            json!({"type": "ls", "args": {"path": str_or(&args["path"], "")}, "result": nested_result(&result, |v| json!({"directoryTreeRoot": nested_ls(&v["directoryTreeRoot"], 0)}))})
        }
        "readLintsToolCall" => {
            json!({"type": "readLints", "args": {"paths": strings(&args["paths"])}, "result": nested_result(&result, |v| json!({
                "fileDiagnostics": v["fileDiagnostics"].as_array().map(|files| files.iter().map(|file| json!({
                    "path": str_or(&file["path"], ""),
                    "diagnostics": file["diagnostics"].as_array().map(|d| d.iter().filter(|x| x.is_object()).map(|x| {
                        let mut x = x.clone();
                        if !x["message"].is_string() { x["message"] = json!(""); }
                        x
                    }).collect::<Vec<_>>()).unwrap_or_default(),
                })).collect::<Vec<_>>()).unwrap_or_default(),
                "totalFiles": num_or(&v["totalFiles"]), "totalDiagnostics": num_or(&v["totalDiagnostics"]),
            }))})
        }
        "mcpToolCall" => {
            json!({"type": "mcp", "args": args, "result": nested_result(&result, |v| json!({
                "content": v["content"].as_array().map(|c| c.iter().filter(|p| p.is_object()).cloned().collect::<Vec<_>>()).unwrap_or_default(),
                "isError": v["isError"] == true,
            }))})
        }
        other => {
            let kind = other.strip_suffix("ToolCall").unwrap_or(other);
            json!({"type": kind, "args": args, "result": nested_result(&result, Value::clone)})
        }
    };
    Some((call_id, tool))
}

/// `toolCallsFromConversationSteps`: `(callId, ToolCall)` pairs.
pub(crate) fn from_conversation_steps(steps: &[Value]) -> Vec<(String, Value)> {
    steps
        .iter()
        .filter_map(|step| {
            if step["type"] == "toolCall" {
                let message = &step["message"];
                let kind = message["type"].as_str()?;
                let call_id = step["callId"]
                    .as_str()
                    .map_or_else(|| format!("nested-{kind}"), str::to_owned);
                return Some((call_id, message.clone()));
            }
            nested_from_envelope(step["toolCall"].as_object()?)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(tool: Value) -> Value {
        Value::Object(
            view(&tool, "")
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }

    #[test]
    fn a_shell_that_exits_non_zero_failed() {
        let tool = json!({"type": "shell", "args": {"command": "false"}, "result": {"status": "success", "value": {"stdout": "", "stderr": "no", "exitCode": 1}}});
        assert!(failed(&tool));
        assert_eq!(
            fields(tool),
            json!({"type": "command_execution", "input": "false", "output": "no", "exitCode": 1})
        );
    }

    #[test]
    fn shell_output_falls_back_to_the_stream() {
        let tool = json!({"type": "shell", "args": {"command": "ls"}});
        let fields: Map<String, Value> = view(&tool, "a\nb")
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        assert_eq!(fields["output"], "a\nb");
    }

    #[test]
    fn edits_become_file_changes() {
        let tool = json!({"type": "edit", "args": {"path": "/w/a.rs"}, "result": {"status": "success", "value": {"linesAdded": 2, "linesRemoved": 1, "diffString": "@@"}}});
        assert_eq!(
            fields(tool),
            json!({"type": "file_change", "fileName": "/w/a.rs", "additions": 2, "deletions": 1, "diffStr": "@@"})
        );
        let write = json!({"type": "write", "args": {"path": "/w/b", "fileText": "x"}});
        assert_eq!(
            fields(write),
            json!({"type": "file_change", "fileName": "/w/b", "newStr": "x"})
        );
    }

    #[test]
    fn reads_and_searches_get_t3_titles() {
        let read = json!({"type": "read", "args": {"path": "/w/a"}, "result": {"status": "success", "value": {"content": "x"}}});
        assert_eq!(
            fields(read),
            json!({"title": "Read /w/a", "type": "dynamic_tool", "toolName": "Read", "input": {"path": "/w/a"}, "output": {"content": "x"}})
        );
        let grep = json!({"type": "grep", "args": {"pattern": "fn main", "path": "/w/src"}, "result": {"status": "success", "value": {"workspaceResults": {"/w": {"type": "content", "output": {"matches": [{"file": "a.rs", "line": "fn main() {}", "lineNumber": 3}]}}}}}});
        assert_eq!(
            fields(grep),
            json!({
                "title": "Searched fn main in src", "type": "file_search", "pattern": "fn main",
                "results": [{"fileName": "a.rs", "line": 3, "preview": "fn main() {}"}],
            })
        );
        let ls = json!({"type": "ls", "args": {"path": "/w"}, "result": {"status": "success", "value": {"directoryTreeRoot": {"absPath": "/w", "childrenFiles": [{"name": "a"}], "childrenDirs": [{"absPath": "/w/d", "childrenFiles": [{"name": "b"}], "childrenDirs": []}]}}}});
        assert_eq!(
            fields(ls)["results"],
            json!([{"fileName": "/w/a"}, {"fileName": "/w/d/b"}])
        );
    }

    #[test]
    fn mcp_tools_are_named_and_presented() {
        let tool = json!({"type": "mcp", "args": {"providerIdentifier": "linear", "toolName": "list_issues", "args": {"q": 1}}, "result": {"status": "success", "value": {"content": [{"text": {"text": "ok"}}], "isError": false}}});
        assert_eq!(
            fields(tool),
            json!({
                "type": "dynamic_tool", "title": "list issues",
                "toolSource": {"key": "mcp:linear", "name": "linear", "kind": "integration"},
                "toolName": "mcp__linear__list_issues", "input": {"q": 1},
                "output": {"content": [{"type": "text", "text": "ok"}], "isError": false},
            })
        );
        let own = json!({"type": "mcp", "args": {"providerIdentifier": "conn", "toolName": "delegate_task"}});
        assert_eq!(
            fields(own),
            json!({"type": "dynamic_tool", "toolName": "mcp__conn__delegate_task", "input": {}})
        );
    }

    #[test]
    fn todos_skip_cancelled_and_empty_items() {
        let tool = json!({"type": "updateTodos", "args": {"todos": [
            {"content": "a", "status": "inProgress"}, {"content": " ", "status": "pending"},
            {"content": "b", "status": "cancelled"}, {"content": "c", "status": "completed"},
        ]}});
        assert_eq!(
            todo_steps(&tool),
            vec![
                json!({"id": "todo-1", "text": "a", "status": "running"}),
                json!({"id": "todo-2", "text": "c", "status": "completed"}),
            ]
        );
    }

    #[test]
    fn saved_steps_read_both_shapes() {
        let steps = vec![
            json!({"type": "toolCall", "callId": "c1", "message": {"type": "read", "args": {"path": "a"}}}),
            json!({"toolCall": {"toolCallId": "c2", "shellToolCall": {"args": {"command": "ls"}, "result": {"success": {"stdout": "x", "exitCode": 0}}}}}),
            json!({"assistantMessage": {"text": "done"}}),
        ];
        let tools = from_conversation_steps(&steps);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[1].0, "c2");
        assert_eq!(tools[1].1["result"]["value"]["stdout"], "x");
        assert!(!failed(&tools[1].1));
    }

    #[test]
    fn search_labels_follow_t3_order() {
        assert_eq!(
            search_label(&json!({"glob": "*.rs", "query": "x"}), None).as_deref(),
            Some("Searched files *.rs")
        );
        assert_eq!(
            search_label(&json!({}), Some("p")).as_deref(),
            Some("Searched p")
        );
        assert_eq!(
            search_label(&json!({"path": "/w/./"}), None).as_deref(),
            Some("Searched in w")
        );
    }
}
