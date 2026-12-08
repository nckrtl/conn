//! The text a Grok Build turn sends: T3's `t3OrchestrationPrompt` around the user's message
//! (with `CURSOR_BACKGROUND_WAIT_INSTRUCTIONS`), the interrupted-request preamble, and
//! `buildRuntimeInstructions({ harness: "Cursor", model })` (`resolveUserMessage` in
//! `packages/provider-cursor/src/server/adapter.ts`). Conn names its MCP server `conn` and its
//! tools `conn_*`, where T3 says `t3-code` and `t3_*`; the texts are otherwise T3's.

/// `PULL_REQUEST_LINKING_INSTRUCTIONS`, as Conn's other providers send it.
pub(crate) const PULL_REQUEST_LINKING: &str = r#"<pull_request_linking>
Link each PR you create, take over, or push to: link_pull_request, or link_pull_requests for several, full URL, every stack layer, as your next call. Host tools don't link for you. If linking fails, say so. Skip PRs you only read or review and PRs named only as background. Call watch_pull_request when asked to monitor or babysit, or when work you were asked to do, such as a merge, still waits on checks or reviews, even after an earlier unwatch. Finish any needed branch update and push first, then watch and end your turn. Otherwise act now or hand back. Delegated children never watch, even if the brief says babysit. After PR work, a child's last line is: PR <full URL>, head <SHA>, checks and reviews <state>. Links and watches persist across pushes. For PR waits, no sleep, loops, gh --watch, Monitor or ScheduleWakeup. Before handback, call unwatch_pull_request on any PR you watch. When pull_request_* tools are listed, use them, not gh or cafe, to read, list, open, edit, review, reply on, close, or merge PRs, and ci_logs and ci_rerun for their checks. pull_request_create links for you.
If available, call link_issue for each issue you take on or file, even via CLI; skip issues you only read.
</pull_request_linking>"#;

/// `CURSOR_BACKGROUND_WAIT_INSTRUCTIONS`, with Conn's tool name. Conn's `conn_background_wait`
/// takes only `taskIds` and `waiting`, so T3's `needsUserAction` sentence is left out, as in
/// `conn-mcp/src/claude-instructions.txt`.
pub(crate) const BACKGROUND_WAIT_INSTRUCTIONS: &str = "To wait for a background shell you started (tests, a build), call `conn_background_wait` with `taskIds: [\"<shellId or pid>\"]` (as strings) before you end your turn. It returns at once, and Conn wakes you when the shell exits. Do not mark work you leave running, or PRs.";

/// What the conversation was told since it started or was last compacted (T3's `told`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Delivered {
    pub orchestration: bool,
    pub device: bool,
    pub background_wait: bool,
    /// The runtime instructions last delivered, `None` when none were.
    pub runtime: Option<String>,
}

/// The orchestration texts the server hands this provider.
#[derive(Clone, Debug, Default)]
pub struct Texts {
    /// `T3_CODE_ORCHESTRATION_INSTRUCTIONS` (Conn's `conn_mcp::AGENT_INSTRUCTIONS`).
    pub orchestration: String,
    /// `T3_CODE_DEVICE_TOOL_INSTRUCTIONS`: the device text without the ToolSearch hint.
    pub device: String,
}

/// `t3OrchestrationPrompt`.
pub(crate) fn orchestration_prompt(
    texts: &Texts,
    prompt: &str,
    has_mcp: bool,
    has_device_tools: bool,
    delivered: &Delivered,
) -> String {
    if !has_mcp {
        return prompt.to_owned();
    }
    let orchestration = if !delivered.orchestration {
        Some(if has_device_tools {
            format!("{}\n{}\n", texts.orchestration, texts.device)
        } else {
            texts.orchestration.clone()
        })
    } else if has_device_tools && !delivered.device {
        Some(texts.device.clone())
    } else {
        None
    };
    let provider = (!delivered.background_wait).then(|| BACKGROUND_WAIT_INSTRUCTIONS.to_owned());
    let parts: Vec<String> = [orchestration, provider]
        .into_iter()
        .flatten()
        .map(|part| part.trim().to_owned())
        .collect();
    if parts.is_empty() {
        return prompt.to_owned();
    }
    let instructions = parts.join("\n\n");
    format!(
        "<conn_orchestration_instructions>{}</conn_orchestration_instructions>\n\n<user_request>\n{prompt}\n</user_request>",
        instructions.trim()
    )
}

/// The text before a new message when the previous run stopped before Cursor kept it.
pub(crate) fn with_interrupted(interrupted: Option<&str>, new_text: String) -> String {
    match interrupted {
        None => new_text,
        Some(previous) => format!(
            "Your previous turn was interrupted and is missing from your history. Some of its work may already be done. Its request was:\n\n{previous}\n\nThe new message, which may continue or change that request:\n\n{new_text}"
        ),
    }
}

fn single_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `buildRuntimeInstructions({ harness: "Cursor", model, agentFeedback: "off" })` with the pull
/// request linking block.
pub(crate) fn runtime_instructions(model: &str) -> String {
    let model = single_line(model);
    let model_info = if !model.is_empty() && model != "auto" && model != "default" {
        format!(", as {model}")
    } else {
        String::new()
    };
    format!(
        "<runtime_info>In case you're asked: you are running in Conn through the Cursor harness{model_info}. No need to mention this otherwise. You can embed images, video, and audio using Markdown image syntax with absolute file paths. Link every other file you cite or produce by its absolute path, as in [http.ts:42](/abs/path/http.ts:42), so the user can open it in Conn's files viewer.</runtime_info>\n\n{PULL_REQUEST_LINKING}"
    )
}

/// `T3_CODE_DEVICE_TOOL_INSTRUCTIONS` from Claude's copy, which adds a ToolSearch hint as the
/// first paragraph's last sentence (`T3_CODE_DEVICE_TOOL_INSTRUCTIONS_WITH_TOOL_SEARCH`).
pub fn device_text_without_tool_search(with_tool_search: &str) -> String {
    match with_tool_search.find(" Load them with ToolSearch `") {
        Some(start) => {
            let rest = with_tool_search.get(start..).unwrap_or("");
            match rest.find("`.") {
                Some(end) => format!(
                    "{}{}",
                    with_tool_search.get(..start).unwrap_or(""),
                    rest.get(end + 2..).unwrap_or("")
                ),
                None => with_tool_search.to_owned(),
            }
        }
        None => with_tool_search.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts() -> Texts {
        Texts {
            orchestration: "\n\n## Conn orchestration\n\nRules.\n".into(),
            device: "## Conn devices\n\nUse them.".into(),
        }
    }

    #[test]
    fn no_mcp_sends_the_prompt_alone() {
        assert_eq!(
            orchestration_prompt(&texts(), "hi", false, false, &Delivered::default()),
            "hi"
        );
    }

    #[test]
    fn first_turn_carries_orchestration_and_background_wait() {
        let text = orchestration_prompt(&texts(), "hi", true, false, &Delivered::default());
        assert_eq!(
            text,
            format!(
                "<conn_orchestration_instructions>## Conn orchestration\n\nRules.\n\n{BACKGROUND_WAIT_INSTRUCTIONS}</conn_orchestration_instructions>\n\n<user_request>\nhi\n</user_request>"
            )
        );
    }

    #[test]
    fn delivered_texts_are_not_sent_again_but_new_device_tools_are() {
        let delivered = Delivered {
            orchestration: true,
            device: false,
            background_wait: true,
            runtime: None,
        };
        assert_eq!(
            orchestration_prompt(&texts(), "hi", true, false, &delivered),
            "hi"
        );
        assert_eq!(
            orchestration_prompt(&texts(), "hi", true, true, &delivered),
            "<conn_orchestration_instructions>## Conn devices\n\nUse them.</conn_orchestration_instructions>\n\n<user_request>\nhi\n</user_request>"
        );
    }

    #[test]
    fn runtime_names_the_cursor_harness_and_skips_auto() {
        assert!(runtime_instructions("auto").starts_with(
            "<runtime_info>In case you're asked: you are running in Conn through the Cursor harness. "
        ));
        assert!(runtime_instructions("grok-4.6").contains("Cursor harness, as grok-4.6."));
        assert!(runtime_instructions("x").ends_with("</pull_request_linking>"));
    }

    /// `conn_background_wait` takes only `taskIds` and `waiting` and refuses other keys, so the
    /// text names no other argument (T3's `needsUserAction` is Conn-less).
    #[test]
    fn the_background_wait_text_names_only_conn_arguments() {
        assert!(BACKGROUND_WAIT_INSTRUCTIONS.contains("`conn_background_wait` with `taskIds:"));
        assert!(!BACKGROUND_WAIT_INSTRUCTIONS.contains("needsUserAction"));
    }

    #[test]
    fn the_tool_search_hint_is_removed() {
        let claude = "## Conn devices\n\nWhen a task needs a simulator, use the device tools. Load them with ToolSearch `select:a,b`.\n1. Call `device_list`.";
        assert_eq!(
            device_text_without_tool_search(claude),
            "## Conn devices\n\nWhen a task needs a simulator, use the device tools.\n1. Call `device_list`."
        );
    }

    #[test]
    fn an_interrupted_request_comes_first() {
        assert!(
            with_interrupted(Some("old"), "new".into())
                .contains("Its request was:\n\nold\n\nThe new message")
        );
        assert_eq!(with_interrupted(None, "new".into()), "new");
    }
}
