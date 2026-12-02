use super::*;

#[test]
fn mcp_scope_resolves_general_primary_and_linked_projects() {
    for linked in [false, true] {
        assert_eq!(
            resolve(
                Some("scratch"),
                Some("/scratch"),
                linked,
                Some("remote"),
                true
            ),
            McpScope {
                project_id: None,
                workspace_root: None
            },
        );
    }
    for project in ["p", "remote:p"] {
        assert_eq!(
            resolve(Some(project), Some("/remote"), true, Some("remote"), false),
            McpScope {
                project_id: Some("remote:p".into()),
                workspace_root: None
            },
        );
    }
    assert_eq!(
        resolve(Some("p"), Some("/local"), false, Some("local"), false),
        McpScope {
            project_id: Some("p".into()),
            workspace_root: Some("/local".into())
        },
    );
}

#[cfg(feature = "panel-mcp")]
#[test]
fn mcp_general_migration_preserves_both_stores_and_is_idempotent() {
    use conn_mcp_client::{servers::new_mcp_server, store::McpServerStore};
    let dir = tempfile::tempdir().expect("store directory");
    let path = dir.path().join("mcp.json");
    let mut store = McpServerStore::default();
    let mut server = new_mcp_server(None);
    server.name = "Default server".into();
    store.project_mut("default").add(server.clone());
    server.name = "Legacy server with same ID".into();
    store.project_mut("scratch").add(server.clone());
    store.project_mut("unrelated").add(server.clone());
    store.write_to_file(&path).expect("seed store");
    migrate_general(&path, Some("scratch")).expect("migration");
    let migrated = McpServerStore::load_from_file(&path).expect("migrated store");
    let general = migrated.project("default").expect("default");
    assert_eq!(general.servers.len(), 2);
    assert_eq!(general.selected().expect("selected").name, "Default server");
    assert_ne!(general.servers[0].id, general.servers[1].id);
    assert_eq!(general.servers[1].name, server.name);
    assert_eq!(migrated.project("unrelated"), store.project("unrelated"));
    assert!(migrated.project("scratch").is_none());
    let bytes = std::fs::read(&path).expect("saved bytes");
    migrate_general(&path, Some("scratch")).expect("repeat migration");
    assert_eq!(std::fs::read(&path).expect("unchanged bytes"), bytes);
}

#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
fn mcp_native_connect_is_visible_through_web_bridge_in_general(cx: &mut gpui_kit::TestAppContext) {
    use crate::panels::{
        AgentPanelAction, AgentPanelDispatch, RightPanel,
        web_bridge::{WebBridge, WebBridgeConfig},
    };
    use conn_mcp_client::{bridge::CAPABILITY_MCP_SERVERS, store::McpServerStore};
    use gpui_kit::{AppContext as _, WindowOptions};
    use serde_json::json;

    cx.executor().allow_parking();
    let dir = tempfile::tempdir().expect("isolated native store");
    let path = dir.path().join("mcp.json");
    let fixture = dir.path().join("fake_mcp_server.py");
    std::fs::write(
        &fixture,
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../../crates/conn-mcp-client/tests/fixtures/fake_mcp_server.py"
        )),
    )
    .expect("MCP fixture");
    let command = format!("python3 -u '{}'", fixture.display());
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        let tokens =
            conn_theme::Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
        crate::theme::apply_kit_theme(&tokens, cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| {
                let mut panel = RightPanel::new(tokens, None, window, cx);
                panel.mcp_store_override = Some(path.clone());
                panel
            })
        })
        .expect("headless window")
    });
    let bridge = WebBridge::start_with_mcp_store(
        WebBridgeConfig {
            capabilities: [CAPABILITY_MCP_SERVERS.to_owned()].into_iter().collect(),
            ..Default::default()
        },
        Some(path.clone()),
    )
    .expect("web bridge");

    // Exercise lazy mount in General, then the already-mounted panel's context update. The
    // second pass changes only classification: project ID and workspace stay the same.
    for (general, name, key) in [
        (true, "Native General", "default"),
        (false, "Native project", "scratch"),
        (true, "General again", "default"),
    ] {
        let (context, mut reply) = cx
            .update_window(window, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.set_owner(Some(conn_state::PanelOwner::new("local", "thread")), cx);
                    panel.set_confirmed_general(general);
                    panel.set_context(
                        Some("scratch".into()),
                        Some(dir.path().to_str().expect("workspace root").into()),
                        Some("thread".into()),
                        None,
                        cx,
                    );
                    let spec = conn_contract::from_json(json!({"name":name,"command":command}))
                        .expect("native spec");
                    let AgentPanelDispatch::McpConnect(reply) =
                        panel.dispatch_agent_action(AgentPanelAction::McpConnect(spec), window, cx)
                    else {
                        panic!("native MCP connect dispatch");
                    };
                    (panel.web_panel_context_for_addon("mcp-addon"), reply)
                })
            })
            .expect("dispatch window");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            cx.run_until_parked();
            match reply.try_recv() {
                Ok(result) => {
                    result.expect("native MCP connection succeeds");
                    break;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "native MCP connect timed out"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => panic!("native MCP connect reply: {error}"),
            }
        }
        bridge.set_mcp_context(&context, false, Some("local"), general);
        let response: serde_json::Value = crate::live::RT.block_on(async {
            reqwest::Client::new()
                .post(format!("{}/mcp", bridge.url()))
                .bearer_auth(bridge.token())
                .json(&json!({"action":"servers","projectKey":context.project_id.as_deref().unwrap_or("default")}))
                .send()
                .await
                .expect("web bridge response")
                .json()
                .await
                .expect("JSON response")
        });
        assert!(response["error"].is_null(), "{response}");
        assert!(
            response["result"]["servers"]
                .as_array()
                .expect("servers list")
                .iter()
                .any(|server| server["label"] == name),
            "{response}"
        );
        let saved = McpServerStore::load_from_file(&path).expect("saved native store");
        assert!(
            saved
                .project(key)
                .expect("shared scope")
                .servers
                .iter()
                .any(|server| server.name == name)
        );
    }
}

#[cfg(feature = "panel-mcp")]
#[test]
fn mcp_general_migration_keeps_legacy_selection_and_rejects_malformed_store() {
    use conn_mcp_client::{servers::new_mcp_server, store::McpServerStore};
    let dir = tempfile::tempdir().expect("store directory");
    let path = dir.path().join("mcp.json");
    let mut store = McpServerStore::default();
    store.project_mut("scratch").add(new_mcp_server(None));
    store.project_mut("scratch").add(new_mcp_server(None));
    store.write_to_file(&path).expect("seed store");
    migrate_general(&path, Some("scratch")).expect("migration");
    let migrated = McpServerStore::load_from_file(&path).expect("migrated store");
    assert_eq!(migrated.project("default"), store.project("scratch"));

    std::fs::write(&path, "{invalid json").expect("invalid store fixture");
    assert!(migrate_general(&path, Some("another-scratch")).is_err());
    assert_eq!(
        std::fs::read_to_string(&path).expect("preserved file"),
        "{invalid json"
    );
}
