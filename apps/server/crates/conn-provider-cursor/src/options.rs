//! The SDK's `AgentOptions` and send options, as T3's adapter builds them
//! (`cursorRuntimeAgentPolicy`, `cursorLoadsProjectConfig`, `makeCursorAgentOptions`,
//! `cursorMcpServers`).

use conn_contract::to_json;
use conn_provider::{McpServer, RuntimePolicy};
use serde_json::{Map, Value, json};

/// `CURSOR_AGENT_SETTING_SOURCES`: the SDK loads no CLI settings unless these are supplied.
const SETTING_SOURCES: [&str; 5] = ["project", "user", "team", "mdm", "plugins"];

/// `CursorRuntimeAgentPolicy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AgentPolicy {
    pub auto_review: bool,
    pub sandbox_enabled: bool,
}

fn runtime_mode(policy: &RuntimePolicy) -> String {
    to_json(&policy.runtime_mode)
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// `cursorRuntimeAgentPolicy` (never Windows: Conn runs on Linux and macOS).
pub(crate) fn agent_policy(policy: &RuntimePolicy) -> AgentPolicy {
    let mode = runtime_mode(policy);
    let auto_review = match &policy.approval_policy {
        None => mode == "approval-required" || mode == "auto",
        Some(approval) => approval.as_str() != Some("never"),
    };
    let sandbox_enabled = match &policy.sandbox_policy {
        None => mode != "full-access",
        Some(sandbox) => sandbox["type"].as_str() != Some("dangerFullAccess"),
    };
    AgentPolicy {
        auto_review,
        sandbox_enabled,
    }
}

/// `cursorLoadsProjectConfig`: only unrestricted turns load the checkout's own Cursor config.
pub(crate) fn loads_project_config(policy: &RuntimePolicy) -> bool {
    let agent = agent_policy(policy);
    runtime_mode(policy) == "full-access" && !agent.auto_review && !agent.sandbox_enabled
}

/// `plan` or `agent`.
pub(crate) fn mode(policy: &RuntimePolicy) -> &'static str {
    if to_json(&policy.interaction_mode).as_str() == Some("plan") {
        "plan"
    } else {
        "agent"
    }
}

/// `makeCursorAgentOptions`.
pub(crate) fn agent_options(
    api_key: Option<&str>,
    model: Value,
    policy: &RuntimePolicy,
    thread_id: &str,
) -> Value {
    let agent = agent_policy(policy);
    let sources: Vec<&str> = if loads_project_config(policy) {
        SETTING_SOURCES.to_vec()
    } else {
        SETTING_SOURCES
            .into_iter()
            .filter(|s| *s != "project")
            .collect()
    };
    let mut local = Map::new();
    if let Some(cwd) = &policy.cwd {
        local.insert("cwd".into(), json!(cwd));
    }
    local.insert("autoReview".into(), json!(agent.auto_review));
    local.insert("settingSources".into(), json!(sources));
    local.insert(
        "sandboxOptions".into(),
        json!({"enabled": agent.sandbox_enabled}),
    );
    local.insert("enableAgentRetries".into(), json!(true));
    let mut options = Map::new();
    options.insert("model".into(), model);
    // An identity the provider sees: T3's, byte for byte (as Codex's `clientInfo`).
    options.insert("name".into(), json!(format!("T3 Code {thread_id}")));
    options.insert("mode".into(), json!(mode(policy)));
    if let Some(key) = api_key {
        options.insert("apiKey".into(), json!(key));
    }
    options.insert("local".into(), Value::Object(local));
    Value::Object(options)
}

/// `cursorMcpServers`: every server the session has, as the SDK's HTTP server configs. The
/// session's own server is Conn's (`conn`), with its bearer header.
pub(crate) fn mcp_servers(servers: &[McpServer], blocked: &[String]) -> Map<String, Value> {
    servers
        .iter()
        .filter(|server| !blocked.contains(&server.name))
        .map(|server| {
            let headers: Map<String, Value> = server
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), json!(value)))
                .collect();
            (
                server.name.clone(),
                json!({"type": "http", "url": server.url, "headers": headers}),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_contract::from_json;

    fn policy(mode: &str, interaction: &str) -> RuntimePolicy {
        from_json(json!({"runtimeMode": mode, "interactionMode": interaction, "cwd": "/w"}))
            .unwrap()
    }

    #[test]
    fn runtime_modes_map_to_auto_review_and_the_sandbox() {
        for (mode, review, sandbox, project) in [
            ("full-access", false, false, true),
            ("auto", true, true, false),
            ("approval-required", true, true, false),
            ("auto-accept-edits", false, true, false),
        ] {
            let p = policy(mode, "default");
            assert_eq!(
                agent_policy(&p),
                AgentPolicy {
                    auto_review: review,
                    sandbox_enabled: sandbox
                },
                "{mode}"
            );
            assert_eq!(loads_project_config(&p), project, "{mode}");
        }
        let mut explicit = policy("full-access", "default");
        explicit.approval_policy = Some(json!("on-request"));
        explicit.sandbox_policy = Some(json!({"type": "workspaceWrite"}));
        assert_eq!(
            agent_policy(&explicit),
            AgentPolicy {
                auto_review: true,
                sandbox_enabled: true
            }
        );
    }

    #[test]
    fn agent_options_follow_make_cursor_agent_options() {
        let options = agent_options(
            Some("k"),
            json!({"id": "default"}),
            &policy("auto", "plan"),
            "t1",
        );
        assert_eq!(
            options,
            json!({
                "model": {"id": "default"}, "name": "T3 Code t1", "mode": "plan", "apiKey": "k",
                "local": {"cwd": "/w", "autoReview": true, "settingSources": ["user", "team", "mdm", "plugins"],
                          "sandboxOptions": {"enabled": true}, "enableAgentRetries": true},
            })
        );
    }

    #[test]
    fn mcp_servers_are_http_with_headers() {
        let servers = vec![McpServer {
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer x".into())],
            device_tools: false,
        }];
        assert_eq!(
            Value::Object(mcp_servers(&servers, &[])),
            json!({"conn": {"type": "http", "url": "http://127.0.0.1:1/mcp", "headers": {"Authorization": "Bearer x"}}})
        );
        assert!(mcp_servers(&servers, &["conn".into()]).is_empty());
    }
}
