//! Agent panel requests: `panel_open` and the file, preview, database and MCP calls agents make.

use conn_state::{PanelOwner, PanelSurface};
use gpui_kit::Context;

use super::{ConnApp, NO_PROJECT_FILES, PanelOrigin, PanelReply, agent_panel_tab};

impl ConnApp {
    /// Dispatches one agent panel request received on `conn-client`'s auto-resubscribed
    /// `panels.requests` stream (`panel_open`, `database_query`, `mcp_connect`, `mcp_call`) and
    /// replies via `panels.respond`.
    ///
    /// `origin` is the connection the request came from. It reaches only the panel whose owner
    /// is that environment's `request.thread_id`, resolved when the request is handled: a
    /// thread id another environment also holds is a different thread.
    pub(crate) fn dispatch_agent_panel_request(
        &self,
        request: conn_contract::source::DesktopPanelRequest,
        origin: PanelOrigin,
        reply: PanelReply,
        cx: &mut Context<'_, Self>,
    ) {
        const NOT_ON_THREAD: &str = "The user is looking at another thread, so Conn did not run this. Ask them to open your thread, then try again.";

        let device_name = self.device_name();
        cx.spawn(async move |this, cx| {
            let thread = request.panel.thread_id.clone();
            let owner = this
                .read_with(cx, |app, _| app.request_owner(&origin, &thread))
                .map_err(|_| "Conn window closed.".to_owned())
                .and_then(|owner| owner);
            let owner = match owner {
                Ok(owner) => owner,
                Err(error) => {
                    let response = conn_contract::source::DesktopPanelResponse {
                        panel: conn_contract::AgentPanelResponse {
                            request_id: request.panel.request_id,
                            ok: false,
                            device_name: Some(device_name),
                            error: Some(error),
                            database: None,
                            mcp: None,
                            mcp_call: None,
                            addon_result: None,
                        },
                        selection: None,
                    };
                    reply.send(response).await;
                    return;
                }
            };
            let response = if let Some(action) = request.files_action {
                Self::handle_files_action(this, request.panel, owner, action, device_name, cx).await
            } else {
                let panel = Self::handle_agent_panel_request(
                    this,
                    request.panel,
                    owner,
                    device_name,
                    NOT_ON_THREAD,
                    cx,
                )
                .await;
                conn_contract::source::DesktopPanelResponse {
                    panel,
                    selection: None,
                }
            };
            reply.send(response).await;
        })
        .detach();
    }

    pub(super) async fn handle_files_action(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        action: conn_contract::source::FilesAction,
        device: String,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::source::DesktopPanelResponse {
        use conn_contract::source::FilesAction;
        let mut selection = None;
        let result = async {
            // A thread without a project shows Tasks in place of Files, so no Files view ever
            // answers a reveal and the agent would wait out the server's timeout. Say so now.
            let has_project = this
                .read_with(cx, |app, _| app.thread_has_project(&owner.thread))
                .map_err(|e| e.to_string())?;
            if !has_project {
                return Err(NO_PROJECT_FILES.to_owned());
            }
            let valid = |app: &Self| app.thread_panels.owner() == Some(&owner);
            match action {
                FilesAction::Selection => {
                    selection = this
                        .read_with(cx, |app, cx| {
                            if !valid(app) {
                                return Err("The active thread changed.".to_owned());
                            }
                            let selected = app
                                .right_panel_surface_visible()
                                .then(|| app.right_panel.read(cx).selected_source(cx))
                                .flatten();
                            if selected
                                .as_ref()
                                .is_some_and(|source| source.text.len() > 64 * 1024)
                            {
                                return Err("Select a passage smaller than 64 KiB.".to_owned());
                            }
                            Ok(selected)
                        })
                        .map_err(|e| e.to_string())??;
                }
                FilesAction::Reveal {
                    path,
                    lines,
                    excerpt,
                } => {
                    let result = this
                        .update(cx, |app, cx| {
                            if !valid(app) {
                                return Err("The active thread changed.".to_owned());
                            }
                            if !conn_contract::source::workspace_relative(&path) {
                                return Err("Expected a workspace-relative path.".to_owned());
                            }
                            app.select_right_panel_surface(PanelSurface::File(path.clone()), cx);
                            if !app.right_panel_surface_visible() {
                                return Err(
                                    "Close the overlay to reveal source in Files.".to_owned()
                                );
                            }
                            Ok(app.right_panel.update(cx, |panel, cx| {
                                panel.reveal_lines(path, lines, Some(excerpt), cx)
                            }))
                        })
                        .map_err(|e| e.to_string())??;
                    result.await.map_err(|_| {
                        "The file or window changed before Conn could reveal the range.".to_string()
                    })??;
                }
            }
            Ok::<(), String>(())
        }
        .await;
        conn_contract::source::DesktopPanelResponse {
            panel: conn_contract::AgentPanelResponse {
                request_id: request.request_id,
                ok: result.is_ok(),
                device_name: Some(device),
                error: result.err(),
                database: None,
                mcp: None,
                mcp_call: None,
                addon_result: None,
            },
            selection,
        }
    }

    pub(super) async fn handle_agent_panel_request(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        device_name: String,
        not_on_thread: &str,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        use conn_contract::{AgentPanelKind, AgentPanelResponse};

        let mut resp = AgentPanelResponse {
            request_id: request.request_id.clone(),
            ok: true,
            device_name: Some(device_name),
            error: None,
            database: None,
            mcp: None,
            mcp_call: None,
            addon_result: None,
        };

        // `panel_list_tools` inspects installed add-ons live without focusing the window or
        // opening any tab, so it answers regardless of which thread the user is viewing.
        if request.panel == AgentPanelKind::Addon
            && request.addon_action.as_deref() == Some("list_tools")
        {
            let catalog = this.update(cx, |app, cx| {
                let addons = app.reload_panel_addons(cx);
                #[cfg(feature = "panel-api")]
                let include_web_api = crate::panels::addons::routes_to_configured_web_api(
                    crate::panels::addons::LEGACY_API_PANEL_ID,
                    &addons,
                );
                #[cfg(not(feature = "panel-api"))]
                let include_web_api = false;
                let panels = crate::panels::addons::build_tool_catalog(
                    &addons,
                    include_web_api,
                    request.addon_id.as_deref(),
                );
                serde_json::json!({ "panels": panels })
            });
            match catalog {
                Ok(value) => resp.addon_result = Some(value),
                Err(_) => {
                    resp.ok = false;
                    resp.error = Some("Conn window closed.".to_owned());
                }
            }
            return resp;
        }

        // `panel_set_route` switches (or resets) the active route URL for an external add-on
        // panel immediately and syncs `previewUrl` back to the Orbit profile when applicable.
        if request.panel == AgentPanelKind::Addon
            && request.addon_action.as_deref() == Some("set_route")
        {
            let Some(addon_id) = request
                .addon_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
            else {
                resp.ok = false;
                resp.error = Some("Missing addonId for set_route request.".to_owned());
                return resp;
            };
            let next_url = request
                .addon_args
                .as_ref()
                .and_then(|v| v.get("url"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let focus_window = request.focus_window;
            let task = this.update(cx, |app, cx| app.set_panel_route(&addon_id, next_url, cx));
            let result = match task {
                Ok(task) => task.await,
                Err(_) => Err("Conn window closed.".to_owned()),
            };
            match result {
                Ok(value) => {
                    if focus_window {
                        let _ = this.update(cx, |app, cx| {
                            if app.thread_panels.owner() == Some(&owner) {
                                let id = crate::panels::addons::resolve_addon_id(
                                    &addon_id,
                                    &app.panel_addons,
                                )
                                .to_owned();
                                app.select_right_panel_tab(
                                    conn_state::RightPanelTab::Addon(id),
                                    cx,
                                );
                            }
                        });
                    }
                    resp.addon_result = Some(value);
                }
                Err(err) => {
                    resp.ok = false;
                    resp.error = Some(err);
                }
            }
            return resp;
        }

        // The shown panel is this environment's thread, not one with the same id elsewhere.
        let Some((on_thread, window_handle)) = this
            .read_with(cx, |app, _| {
                (
                    app.thread_panels.owner() == Some(&owner),
                    app.preview_window,
                )
            })
            .ok()
        else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".to_owned());
            return resp;
        };

        // An MCP action for a thread the user is not viewing runs through that thread's own MCP
        // page, hidden, like an agent's own Browser tab; the shown thread sees nothing of it.
        // Without the packaged MCP add-on, the native panel cannot isolate per-thread sessions
        // without borrowing the shown thread's active session, so report that boundary explicitly.
        #[cfg(feature = "panel-mcp")]
        if !on_thread && is_owner_mcp_action(&request) {
            if this
                .update(cx, |app, cx| app.mcp_addon_installed(cx))
                .unwrap_or(false)
            {
                return Self::handle_mcp_for_owner(this, request, owner, window_handle, resp, cx)
                    .await;
            }
            resp.ok = false;
            resp.error = Some(
                "Background MCP actions require the packaged MCP add-on; open the thread to use the native MCP panel."
                    .to_owned(),
            );
            return resp;
        }

        if !on_thread {
            let Some(window_handle) = window_handle else {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            };
            let result = window_handle.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    app.prepare_background_panel(&owner, &request, not_on_thread, window, cx)
                })
            });
            if let Ok(Ok(Some(error))) = result {
                resp.ok = false;
                resp.error = Some(error);
            }
            return resp;
        }

        if request.panel == AgentPanelKind::Addon {
            return Self::handle_addon_panel_request(this, request, window_handle, resp, cx).await;
        }

        #[cfg(feature = "panel-mcp")]
        if request.panel == AgentPanelKind::Mcp
            && (request.mcp_server.is_some() || request.mcp_call.is_some())
            && this
                .update(cx, |app, cx| app.mcp_addon_installed(cx))
                .unwrap_or(false)
        {
            return Self::handle_mcp_via_addon(this, request, owner, window_handle, resp, cx).await;
        }

        // A thread without a project opens Tasks in place of Files.
        let redirected = this
            .update(cx, |app, cx| {
                let target_tab = agent_panel_tab(
                    request.panel,
                    request.addon_id.as_deref(),
                    &app.panel_addons,
                );
                let redirected = target_tab != app.tab_for_shown_thread(target_tab.clone());
                app.select_right_panel_tab(target_tab, cx);
                redirected
            })
            .unwrap_or(false);
        if redirected {
            return resp;
        }

        let action = match request.panel {
            AgentPanelKind::Database => request.sql.map(|sql| {
                if request.run == Some(true) {
                    crate::panels::AgentPanelAction::DatabaseQuery {
                        sql,
                        connection: request.connection,
                    }
                } else {
                    crate::panels::AgentPanelAction::DatabaseQueueSql {
                        owner: owner.clone(),
                        sql,
                    }
                }
            }),
            AgentPanelKind::Mcp => {
                if let Some(call) = request.mcp_call {
                    Some(crate::panels::AgentPanelAction::McpCall(call))
                } else {
                    request
                        .mcp_server
                        .map(crate::panels::AgentPanelAction::McpConnect)
                }
            }
            // A named tab is one of this thread's desktop tabs (the server checked it is hosted):
            // show that one instead of the tab the Browser panel showed last.
            AgentPanelKind::Browser => {
                let mut chosen_tab = None;
                if let Some(record) = request.tab_id {
                    match this.update(cx, |app, cx| {
                        app.show_agent_browser_tab(&owner.environment, &record, cx)
                    }) {
                        Ok(Ok(id)) => chosen_tab = Some(id),
                        Ok(Err(error)) => {
                            resp.ok = false;
                            resp.error = Some(error);
                        }
                        Err(_) => {}
                    }
                }
                if resp.ok && crate::panels::declarative_browser_enabled() {
                    Some(crate::panels::AgentPanelAction::OpenDeclarativeBrowser {
                        tab_id: chosen_tab,
                    })
                } else {
                    None
                }
            }
            AgentPanelKind::Diff
            | AgentPanelKind::Files
            | AgentPanelKind::Terminal
            | AgentPanelKind::Addon => None,
        };

        if let Some(action) = action {
            let Some(window_handle) = window_handle else {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            };
            let dispatched = window_handle.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    app.right_panel.update(cx, |panel, cx| {
                        panel.dispatch_agent_action(action, window, cx)
                    })
                })
            });
            match dispatched {
                Ok(Ok(crate::panels::AgentPanelDispatch::Immediate(Ok(())))) => {}
                Ok(Ok(crate::panels::AgentPanelDispatch::Immediate(Err(refused)))) => {
                    resp.ok = false;
                    resp.error = Some(refused);
                }
                Ok(Ok(crate::panels::AgentPanelDispatch::Database(rx))) => match rx.await {
                    Ok(Ok(db_res)) => resp.database = Some(db_res),
                    Ok(Err(err)) => {
                        resp.ok = false;
                        resp.error = Some(err);
                    }
                    Err(_) => {
                        resp.ok = false;
                        resp.error = Some("Database query cancelled.".to_owned());
                    }
                },
                Ok(Ok(crate::panels::AgentPanelDispatch::McpCall(rx))) => match rx.await {
                    Ok(Ok(call_res)) => resp.mcp_call = Some(call_res),
                    Ok(Err(err)) => {
                        resp.ok = false;
                        resp.error = Some(err);
                    }
                    Err(_) => {
                        resp.ok = false;
                        resp.error = Some("MCP tool call cancelled.".to_owned());
                    }
                },
                Ok(Ok(crate::panels::AgentPanelDispatch::McpConnect(rx))) => match rx.await {
                    Ok(Ok(mcp_res)) => resp.mcp = Some(mcp_res),
                    Ok(Err(err)) => {
                        resp.ok = false;
                        resp.error = Some(err);
                    }
                    Err(_) => {
                        resp.ok = false;
                        resp.error = Some("MCP connect cancelled.".to_owned());
                    }
                },
                Ok(Ok(crate::panels::AgentPanelDispatch::AddonTool(rx))) => match rx.await {
                    Ok(Ok(value)) => resp.addon_result = Some(value),
                    Ok(Err(err)) => {
                        resp.ok = false;
                        resp.error = Some(err);
                    }
                    Err(_) => {
                        resp.ok = false;
                        resp.error = Some("Panel tool call cancelled.".to_owned());
                    }
                },
                _ => {
                    resp.ok = false;
                    resp.error = Some("Conn window closed.".to_owned());
                }
            }
        }

        resp
    }

    async fn handle_addon_panel_request(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        window_handle: Option<gpui_kit::AnyWindowHandle>,
        mut resp: conn_contract::AgentPanelResponse,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        if request.addon_action.as_deref() != Some("call_tool") {
            resp.ok = false;
            resp.error = Some(
                "Unsupported or missing addonAction (expected \"list_tools\" or \"call_tool\")."
                    .to_owned(),
            );
            return resp;
        }
        let Some(addon_id) = request
            .addon_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            resp.ok = false;
            resp.error = Some("Missing addonId for call_tool request.".to_owned());
            return resp;
        };
        let Some(tool_name) = request
            .addon_tool
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            resp.ok = false;
            resp.error = Some("Missing addonTool for call_tool request.".to_owned());
            return resp;
        };
        let tool_args = request.addon_args.unwrap_or_else(|| serde_json::json!({}));

        let prepared = this.update(cx, |app, cx| {
            app.validate_and_open_addon_for_tool(&addon_id, &tool_name, cx)
        });
        match prepared {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                resp.ok = false;
                resp.error = Some(err);
                return resp;
            }
            Err(_) => {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            }
        }

        let Some(window_handle) = window_handle else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".to_owned());
            return resp;
        };
        #[cfg(feature = "panel-mcp")]
        if addon_id == crate::panels::addons::MCP_ADDON_ID
            && this
                .read_with(cx, |app, _| {
                    matches!(
                        crate::panels::addons::current_mcp_addon_route(&app.panel_addons),
                        crate::panels::addons::McpAddonRoute::Official(_)
                    )
                })
                .unwrap_or(false)
            && let Err(error) = conn_panel_mcp::verify_store_readable()
        {
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    app.right_panel.update(cx, |panel, cx| {
                        panel.report_mcp_addon_preparation_failure(&tool_name, window, cx);
                    });
                });
            });
            resp.ok = false;
            resp.error = Some(error);
            return resp;
        }
        let action = crate::panels::AgentPanelAction::AddonCallTool {
            addon_id,
            tool: tool_name,
            args: tool_args,
        };
        let dispatched = window_handle.update(cx, |_, window, cx| {
            this.update(cx, |app, cx| {
                app.right_panel.update(cx, |panel, cx| {
                    panel.dispatch_agent_action(action, window, cx)
                })
            })
        });
        match dispatched {
            Ok(Ok(crate::panels::AgentPanelDispatch::AddonTool(rx))) => match rx.await {
                Ok(Ok(value)) => resp.addon_result = Some(value),
                Ok(Err(err)) => {
                    resp.ok = false;
                    resp.error = Some(err);
                }
                Err(_) => {
                    resp.ok = false;
                    resp.error = Some("Panel tool call cancelled.".to_owned());
                }
            },
            _ => {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
            }
        }
        resp
    }

    /// Whether legacy MCP actions go to the MCP add-on route rather than the native panel.
    /// Re-scans once when no add-on with its id is cached, so only a truly absent add-on keeps
    /// the native panel; an overridden or incomplete one fails in [`Self::handle_mcp_via_addon`].
    #[cfg(feature = "panel-mcp")]
    fn mcp_addon_installed(&mut self, cx: &mut Context<'_, Self>) -> bool {
        use crate::panels::addons::{MCP_ADDON_ID, McpAddonRoute, current_mcp_addon_route};
        if !self
            .panel_addons
            .iter()
            .any(|addon| addon.manifest.id == MCP_ADDON_ID)
        {
            self.reload_panel_addons(cx);
        }
        current_mcp_addon_route(&self.panel_addons) != McpAddonRoute::Absent
    }

    /// Runs a legacy `mcp_connect` / `mcp_call` in the MCP add-on: the native store saves or
    /// selects the server without connecting, then one `connect_server` / `call_tool` acts on it
    /// by id. The native panel never connects or calls here, and nothing is retried.
    #[cfg(feature = "panel-mcp")]
    async fn handle_mcp_via_addon(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        window_handle: Option<gpui_kit::AnyWindowHandle>,
        mut resp: conn_contract::AgentPanelResponse,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        use crate::panels::addons::{
            MCP_ADDON_CALL_TOOL, MCP_ADDON_CONNECT_TOOL, MCP_ADDON_ID, McpAddonAction,
            McpAddonRoute, apply_mcp_addon_result, current_mcp_addon_route,
        };
        let Some(window_handle) = window_handle else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".to_owned());
            return resp;
        };
        let started = window_handle.update(cx, |_, window, cx| {
            this.update(cx, |app, cx| {
                let is_shown = app.thread_panels.owner() == Some(&owner);
                let target = app.owner_mcp_target(&owner)?;
                if let McpAddonRoute::Ineligible(error) = current_mcp_addon_route(&app.panel_addons)
                {
                    return Err(error);
                }
                let addon = app
                    .panel_addons
                    .iter()
                    .find(|addon| addon.manifest.id == MCP_ADDON_ID)
                    .cloned()
                    .ok_or_else(|| format!("Add-on panel '{MCP_ADDON_ID}' is not installed."))?;
                let tool = if request.mcp_call.is_some() {
                    MCP_ADDON_CALL_TOOL
                } else {
                    MCP_ADDON_CONNECT_TOOL
                };
                if !is_shown {
                    // The user switched to another thread between scheduling and dispatch: run
                    // through the originating owner's hidden MCP page without touching the shown
                    // thread or refusing the action.
                    if addon.manifest.needs_project && !target.has_project {
                        return Err(format!(
                            "Add-on panel '{}' requires a project thread.",
                            addon.manifest.name
                        ));
                    }
                    let project_key = target.storage_project_key().to_owned();
                    let prepared = app.right_panel.update(cx, |panel, cx| {
                        panel.prepare_mcp_addon_action(
                            Some(project_key.as_str()),
                            conn_panel_mcp::AgentSelectionPolicy::Preserve,
                            request.mcp_server,
                            request.mcp_call,
                            window,
                            cx,
                        )
                    });
                    let action = match prepared {
                        Ok(action) => action,
                        Err(error) => {
                            app.right_panel.update(cx, |panel, cx| {
                                panel.report_owner_mcp_preparation_failure(
                                    &owner,
                                    target.context,
                                    tool,
                                    window,
                                    cx,
                                );
                            });
                            return Err(error);
                        }
                    };
                    let (tool, args) = action.tool_call();
                    let rx = app.right_panel.update(cx, |panel, cx| {
                        panel.invoke_owner_mcp_tool(
                            &owner,
                            target.context,
                            tool,
                            args,
                            std::time::Duration::from_secs(90),
                            window,
                            cx,
                        )
                    });
                    return Ok::<(McpAddonAction, _), String>((action, rx));
                }
                // MCP works in every thread (#573); only an add-on that declares it needs a
                // project is refused on a thread without one, as for any add-on tool.
                if !app.shown_thread_has_project() && addon.manifest.needs_project {
                    return Err(format!(
                        "Add-on panel '{}' requires a project thread.",
                        addon.manifest.name
                    ));
                }
                // The MCP panel opens first, so a failure before the call is shown where the
                // user looks for it, as the native panel did.
                app.select_right_panel_tab(
                    conn_state::RightPanelTab::Addon(MCP_ADDON_ID.to_owned()),
                    cx,
                );
                let project_key = target.storage_project_key().to_owned();
                let prepared = app.right_panel.update(cx, |panel, cx| {
                    panel.prepare_mcp_addon_action(
                        Some(project_key.as_str()),
                        conn_panel_mcp::AgentSelectionPolicy::Select,
                        request.mcp_server,
                        request.mcp_call,
                        window,
                        cx,
                    )
                });
                let action = match prepared {
                    Ok(action) => action,
                    Err(error) => {
                        app.right_panel.update(cx, |panel, cx| {
                            panel.report_mcp_addon_preparation_failure(tool, window, cx);
                        });
                        return Err(error);
                    }
                };
                let (tool, args) = action.tool_call();
                let rx = app.right_panel.update(cx, |panel, cx| {
                    panel.invoke_mcp_addon_tool(tool, args, window, cx)
                });
                Ok::<(McpAddonAction, _), String>((action, rx))
            })
        });
        let (action, rx) = match started {
            Ok(Ok(Ok(started))) => started,
            Ok(Ok(Err(error))) => {
                resp.ok = false;
                resp.error = Some(error);
                return resp;
            }
            _ => {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            }
        };
        match rx.await {
            Ok(Ok(value)) => apply_mcp_addon_result(&action, value, &mut resp),
            Ok(Err(error)) => {
                resp.ok = false;
                resp.error = Some(error);
            }
            Err(_) => {
                resp.ok = false;
                resp.error = Some(
                    match action {
                        McpAddonAction::Connect { .. } => "MCP connect cancelled.",
                        McpAddonAction::Call { .. } => "MCP tool call cancelled.",
                    }
                    .to_owned(),
                );
            }
        }
        resp
    }

    /// Permanent environment-qualified storage key in `mcp.json` for `(environment, project_id)`.
    ///
    /// Both primary and linked environments use `{environment}:{project_id}` so neither side can
    /// read, overwrite, or inherit an unproven legacy raw `project_id` entry without explicit
    /// local human assignment. Pure (no disk I/O), so storage errors always flow through
    /// preparation and deliver sanitized notices to the verified owner's page.
    #[cfg(feature = "panel-mcp")]
    pub(super) fn mcp_scope(
        environment: Option<&str>,
        project: Option<&str>,
        is_scratch: impl FnOnce(&str) -> bool,
    ) -> crate::panels::McpEditorScope {
        use crate::panels::McpEditorScope;
        let (Some(env), Some(id)) = (environment, project) else {
            return McpEditorScope::Unresolved;
        };
        if id.trim().is_empty() {
            return McpEditorScope::General;
        }
        let key = format!("{env}:{id}");
        if is_scratch(id) {
            McpEditorScope::Scratch(key)
        } else {
            McpEditorScope::Project(key)
        }
    }

    /// Resolves `owner`'s authoritative shell entry (primary or linked) without conflating
    /// identical thread IDs across environments or falling back to the shown thread.
    #[cfg(feature = "panel-mcp")]
    fn owner_mcp_target(&self, owner: &PanelOwner) -> Result<OwnerMcpTarget, String> {
        let primary = self.primary_panel_environment();
        let (thread, project_root, linked_env) = if owner.environment == primary {
            if self.linked_environment_of_thread(&owner.thread).is_some() {
                return Err(format!(
                    "Thread '{}' belongs to a linked environment, not this Mac's primary environment.",
                    owner.thread
                ));
            }
            let thread = self.shell.find_thread(&owner.thread).ok_or_else(|| {
                format!(
                    "Thread '{}' is not available in environment '{}'.",
                    owner.thread, owner.environment
                )
            })?;
            let project_root = self
                .shell
                .project(&thread.project_id)
                .map(|project| project.workspace_root.clone());
            (thread, project_root, None)
        } else {
            let (linked_env_id, shell) = self
                .linked
                .shell_for_cache(&owner.environment)
                .map(|shell| (owner.environment.clone(), shell))
                .or_else(|| {
                    self.saved_environment_by_server_id(&owner.environment)
                        .and_then(|id| self.linked.shell_for_cache(&id).map(|shell| (id, shell)))
                })
                .ok_or_else(|| {
                    format!(
                        "Thread '{}' is not available in linked environment '{}'.",
                        owner.thread, owner.environment
                    )
                })?;
            let thread = shell.find_thread(&owner.thread).ok_or_else(|| {
                format!(
                    "Thread '{}' is not available in linked environment '{}'.",
                    owner.thread, owner.environment
                )
            })?;
            let project_root = shell
                .project(&thread.project_id)
                .map(|project| project.workspace_root.clone());
            (thread, project_root, Some(linked_env_id))
        };
        use crate::panels::McpEditorScope;
        let scope = Self::mcp_scope(Some(&owner.environment), Some(&thread.project_id), |pid| {
            self.is_scratch_project_in_environment(
                linked_env.as_deref(),
                pid,
                project_root.as_deref(),
            )
        });
        let has_project = matches!(scope, McpEditorScope::Project(_));
        let project_id = match scope {
            McpEditorScope::Scratch(key) | McpEditorScope::Project(key) => Some(key),
            _ => None,
        };
        let workspace_root = thread
            .worktree_path
            .clone()
            .or(project_root)
            .filter(|_| has_project && linked_env.is_none());
        Ok(OwnerMcpTarget {
            context: crate::panels::web_panel::WebPanelContext {
                owner_key: format!("{}:{}", owner.environment, owner.thread),
                thread_id: Some(owner.thread.clone()),
                project_id,
                workspace_root,
            },
            has_project,
        })
    }

    /// Runs an MCP action (legacy `mcp_connect` / `mcp_call`, or the MCP add-on's own
    /// `call_tool`) for `owner`'s thread while another is shown: native preparation in that
    /// thread's project, then one tool call on that thread's own hidden MCP page. Nothing is
    /// selected, focused or shown, and nothing is retried. If `owner` became shown between
    /// scheduling and dispatch, it runs once on `owner`'s now-shown page rather than refusing.
    #[cfg(feature = "panel-mcp")]
    async fn handle_mcp_for_owner(
        this: gpui_kit::WeakEntity<Self>,
        request: conn_contract::AgentPanelRequest,
        owner: PanelOwner,
        window_handle: Option<gpui_kit::AnyWindowHandle>,
        mut resp: conn_contract::AgentPanelResponse,
        cx: &mut gpui_kit::AsyncApp,
    ) -> conn_contract::AgentPanelResponse {
        use crate::panels::addons::{
            MCP_ADDON_CALL_TOOL, MCP_ADDON_CONNECT_TOOL, MCP_ADDON_ID, McpAddonAction,
            McpAddonRoute, apply_mcp_addon_result, current_mcp_addon_route,
        };
        const LEGACY_MCP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
        let Some(window_handle) = window_handle else {
            resp.ok = false;
            resp.error = Some("Conn window closed.".to_owned());
            return resp;
        };
        let canonical = request.panel == conn_contract::AgentPanelKind::Addon;
        let started = window_handle.update(cx, |_, window, cx| {
            this.update(cx, |app, cx| {
                let is_shown = app.thread_panels.owner() == Some(&owner);
                if let McpAddonRoute::Ineligible(error) = current_mcp_addon_route(&app.panel_addons)
                {
                    return Err(error);
                }
                let addon = app
                    .panel_addons
                    .iter()
                    .find(|addon| addon.manifest.id == MCP_ADDON_ID)
                    .cloned()
                    .ok_or_else(|| format!("Add-on panel '{MCP_ADDON_ID}' is not installed."))?;
                let target = app.owner_mcp_target(&owner)?;
                if addon.manifest.needs_project && !target.has_project {
                    return Err(format!(
                        "Add-on panel '{}' requires a project thread.",
                        addon.manifest.name
                    ));
                }
                if canonical {
                    let tool = request
                        .addon_tool
                        .as_deref()
                        .map(str::trim)
                        .filter(|tool| !tool.is_empty())
                        .ok_or_else(|| "Missing addonTool for call_tool request.".to_owned())?
                        .to_owned();
                    if !addon.manifest.tools.iter().any(|t| t.name == tool) {
                        return Err(format_unknown_addon_tool(
                            MCP_ADDON_ID,
                            &tool,
                            &addon.manifest.tools,
                        ));
                    }
                    let args = request
                        .addon_args
                        .clone()
                        .unwrap_or_else(|| serde_json::json!({}));
                    if let Err(error) = conn_panel_mcp::verify_store_readable() {
                        app.right_panel.update(cx, |panel, cx| {
                            panel.report_owner_mcp_preparation_failure(
                                &owner,
                                target.context,
                                &tool,
                                window,
                                cx,
                            );
                        });
                        return Err(error);
                    }
                    let rx = app.right_panel.update(cx, |panel, cx| {
                        panel.invoke_owner_mcp_tool(
                            &owner,
                            target.context,
                            &tool,
                            args,
                            crate::panels::web_panel::TOOL_CALL_TIMEOUT,
                            window,
                            cx,
                        )
                    });
                    return Ok::<_, String>((None, rx));
                }
                let tool = if request.mcp_call.is_some() {
                    MCP_ADDON_CALL_TOOL
                } else {
                    MCP_ADDON_CONNECT_TOOL
                };
                let selection = if is_shown {
                    conn_panel_mcp::AgentSelectionPolicy::Select
                } else {
                    conn_panel_mcp::AgentSelectionPolicy::Preserve
                };
                let project_key = target.storage_project_key().to_owned();
                let prepared = app.right_panel.update(cx, |panel, cx| {
                    panel.prepare_mcp_addon_action(
                        Some(project_key.as_str()),
                        selection,
                        request.mcp_server.clone(),
                        request.mcp_call.clone(),
                        window,
                        cx,
                    )
                });
                let action = match prepared {
                    Ok(action) => action,
                    Err(error) => {
                        app.right_panel.update(cx, |panel, cx| {
                            panel.report_owner_mcp_preparation_failure(
                                &owner,
                                target.context,
                                tool,
                                window,
                                cx,
                            );
                        });
                        return Err(error);
                    }
                };
                let (tool, args) = action.tool_call();
                let rx = app.right_panel.update(cx, |panel, cx| {
                    panel.invoke_owner_mcp_tool(
                        &owner,
                        target.context,
                        tool,
                        args,
                        LEGACY_MCP_TIMEOUT,
                        window,
                        cx,
                    )
                });
                Ok((Some(action), rx))
            })
        });
        let (action, rx): (Option<McpAddonAction>, _) = match started {
            Ok(Ok(Ok(started))) => started,
            Ok(Ok(Err(error))) => {
                resp.ok = false;
                resp.error = Some(error);
                return resp;
            }
            _ => {
                resp.ok = false;
                resp.error = Some("Conn window closed.".to_owned());
                return resp;
            }
        };
        match (rx.await, action) {
            (Ok(Ok(value)), Some(action)) => apply_mcp_addon_result(&action, value, &mut resp),
            (Ok(Ok(value)), None) => resp.addon_result = Some(value),
            (Ok(Err(error)), _) => {
                resp.ok = false;
                resp.error = Some(error);
            }
            (Err(_), action) => {
                resp.ok = false;
                resp.error = Some(
                    match action {
                        Some(McpAddonAction::Connect { .. }) => "MCP connect cancelled.",
                        Some(McpAddonAction::Call { .. }) => "MCP tool call cancelled.",
                        None => "Panel tool call cancelled.",
                    }
                    .to_owned(),
                );
            }
        }
        resp
    }

    fn validate_and_open_addon_for_tool(
        &mut self,
        addon_id: &str,
        tool_name: &str,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        #[cfg(feature = "panel-api")]
        if crate::panels::addons::routes_to_configured_web_api(addon_id, &self.panel_addons) {
            let entry = crate::panels::addons::builtin_web_api_catalog_entry();
            if !entry.tools.iter().any(|t| t.name == tool_name) {
                return Err(format_unknown_addon_tool(addon_id, tool_name, &entry.tools));
            }
            self.select_right_panel_tab(conn_state::RightPanelTab::Api, cx);
            return Ok(());
        }

        let addon = self.resolve_panel_addon(addon_id, Some(tool_name), cx);
        let Some(addon) = addon else {
            #[cfg(feature = "panel-api")]
            if addon_id == crate::panels::addons::LEGACY_API_PANEL_ID {
                return Err(
                    "The API panel is not installed in this build (set CONN_WEB_PANEL_API_URL to use a web API panel)."
                        .to_owned(),
                );
            }
            return Err(format!("Add-on panel '{addon_id}' is not installed."));
        };

        if addon.manifest.needs_project && !self.shown_thread_has_project() {
            return Err(format!(
                "Add-on panel '{}' requires a project thread.",
                addon.manifest.name
            ));
        }

        if !addon.manifest.tools.iter().any(|t| t.name == tool_name) {
            return Err(format_unknown_addon_tool(
                &addon.manifest.id,
                tool_name,
                &addon.manifest.tools,
            ));
        }

        self.select_right_panel_tab(conn_state::RightPanelTab::Addon(addon.manifest.id), cx);
        Ok(())
    }
}

/// Authoritative shell resolution for an owner-scoped MCP request.
#[cfg(feature = "panel-mcp")]
struct OwnerMcpTarget {
    context: crate::panels::web_panel::WebPanelContext,
    has_project: bool,
}

#[cfg(feature = "panel-mcp")]
impl OwnerMcpTarget {
    fn storage_project_key(&self) -> &str {
        self.context
            .project_id
            .as_deref()
            .unwrap_or(conn_mcp_client::bridge::DEFAULT_PROJECT_KEY)
    }
}

/// Whether `request` is an MCP action an agent may run for its own thread while another is shown:
/// a legacy `mcp_connect` / `mcp_call`, or `call_tool` on the MCP add-on.
#[cfg(feature = "panel-mcp")]
fn is_owner_mcp_action(request: &conn_contract::AgentPanelRequest) -> bool {
    use conn_contract::AgentPanelKind;
    match request.panel {
        AgentPanelKind::Mcp => request.mcp_server.is_some() || request.mcp_call.is_some(),
        AgentPanelKind::Addon => {
            request.addon_action.as_deref() == Some("call_tool")
                && request.addon_id.as_deref().map(str::trim)
                    == Some(crate::panels::addons::MCP_ADDON_ID)
        }
        _ => false,
    }
}

fn format_unknown_addon_tool(
    panel_id: &str,
    tool_name: &str,
    declared: &[crate::panels::addons::PanelAddonTool],
) -> String {
    if declared.is_empty() {
        return format!("Add-on panel '{panel_id}' does not declare any tools.");
    }
    let names: Vec<&str> = declared.iter().map(|t| t.name.as_str()).collect();
    format!(
        "Panel '{panel_id}' does not declare tool '{tool_name}'. Available tools: {}.",
        names.join(", ")
    )
}

#[cfg(all(test, feature = "panel-mcp"))]
#[test]
fn remote_scratch_thread_finds_unowned_legacy_bucket() {
    use crate::panels::McpEditorScope;
    let raw = "project:2841f20a820e72ff";
    let env = "19d47977";
    let McpEditorScope::Scratch(key) = ConnApp::mcp_scope(Some(env), Some(raw), |_| true) else {
        panic!("remote scratch lost its project");
    };
    let mut store = conn_mcp_client::store::McpServerStore::default();
    for (id, name) in [("saved-id", "Existing server"), ("draft-id", "")] {
        store
            .project_mut(raw)
            .add(conn_mcp_client::servers::McpServerDraft {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            });
    }
    assert_eq!(store.unclaimed_legacy_project(env, raw, &key), Some(2));
    assert!(
        store
            .legacy_assignment_hint(&key)
            .unwrap()
            .contains("assign_legacy_servers")
    );
}
