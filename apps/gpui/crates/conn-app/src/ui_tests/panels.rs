//! Agent panel tests: database queries, project-less threads, screenshots, AX labels, file links and lazy panels.

use std::time::Duration;

use conn_state::{ShellState, TimelineEntry};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::json;

use crate::app::ConnApp;

use super::{
    ThreadSeedSpec, fixture_server_config, headless_shot_context, kitchen_sink_shell,
    kitchen_sink_thread, linked_mini_shell, make_thread_shell, mount_two_thread_app,
    mount_with_agent_node, orbit_filed_thread, panel_request, render_frames, spawn_scratch_server,
    two_project_shell, wait_for_tag,
};

/// A database the test never reaches: a SQLite file that does not exist.
#[cfg(feature = "panel-database")]
fn unreachable_database() -> conn_database::api::PanelConnection {
    let mut connection = conn_database::api::new_connection(None);
    connection.name = "test".to_owned();
    connection.connection.driver = conn_database::DatabaseDriver::Sqlite;
    connection.connection.database = "/nonexistent/conn-thread-panel-test.sqlite".to_owned();
    connection
}

/// An agent's query for a thread the user is not looking at waits in that thread's Database
/// editor (`openDatabaseQuery`). It lands only once that thread shows, its project's
/// connections have loaded and one is chosen; an older Vault load answering late does not
/// count. Running it needs the panel on screen, so the agent hears where the query is.
#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn a_background_database_query_waits_for_its_thread_and_connections(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    let ask = |run: bool| {
        panel_request(json!({
            "requestId": "req-sql",
            "threadId": "thread-other",
            "panel": "database",
            "sql": "select 2",
            "run": run,
            "focusWindow": true,
        }))
    };
    let shown = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.prepare_background_panel_for_test(&ask(false), window, cx)
            })
        })
        .expect("window");
    assert_eq!(shown, None);
    let ran = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.prepare_background_panel_for_test(&ask(true), window, cx)
            })
        })
        .expect("window");
    assert_eq!(
        ran.as_deref(),
        Some("not on thread The query is in its Database panel.")
    );
    let database = cx.update(|cx| {
        app.read(cx)
            .right_panel_for_test()
            .read(cx)
            .database_for_test()
            .expect("database panel mounted by background sql")
    });
    let other = cx.update(|cx| app.read(cx).panel_owner_for_test("thread-other"));
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout().selected_thread_id.as_deref(),
            Some("thread-selected"),
            "an agent never switches threads"
        );
        assert!(app.right_panel_tabs().tabs().is_empty());
        assert_eq!(
            database.read(cx).pending_sql_for_test(&other).as_deref(),
            Some("select 2")
        );
    });

    // Two Vault loads overlap, as a Refresh while the first still runs.
    let (first, second) = cx.update(|cx| {
        database.update(cx, |db, _| {
            (
                db.begin_vault_load_for_test(),
                db.begin_vault_load_for_test(),
            )
        })
    });
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    cx.update(|cx| {
        let app = app.read(cx);
        assert!(app.layout().right_panel_open);
        assert_eq!(
            app.right_panel_tabs().active(),
            Some(&conn_state::PanelSurface::Kind(
                conn_state::RightPanelTab::Database
            ))
        );
    });
    let waiting =
        |cx: &mut TestAppContext| cx.update(|cx| database.read(cx).pending_sql_for_test(&other));
    assert!(waiting(cx).is_some(), "the connections are still loading");
    cx.update(|cx| {
        database.update(cx, |db, cx| {
            db.finish_vault_load_for_test(first, vec![unreachable_database()], cx)
        })
    });
    assert!(
        waiting(cx).is_some(),
        "the older load's answer does not count"
    );
    cx.update(|cx| {
        database.update(cx, |db, cx| {
            db.finish_vault_load_for_test(second, vec![unreachable_database()], cx)
        })
    });
    assert!(
        waiting(cx).is_some(),
        "the panel never opens a database nobody chose, so the query keeps waiting"
    );
    cx.update(|cx| database.update(cx, |db, cx| db.choose_first_connection_for_test(cx)));
    assert_eq!(waiting(cx), None);
    assert_eq!(
        cx.update(|cx| database.read(cx).sql_for_test()).as_deref(),
        Some("select 2"),
        "the query is in the chosen connection's editor"
    );
}

/// The folder the Files tree lists, and the line it shows while it has nothing to list.
fn files_tree(
    cx: &mut TestAppContext,
    app: &gpui_kit::Entity<ConnApp>,
) -> (Option<String>, Option<&'static str>) {
    cx.read(|cx| {
        let files = app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .files_for_test();
        let (root, _, status) = files.read(cx).tree_for_test();
        (root.map(str::to_owned), status)
    })
}

/// A thread without a project (General) has Files like every thread: the launcher (`Open a
/// surface`), the `+` menu and the tab strip offer it, every way in opens it, and it lists the
/// folder the agent runs in, the server's scratch folder (Nick, 2026-12-03). Before, Files was
/// left out of both lists and a request to open it opened Tasks, so Nick could not read a
/// No project thread's `AGENTS.md`. MCP, API and Database work in every thread too.
#[gpui_kit::test]
fn a_thread_without_a_project_offers_files_and_lists_its_folder(cx: &mut TestAppContext) {
    use conn_state::{PanelSurface, RightPanelTab};
    let files = PanelSurface::Kind(RightPanelTab::Files);
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_scratch_project_for_test(Some("proj-other"));
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    let offered_with_a_project = cx.read(|cx| app.read(cx).offered_and_visible_tabs_for_test().0);
    assert!(offered_with_a_project.contains(&RightPanelTab::Files));

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    cx.update(|cx| {
        let (offered, _) = app.read(cx).offered_and_visible_tabs_for_test();
        assert_eq!(
            offered, offered_with_a_project,
            "General offers what a project thread offers, Files included"
        );
    });
    assert_eq!(
        RightPanelTab::from_menu_shortcut("f"),
        Some(RightPanelTab::Files)
    );

    // The empty panel lists Files, and its row opens the tree.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("right-panel-launcher-files").is_some(),
            "`Open a surface` lists Files on a thread without a project"
        );
        window.click("right-panel-launcher-files", cx);
        window.render_frame(cx);
    });
    let shows_files = |cx: &mut TestAppContext, way: &str| {
        cx.update(|cx| {
            let app = app.read(cx);
            assert_eq!(app.right_panel_tabs().active(), Some(&files), "{way}");
            assert_eq!(app.layout().right_panel_tab, RightPanelTab::Files, "{way}");
            assert!(app.layout().right_panel_open, "{way}");
            let (_, visible) = app.offered_and_visible_tabs_for_test();
            assert!(visible.contains(&files), "{way}: the strip shows the tab");
        });
    };
    shows_files(cx, "the launcher");
    // It lists the folder the agent sits in: the scratch project's root.
    let (root, _) = files_tree(cx, &app);
    assert_eq!(root.as_deref(), Some("/tmp/orbit-parity"));

    // The `+` menu lists it too.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(RightPanelTab::Tasks, cx);
            app.open_right_panel_add_menu_for_test(cx);
        })
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("right-panel-add-Files", cx);
        window.render_frame(cx);
    });
    shows_files(cx, "the + menu");

    // The other ways in: the menu's `F` key (add), and the header's `Open in Files`, the
    // command palette and an agent's `panel_open` (select).
    for way in ["add", "select"] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.add_right_panel_tab(RightPanelTab::Tasks, cx);
                match way {
                    "add" => app.add_right_panel_tab(RightPanelTab::Files, cx),
                    _ => app.select_right_panel_tab(RightPanelTab::Files, cx),
                }
            })
        });
        render_frames(cx, window);
        shows_files(cx, way);
    }
    // A single file (a chat link) opens as before.
    let file = PanelSurface::File("AGENTS.md".into());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(file.clone(), cx)
        })
    });
    render_frames(cx, window);
    cx.update(|cx| assert_eq!(app.read(cx).right_panel_tabs().active(), Some(&file)));
}

/// An agent's `panel_open` for Files on a No project thread opens Files there, on screen or
/// waiting in that thread's panel. Before, both opened Tasks.
#[gpui_kit::test]
fn an_agent_opens_files_on_a_thread_without_a_project(cx: &mut TestAppContext) {
    use conn_state::{PanelSurface, RightPanelTab};
    let files = PanelSurface::Kind(RightPanelTab::Files);
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_scratch_project_for_test(Some("proj-other"));
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    let request = || {
        panel_request(json!({
            "requestId": "req-open-files",
            "threadId": "thread-other",
            "panel": "files",
            "focusWindow": false,
        }))
    };
    // The user is on another thread: Files waits in the No project thread's panel.
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_files_action_for_test(request(), None, None, cx)
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
    let response = answer.try_recv().expect("answered");
    assert!(response.panel.ok, "{:?}", response.panel.error);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    cx.update(|cx| {
        let app = app.read(cx);
        assert_eq!(app.right_panel_tabs().active(), Some(&files));
        assert!(app.offered_and_visible_tabs_for_test().1.contains(&files));
    });
    // The user is on the thread: it opens at once.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(RightPanelTab::Tasks, cx)
        })
    });
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_files_action_for_test(request(), None, None, cx)
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
    let response = answer.try_recv().expect("answered");
    assert!(response.panel.ok, "{:?}", response.panel.error);
    cx.update(|cx| assert_eq!(app.read(cx).right_panel_tabs().active(), Some(&files)));
}

/// An agent's `files_selection` works on a thread without a project as on any thread: that
/// thread has a Files view to answer. Before, it was refused with "Files isn't available on
/// threads without a project." `files_reveal` needs a server to read the file from; see
/// `an_agents_files_reveal_succeeds_on_a_connected_no_project_thread`.
#[gpui_kit::test]
fn files_selection_works_on_a_thread_without_a_project(cx: &mut TestAppContext) {
    use conn_contract::source::FilesAction;
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_scratch_project_for_test(Some("proj-other"));
            app.learn_primary_environment_for_test("env-a", cx);
        })
    });
    let ask = |cx: &mut TestAppContext, thread: &str, action: FilesAction| {
        let request = panel_request(json!({
            "requestId": "req-files",
            "threadId": thread,
            "panel": "files",
            "focusWindow": false,
        }));
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_files_action_for_test(request, Some(action), None, cx)
            })
        })
    };
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    for thread in ["thread-other", "thread-selected"] {
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread(thread, cx)));
        render_frames(cx, window);
        let mut answer = ask(cx, thread, FilesAction::Selection);
        render_frames(cx, window);
        cx.run_until_parked();
        let response = answer.try_recv().expect("answered");
        assert!(response.panel.ok, "{thread}: {:?}", response.panel.error);
        assert!(
            response.selection.is_none(),
            "{thread}: nothing is selected"
        );
    }
    // A request for a thread that is not on screen is still told so: the project thread
    // shows now, and the No project thread asks.
    let mut answer = ask(cx, "thread-other", FilesAction::Selection);
    cx.run_until_parked();
    let response = answer.try_recv().expect("answered at once");
    assert_eq!(
        response.panel.error.as_deref(),
        Some("The active thread changed.")
    );
}

/// A thread keeps its Files tab, shown and active, when its project turns out to be the
/// server's No project. Before, the tab hid and Tasks showed.
#[gpui_kit::test]
fn files_stays_when_a_threads_project_is_the_no_project(cx: &mut TestAppContext) {
    use conn_state::{PanelSurface, RightPanelTab};
    let files = PanelSurface::Kind(RightPanelTab::Files);
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(RightPanelTab::Files, cx);
            app.add_right_panel_tab(RightPanelTab::Database, cx);
            app.select_right_panel_tab(RightPanelTab::Files, cx);
        })
    });
    render_frames(cx, window);
    for scratch in [Some("proj-parity"), None] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_scratch_project_for_test(scratch);
                app.select_thread("thread-selected", cx);
            })
        });
        render_frames(cx, window);
        cx.update(|cx| {
            let app = app.read(cx);
            let (offered, visible) = app.offered_and_visible_tabs_for_test();
            assert!(offered.contains(&RightPanelTab::Files), "{scratch:?}");
            assert!(visible.contains(&files), "{scratch:?}");
            assert_eq!(app.right_panel_tabs().active(), Some(&files), "{scratch:?}");
            assert_eq!(app.layout().right_panel_tab, RightPanelTab::Files);
        });
    }
}

/// Renders the right panel's header and `+` menu offscreen for a thread with a project and one
/// without, in Dark Ocean and Light. It opens no window on screen and takes no focus.
///
/// `CONN_FILES_SHOTS_DIR=<dir> cargo test -p conn-app render_no_project_panel_screenshots -- --ignored`
#[cfg(target_os = "macos")]
#[test]
#[ignore = "writes PNGs; set CONN_FILES_SHOTS_DIR"]
fn render_no_project_panel_screenshots() {
    use conn_state::RightPanelTab;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
    let Some(dir) = std::env::var_os("CONN_FILES_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = headless_shot_context();
    for (theme_id, theme_label) in [("dark-ocean", "dark"), ("t3-code-light", "light")] {
        for (thread, scratch, label) in [
            ("thread-selected", None, "project"),
            ("thread-other", Some("proj-other"), "no-project"),
        ] {
            let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, app) = ctx.update(|cx| {
                gpui_kit::init(cx);
                crate::fonts::register(cx);
                crate::theme::apply_kit_theme(&tokens, cx);
                crate::app::register_keybindings(cx);
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Point::default(),
                            size(px(1100.0), px(420.0)),
                        ))),
                        focus: false,
                        show: false,
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let tokens = tokens.clone();
                        cx.new(|cx| ConnApp::new(theme.id, tokens, None, window, cx))
                    },
                )
                .expect("a window")
            });
            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    let mut shell = two_project_shell();
                    shell.threads.push(make_thread_shell(ThreadSeedSpec {
                        id: "thread-other",
                        project_id: "proj-other",
                        title: "General question",
                        status: "completed",
                        activity_run_status: None,
                        pinned_at: None,
                        settled_at: None,
                        pending_kind: None,
                    }));
                    shell.synchronized = true;
                    app.set_shell(shell, cx);
                    app.set_scratch_project_for_test(scratch);
                    app.learn_primary_environment_for_test("env-a", cx);
                    app.select_thread(thread, cx);
                    // A project thread has Files open next to Database and Tasks.
                    for tab in [
                        RightPanelTab::Files,
                        RightPanelTab::Database,
                        RightPanelTab::Tasks,
                    ] {
                        app.add_right_panel_tab(tab, cx);
                    }
                    app.open_right_panel_add_menu_for_test(cx);
                });
            });
            for _ in 0..4 {
                ctx.update_window(window, |_, w, c| w.render_frame(c))
                    .expect("a frame");
                ctx.run_until_parked();
            }
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            image
                .save(dir.join(format!("menu-{label}-{theme_label}.png")))
                .expect("a saved PNG");
        }
    }
}

/// Renders the hover card of an Orbit-filed thread offscreen, in Dark Ocean and Light. It opens
/// no window on screen and takes no focus.
///
/// `CONN_HOVERCARD_SHOTS_DIR=<dir> cargo test -p conn-app render_hover_card_orbit_project_screenshots -- --ignored`
#[cfg(target_os = "macos")]
#[test]
#[ignore = "writes PNGs; set CONN_HOVERCARD_SHOTS_DIR"]
fn render_hover_card_orbit_project_screenshots() {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
    let Some(dir) = std::env::var_os("CONN_HOVERCARD_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = headless_shot_context();
    for (theme_id, theme_label) in [("dark-ocean", "dark"), ("t3-code-light", "light")] {
        let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
        let tokens = conn_theme::Tokens::derive(&theme);
        let (window, app) = ctx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::register(cx);
            crate::theme::apply_kit_theme(&tokens, cx);
            crate::app::register_keybindings(cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(900.0), px(380.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let tokens = tokens.clone();
                    cx.new(|cx| ConnApp::new(theme.id, tokens, None, window, cx))
                },
            )
            .expect("a window")
        });
        ctx.update(|cx| {
            app.update(cx, |app, cx| {
                let parity = two_project_shell();
                let mut shell = ShellState::from_parts(
                    parity.projects,
                    vec![orbit_filed_thread()],
                    Vec::new(),
                    Some(1),
                );
                shell.synchronized = true;
                app.set_shell(shell, cx);
                app.set_server_config_for_test(fixture_server_config(), cx);
                app.learn_primary_environment_for_test("env-a", cx);
                app.open_thread_hover_for_test("thread-orbit-filed", cx);
            });
        });
        for _ in 0..5 {
            ctx.update_window(window, |_, w, c| w.render_frame(c))
                .expect("a frame");
            ctx.run_until_parked();
        }
        let image = ctx.capture_screenshot(window).expect("a screenshot");
        image
            .save(dir.join(format!("hover-card-orbit-{theme_label}.png")))
            .expect("a saved PNG");
    }
}

/// Renders the pending secret request card offscreen with Save disabled (empty field) and enabled
/// (a value typed), in Dark Ocean and Light. In each shot the disabled Save keeps a visible,
/// non-transparent primary-tinted fill that differs from both the card and the enabled fill. It
/// opens no window on screen and takes no focus.
///
/// `CONN_DISABLED_PRIMARY_SHOTS_DIR=<dir> cargo test -p conn-app render_disabled_primary_secret_card_screenshots -- --ignored`
#[cfg(target_os = "macos")]
#[test]
#[ignore = "writes PNGs; set CONN_DISABLED_PRIMARY_SHOTS_DIR"]
fn render_disabled_primary_secret_card_screenshots() {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
    let Some(dir) = std::env::var_os("CONN_DISABLED_PRIMARY_SHOTS_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&dir);
    std::fs::create_dir_all(dir).expect("an output folder");
    let mut ctx = headless_shot_context();
    for (theme_id, theme_label) in [("dark-ocean", "dark"), ("t3-code-light", "light")] {
        let mut save_pixels = Vec::new();
        for (typed, state_label) in [("", "disabled"), ("sk-live-1234", "enabled")] {
            let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, app) = ctx.update(|cx| {
                gpui_kit::init(cx);
                crate::fonts::register(cx);
                crate::theme::apply_kit_theme(&tokens, cx);
                crate::app::register_keybindings(cx);
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Point::default(),
                            size(px(900.0), px(640.0)),
                        ))),
                        focus: false,
                        show: false,
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let tokens = tokens.clone();
                        cx.new(|cx| ConnApp::new(theme.id, tokens, None, window, cx))
                    },
                )
                .expect("a window")
            });
            let chat = ctx.update(|cx| app.read(cx).chat_for_test());
            let mut thread = kitchen_sink_thread();
            thread
                .entries
                .retain(|entry| !matches!(entry, TimelineEntry::UserInputRequest { .. }));
            for entry in &mut thread.entries {
                if let TimelineEntry::SecretRequest { url, .. } = entry {
                    *url = Some("https://example.com/sign-in".to_owned());
                }
            }
            ctx.update(|cx| {
                app.update(cx, |app, cx| {
                    app.set_shell(kitchen_sink_shell(), cx);
                    app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
                });
            });
            for _ in 0..3 {
                ctx.update_window(window, |_, w, c| w.render_frame(c))
                    .expect("a frame");
                ctx.run_until_parked();
            }
            if !typed.is_empty() {
                ctx.update_window(window, |_, w, c| {
                    chat.update(c, |chat, cx| {
                        chat.set_secret_input_for_test("secret-1", typed, w, cx);
                    });
                })
                .expect("typed");
                for _ in 0..3 {
                    ctx.update_window(window, |_, w, c| w.render_frame(c))
                        .expect("a frame");
                    ctx.run_until_parked();
                }
            }
            let (save, gap, scale) = ctx
                .update_window(window, |_, w, _| {
                    let save = w.find_by_label("Save").bounds();
                    let decline = w.find_by_label("Decline").bounds();
                    (save, decline.right(), w.scale_factor())
                })
                .expect("bounds");
            let image = ctx.capture_screenshot(window).expect("a screenshot");
            let at = |x: f32, y: f32| *image.get_pixel((x * scale) as u32, (y * scale) as u32);
            let y = f32::from(save.center().y);
            // Inside the pill's left end, and in the card between Decline and Save.
            let in_save = at(f32::from(save.left()) + 8.0, y);
            let between = at((f32::from(gap) + f32::from(save.left())) / 2.0, y);
            assert_ne!(
                in_save, between,
                "{theme_label} {state_label}: Save has a fill of its own"
            );
            save_pixels.push(in_save);
            image
                .save(dir.join(format!("secret-card-{state_label}-{theme_label}.png")))
                .expect("a saved PNG");
        }
        assert_ne!(
            save_pixels[0], save_pixels[1],
            "{theme_label}: disabled Save is muted against the enabled one"
        );
    }
}

fn right_panel_card(window: &gpui_kit::Window, app: &ConnApp) -> gpui_kit::Quad {
    use gpui_kit::px;
    let geometry = conn_theme::ShellGeometry::default();
    let scale = window.scale_factor();
    let right = (window.viewport_size().width - px(geometry.shell_inset_px)).scale(scale);
    let fill = crate::theme::hsla(app.tokens_for_test().shell_card);
    window
        .painted_quads()
        .into_iter()
        .find(|quad| {
            quad.bounds.right() == right
                && quad.bounds.top() == px(geometry.header_height_px).scale(scale)
                && quad.background == fill.into()
        })
        .expect("the right panel card")
}

#[gpui_kit::test]
fn right_panel_rounds_its_leading_corner_only_at_the_window_edge(cx: &mut TestAppContext) {
    use gpui_kit::px;
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Files, cx)
        })
    });
    for (sidebar, maximized) in [(true, false), (false, false), (false, true), (true, true)] {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                if app.layout().sidebar_open != sidebar {
                    app.toggle_sidebar(cx);
                }
                if app.right_panel_state_for_test().0 != maximized {
                    app.toggle_right_panel_maximized(cx);
                }
            })
        });
        render_frames(cx, window);
        cx.update_window(window, |_, window, cx| {
            let scale = window.scale_factor();
            let card = right_panel_card(window, app.read(cx));
            let exposed = maximized && !sidebar;
            assert_eq!(
                card.corner_radii.top_left,
                px(if exposed { 24.0 } else { 0.0 }).scale(scale)
            );
            assert_eq!(card.bounds.left() == px(4.0).scale(scale), exposed);
            assert_eq!(card.corner_radii.top_right, px(24.0).scale(scale));
        })
        .expect("the window is open");
    }
}

/// A loaded add-on frame fills its tab right up to the shell card's exposed curves.
#[cfg(all(target_os = "macos", feature = "panel-api"))]
#[test]
fn loaded_web_frame_follows_the_right_panel_card_corners() {
    use crate::panels::addons::{
        API_CLIENT_ADDON_ID, set_test_bundled_panels_dir, stage_bundled_api_client,
    };
    use crate::panels::shots;
    use gpui_kit::{RenderImage, px};
    use std::sync::Arc;

    let temp = tempfile::tempdir().unwrap();
    let _bundle = set_test_bundled_panels_dir(Some(stage_bundled_api_client(temp.path())));
    let mut ctx = headless_shot_context();
    let theme = conn_theme::theme_by_id("dark-ocean").unwrap();
    let tokens = conn_theme::Tokens::derive(&theme);
    let (window, app) = shots::open(
        &mut ctx,
        &tokens.clone(),
        (1100.0, 420.0),
        move |window, cx| ConnApp::new(theme.id, tokens, None, window, cx),
    );
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(
                conn_state::RightPanelTab::Addon(API_CLIENT_ADDON_ID.into()),
                cx,
            );
        })
    });
    ctx.run_until_parked();
    ctx.update_window(window, |_, w, cx| w.render_frame(cx))
        .unwrap();
    let surface = ctx.update(|cx| {
        let app = app.read(cx);
        let owner = app.panel_owner_for_test("thread-selected");
        app.right_panel_for_test()
            .read(cx)
            .owner_addon_host_for_test(&owner, API_CLIENT_ADDON_ID)
            .expect("mounted API add-on")
            .read(cx)
            .surface_for_test()
            .clone()
    });

    let frame_color = image::Rgba([255, 0, 255, 255]);
    let frame = Arc::new(RenderImage::new(vec![image::Frame::new(
        image::RgbaImage::from_pixel(1100, 420, frame_color),
    )]));
    for (sidebar, maximized) in [(false, true), (true, true), (true, false), (false, false)] {
        ctx.update(|cx| {
            app.update(cx, |app, cx| {
                if app.layout().sidebar_open != sidebar {
                    app.toggle_sidebar(cx);
                }
                if app.right_panel_state_for_test().0 != maximized {
                    app.toggle_right_panel_maximized(cx);
                }
            });
            surface.update(cx, |surface, cx| surface.set_frame_for_test(None, cx));
        });
        ctx.run_until_parked();
        let (bounds, scale) = ctx
            .update_window(window, |_, w, cx| {
                w.render_frame(cx);
                (right_panel_card(w, app.read(cx)).bounds, w.scale_factor())
            })
            .unwrap();
        let empty = ctx.capture_screenshot(window).unwrap();
        ctx.update(|cx| {
            surface.update(cx, |surface, cx| {
                surface.set_frame_for_test(Some(frame.clone()), cx)
            })
        });
        ctx.run_until_parked();
        ctx.update_window(window, |_, w, cx| w.render_frame(cx))
            .unwrap();
        let loaded = ctx.capture_screenshot(window).unwrap();
        for left in [true, false] {
            for top in [true, false] {
                // Both radii cut off 2px. Only the larger top radius cuts off 6px.
                // At 10px even the rounded top corner must show the frame.
                for inset in [2.0, 6.0, 10.0] {
                    let offset = px(inset).scale(scale);
                    let x = if left {
                        bounds.left() + offset
                    } else {
                        bounds.right() - offset
                    };
                    let y = if top {
                        bounds.top() + offset
                    } else {
                        bounds.bottom() - offset
                    };
                    let (x, y) = (x.as_f32() as u32, y.as_f32() as u32);
                    let exposed = !left || (!sidebar && maximized);
                    let outside = exposed && (inset == 2.0 || (top && inset == 6.0));
                    let expected = if outside {
                        *empty.get_pixel(x, y)
                    } else {
                        frame_color
                    };
                    assert_eq!(
                        *loaded.get_pixel(x, y),
                        expected,
                        "sidebar={sidebar} maximized={maximized} left={left} top={top} inset={inset}"
                    );
                }
            }
        }
    }
}

#[cfg(all(target_os = "macos", feature = "panel-web-toolbar"))]
#[test]
fn loaded_browser_footer_preserves_the_shell_corner_pixel() {
    use crate::panels::{set_test_declarative_browser_enabled, shots};
    use gpui_kit::RenderImage;
    use std::sync::Arc;

    let _browser_mode = set_test_declarative_browser_enabled(Some(false));
    let mut ctx = shots::context();
    let tokens = shots::tokens_for("dark-ocean");
    let (window, app) = shots::open(&mut ctx, &tokens.clone(), (1100.0, 420.0), move |w, cx| {
        ConnApp::new("dark-ocean".into(), tokens, None, w, cx)
    });
    ctx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
        })
    });
    ctx.run_until_parked();
    ctx.update_window(window, |_, w, cx| w.render_frame(cx))
        .unwrap();
    let page = ctx.update(|cx| {
        let app = app.read(cx);
        let id = app.right_panel_tabs().browser_ids().last().unwrap();
        app.browser_weak_for_test(id, cx)
            .unwrap()
            .upgrade()
            .unwrap()
    });
    let frame_color = image::Rgba([255, 0, 255, 255]);
    ctx.update(|cx| {
        page.update(cx, |page, cx| {
            page.restore("https://example.test/", cx);
            let image = image::RgbaImage::from_pixel(1100, 420, frame_color);
            page.set_frame_for_test(
                Arc::new(RenderImage::new(vec![image::Frame::new(image)])),
                cx,
            );
        })
    });
    let (x, y, inner_x) = ctx
        .update_window(window, |_, w, cx| {
            w.render_frame(cx);
            let card = right_panel_card(w, app.read(cx)).bounds;
            let scale = w.scale_factor();
            let right = card.right().as_f32();
            (
                (right - 2.0 * scale) as u32,
                (card.bottom().as_f32() - 2.0 * scale) as u32,
                (right - 24.0 * scale) as u32,
            )
        })
        .unwrap();
    let before = ctx.capture_screenshot(window).unwrap();
    assert_eq!(*before.get_pixel(inner_x, y - 10), frame_color);
    let shell_color = *before.get_pixel(x, y);
    assert_ne!(shell_color, frame_color);
    ctx.update(|cx| {
        page.update(cx, |page, cx| {
            page.laravel_toolbar().update(cx, |bar, cx| {
                bar.on_page_update(
                    serde_json::from_value(json!({"request_id": "r1", "profiler": {}})).unwrap(),
                    cx,
                );
                assert!(bar.is_visible());
            });
            cx.notify();
        })
    });
    ctx.update_window(window, |_, w, cx| w.render_frame(cx))
        .unwrap();
    let after = ctx.capture_screenshot(window).unwrap();
    assert_ne!(
        *after.get_pixel(inner_x, y - 10),
        frame_color,
        "footer covers the frame"
    );
    assert_eq!(
        *after.get_pixel(x, y),
        shell_color,
        "shell outside the footer arc"
    );
}

/// Presses at `from`, drags past the page to `to`, and releases there.
fn drag_out_of_page(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    from: gpui_kit::Point<gpui_kit::Pixels>,
    to: gpui_kit::Point<gpui_kit::Pixels>,
) {
    use gpui_kit::test::TestEventExt as _;
    let button = gpui_kit::MouseButton::Left;
    cx.update_window(window, |_, w, cx| {
        w.pointer_move(from, None, cx);
        w.pointer_down(from, button, cx);
        w.pointer_move(to, Some(button), cx);
        w.pointer_up(to, button, cx);
        w.render_frame(cx);
    })
    .expect("the window is open");
    cx.run_until_parked();
}

/// The pointer events a drag from 30px inside the page to 20px past its left edge, then 20px
/// past its top edge, sends the page, in page coordinates.
fn drags_past_the_page_edges(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    origin: gpui_kit::Point<gpui_kit::Pixels>,
    sent: impl Fn(&mut TestAppContext) -> Vec<(&'static str, i32, i32)>,
) {
    use gpui_kit::{point, px};
    let before = sent(cx).len();
    drag_out_of_page(
        cx,
        window,
        origin + point(px(30.0), px(60.0)),
        origin + point(px(-20.0), px(60.0)),
    );
    drag_out_of_page(
        cx,
        window,
        origin + point(px(60.0), px(30.0)),
        origin + point(px(60.0), px(-20.0)),
    );
    let drags: Vec<_> = sent(cx).into_iter().skip(before).collect();
    for (end, start) in [((-20, 60), (30, 60)), ((60, -20), (60, 30))] {
        let down = drags
            .iter()
            .position(|event| *event == ("down", start.0, start.1))
            .unwrap_or_else(|| panic!("the press at {start:?} reached the page: {drags:?}"));
        let rest = &drags[down..];
        assert!(
            rest.contains(&("move", end.0, end.1)),
            "the drag past the edge reaches the page at {end:?}: {drags:?}"
        );
        assert!(
            rest.contains(&("up", end.0, end.1)),
            "the release past the edge reaches the page at {end:?}: {drags:?}"
        );
    }
}

/// A drag that leaves the API add-on's page past its left or top edge keeps reporting where the
/// pointer is, negative offsets included.
#[cfg(feature = "panel-api")]
#[gpui_kit::test]
fn an_addon_drag_past_the_page_edge_keeps_its_signed_position(cx: &mut TestAppContext) {
    use crate::panels::addons::{
        API_CLIENT_ADDON_ID, set_test_bundled_panels_dir, stage_bundled_api_client,
    };

    let temp = tempfile::tempdir().unwrap();
    let _bundle = set_test_bundled_panels_dir(Some(stage_bundled_api_client(temp.path())));
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(
                conn_state::RightPanelTab::Addon(API_CLIENT_ADDON_ID.into()),
                cx,
            );
        })
    });
    render_frames(cx, window);
    let surface = cx.update(|cx| {
        let app = app.read(cx);
        let owner = app.panel_owner_for_test("thread-selected");
        app.right_panel_for_test()
            .read(cx)
            .owner_addon_host_for_test(&owner, API_CLIENT_ADDON_ID)
            .expect("mounted API add-on")
            .read(cx)
            .surface_for_test()
            .clone()
    });
    let origin = cx
        .read(|cx| surface.read(cx).page_origin_for_test())
        .expect("the page was laid out");
    drags_past_the_page_edges(cx, window, origin, |cx| {
        cx.read(|cx| surface.read(cx).sent_pointer_for_test().to_vec())
    });
}

/// A drag that leaves the Browser panel's page past its left or top edge keeps reporting where
/// the pointer is, negative offsets included.
#[gpui_kit::test]
fn a_browser_drag_past_the_page_edge_keeps_its_signed_position(cx: &mut TestAppContext) {
    let _browser_mode = crate::panels::set_test_declarative_browser_enabled(Some(false));
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.open_browser_tab("https://drag.example/".into(), false, cx);
        })
    });
    render_frames(cx, window);
    let page = cx
        .update(|cx| {
            let app = app.read(cx);
            let id = app.right_panel_tabs().browser_ids().last()?;
            app.browser_weak_for_test(id, cx)?.upgrade()
        })
        .expect("the shown tab has a browser");
    let origin = cx
        .read(|cx| page.read(cx).page_origin_for_test())
        .expect("the page was laid out");
    drags_past_the_page_edges(cx, window, origin, |cx| {
        cx.read(|cx| page.read(cx).sent_pointer_for_test().to_vec())
    });
}

/// Each thread keeps its own right panel: tabs, open state, maximize, terminal drawer and
/// width. They survive switching threads, and a restart through the saved file.
#[gpui_kit::test]
fn each_thread_keeps_its_whole_right_panel_across_switches_and_restarts(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!(
        "conn-thread-panels-{}",
        crate::commands::new_thread_id()
    ));
    let path = dir.join("thread-panels.json");
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.add_right_panel_tab(conn_state::RightPanelTab::Diff, cx);
            app.toggle_right_panel_maximized(cx);
            app.set_drawer_and_width_for_test(true, 820.0);
        })
    });
    render_frames(cx, window);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    cx.update(|cx| {
        let app = app.read(cx);
        assert!(!app.layout().right_panel_open && app.right_panel_tabs().tabs().is_empty());
        assert_eq!(
            app.right_panel_state_for_test(),
            (false, false, 820.0),
            "a thread never shown takes the width it finds"
        );
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Files, cx);
            app.set_drawer_and_width_for_test(false, 640.0);
            app.select_thread("thread-selected", cx);
        })
    });
    let diff = conn_state::PanelSurface::Kind(conn_state::RightPanelTab::Diff);
    cx.update(|cx| {
        let app = app.read(cx);
        assert!(app.layout().right_panel_open);
        assert_eq!(app.right_panel_tabs().active(), Some(&diff));
        assert_eq!(app.right_panel_state_for_test(), (true, true, 820.0));
    });
    cx.update(|cx| app.update(cx, |app, cx| app.save_thread_panels_for_test(cx)));
    cx.run_until_parked();
    assert!(path.exists());

    // A restart: a new window reads the file.
    let (_, restarted) = mount_two_thread_app(cx);
    cx.update(|cx| {
        restarted.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-other", cx);
        })
    });
    cx.update(|cx| {
        let app = restarted.read(cx);
        assert!(app.layout().right_panel_open);
        assert_eq!(
            app.right_panel_tabs().tabs(),
            [conn_state::PanelSurface::Kind(
                conn_state::RightPanelTab::Files
            )]
        );
        assert_eq!(app.right_panel_state_for_test(), (false, false, 640.0));
    });
    cx.update(|cx| restarted.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    cx.update(|cx| {
        let app = restarted.read(cx);
        assert_eq!(app.right_panel_tabs().active(), Some(&diff));
        assert_eq!(app.right_panel_state_for_test(), (true, true, 820.0));
    });
    let _ = std::fs::remove_dir_all(dir);
}

/// A Markdown link to a file opens it in the right panel on any thread, as in Conn's web app.
/// A General thread (no project of its own) shows the file too, not Tasks, and a link to a
/// workspace folder opens the Files tree.
#[gpui_kit::test]
fn a_file_link_opens_the_file_on_a_thread_without_a_project(cx: &mut TestAppContext) {
    use conn_contract::source::{SourceLines, SourceLocation};
    let (window, app) = mount_two_thread_app(cx);
    let file = "/Users/me/scratch/review-astra.md";
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_scratch_project_for_test(Some("proj-other"));
            app.select_thread("thread-other", cx);
            app.show_source_location(
                &SourceLocation {
                    path: file.to_owned(),
                    lines: Some(SourceLines {
                        start_line: 42,
                        end_line: 42,
                    }),
                },
                cx,
            );
        })
    });
    render_frames(cx, window);
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&conn_state::PanelSurface::File(file.to_owned()))
        );
    });

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.show_source_location(
                &SourceLocation {
                    path: "src/".to_owned(),
                    lines: None,
                },
                cx,
            );
        })
    });
    render_frames(cx, window);
    cx.update(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&conn_state::PanelSurface::Kind(
                conn_state::RightPanelTab::Files
            ))
        );
    });
}

/// A file link in a linked thread opens on that thread's own machine: the Files panel reads it
/// over the linked connection, never over this Mac's server. The file is missing there, so the
/// preview says so in place of any system dialog.
#[gpui_kit::test]
async fn a_file_link_in_a_linked_thread_reads_on_its_own_environment(cx: &mut TestAppContext) {
    use conn_contract::source::SourceLocation;
    cx.executor().allow_parking();
    let (primary_url, primary_tags, _primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, _agent_launch) = spawn_scratch_server("agent-scratch");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    for _ in 0..200 {
        cx.run_until_parked();
        if cx.read(|cx| app.read(cx).linked_connected_for_test("agent")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "agent",
                "agent",
                linked_mini_shell("/work/mini", "Mini diagnostics"),
                cx,
            );
        })
    });
    render_frames(cx, window);
    let linked_thread = cx.update(|cx| {
        app.read(cx)
            .shell()
            .threads
            .iter()
            .find(|t| t.title == "Mini diagnostics")
            .map(|t| t.id.clone())
            .expect("the linked thread is listed")
    });
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(&linked_thread, cx)));
    render_frames(cx, window);
    while primary_tags.try_recv().is_ok() {}

    let file = "/work/notes/plan.md";
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.show_source_location(
                &SourceLocation {
                    path: file.to_owned(),
                    lines: None,
                },
                cx,
            );
        })
    });
    let mut read_on_agent = false;
    let mut error = None;
    for _ in 0..300 {
        cx.run_until_parked();
        let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
        read_on_agent |= agent_tags.try_iter().any(|tag| tag == "projects.readFile");
        error = cx.read(|cx| {
            app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .files_for_test()
                .read(cx)
                .preview_error_for_test()
        });
        if read_on_agent && error.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(read_on_agent, "the linked machine reads the file");
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.readFile"),
        "this Mac's server never reads it"
    );
    assert_eq!(
        error,
        Some((file.to_owned(), "This file does not exist.".to_owned()))
    );
}

/// A chat file link opens where its thread's own server finds the file: at the path as written,
/// else by a search of the thread's folder for its file name. A name found nowhere leaves the
/// Files panel as it was and says so in the composer's banner.
#[gpui_kit::test]
async fn a_chat_file_link_opens_where_its_server_finds_the_file(cx: &mut TestAppContext) {
    use conn_contract::source::{SourceLines, SourceLocation};
    use conn_state::PanelSurface;
    cx.executor().allow_parking();
    let (primary_url, primary_tags, _primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, _agent_launch) = spawn_scratch_server("agent-scratch");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    for _ in 0..200 {
        cx.run_until_parked();
        if cx.read(|cx| app.read(cx).linked_connected_for_test("agent")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "agent",
                "agent",
                linked_mini_shell("/work/mini", "Mini diagnostics"),
                cx,
            );
        })
    });
    render_frames(cx, window);
    let linked_thread = cx.update(|cx| {
        app.read(cx)
            .shell()
            .threads
            .iter()
            .find(|t| t.title == "Mini diagnostics")
            .map(|t| t.id.clone())
            .expect("the linked thread is listed")
    });
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(&linked_thread, cx)));
    render_frames(cx, window);
    while primary_tags.try_recv().is_ok() {}

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let line = Some(SourceLines {
        start_line: 7,
        end_line: 7,
    });
    let mut click = |path: &str, relative: bool, until: &dyn Fn(&mut TestAppContext) -> bool| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.open_chat_file(
                    crate::chat::markdown::FileLink {
                        location: SourceLocation {
                            path: path.to_owned(),
                            lines: line,
                        },
                        relative,
                    },
                    cx,
                );
            })
        });
        for _ in 0..300 {
            cx.run_until_parked();
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            if until(cx) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    };
    let shows = |path: &'static str| {
        let app = app.clone();
        move |cx: &mut TestAppContext| {
            cx.read(|cx| {
                app.read(cx).right_panel_tabs().active()
                    == Some(&PanelSurface::File(path.to_owned()))
            })
        }
    };
    assert!(
        click("present.md", true, &shows("present.md")),
        "a file at the written path opens as written"
    );
    assert!(
        click("routing.md", true, &shows("docs/routing.md")),
        "a name found only by a search opens the shortest match"
    );
    let noted = |name: &'static str| {
        let chat = chat.clone();
        move |cx: &mut TestAppContext| {
            cx.read(|cx| chat.read(cx).error_for_test()) == Some(format!("File not found: {name}"))
        }
    };
    assert!(
        click("missing.md", true, &noted("missing.md")),
        "a missing name gets a note"
    );
    // An absolute link names one file: the search would find `docs/routing.md`, but the link
    // `/work/mini/routing.md` is shown as `routing.md` and is only checked.
    while agent_tags.try_recv().is_ok() {}
    assert!(
        click("routing.md", false, &noted("routing.md")),
        "a missing absolute link gets a note"
    );
    assert!(
        agent_tags
            .try_iter()
            .all(|tag| tag != "projects.searchEntries"),
        "an absolute link is never searched for"
    );
    assert!(
        shows("docs/routing.md")(cx),
        "the Files panel stays on the last file"
    );
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "filesystem.getMetadata" && tag != "projects.searchEntries"),
        "this Mac's server is never asked"
    );
}

#[gpui_kit::test]
fn lazy_right_panels_start_unmounted_and_mount_individually_on_tab_open(cx: &mut TestAppContext) {
    use conn_state::RightPanelTab;

    let (window, app) = mount_two_thread_app(cx);
    render_frames(cx, window);

    // Optional and inbox panels start unmounted.
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::API_CLIENT_ADDON_ID),
            "api-addon starts unmounted"
        );
        #[cfg(feature = "panel-database")]
        assert!(
            panel.database_for_test().is_none(),
            "database starts unmounted"
        );
        #[cfg(feature = "panel-mcp")]
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::MCP_ADDON_ID),
            "mcp-addon starts unmounted"
        );
        assert!(
            !panel.pull_requests_mounted_for_test(),
            "pull requests inbox starts unmounted"
        );
        assert!(!panel.diff_mounted_for_test(), "diff starts unmounted");
        assert!(!panel.device_mounted_for_test(), "device starts unmounted");
    });

    // Opening the Diff tab mounts only Diff.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Diff, cx);
        })
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(panel.diff_mounted_for_test(), "diff mounted on tab open");
        assert!(!panel.device_mounted_for_test(), "device stays unmounted");
        assert!(
            !panel.pull_requests_mounted_for_test(),
            "pull requests inbox stays unmounted"
        );
    });

    // Opening the Device tab mounts Device.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Device, cx);
        })
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            panel.device_mounted_for_test(),
            "device mounted on tab open"
        );
        assert!(
            !panel.pull_requests_mounted_for_test(),
            "pull requests inbox stays unmounted"
        );
    });

    // Opening the legacy API tab normalizes to `api-addon` without mounting other optional panels.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Api, cx);
        })
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            RightPanelTab::Addon(crate::panels::addons::API_CLIENT_ADDON_ID.to_owned()),
            "legacy API tab normalizes to api-addon"
        );
        #[cfg(feature = "panel-database")]
        assert!(
            panel.database_for_test().is_none(),
            "database stays unmounted"
        );
        #[cfg(feature = "panel-mcp")]
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::MCP_ADDON_ID),
            "mcp-addon stays unmounted"
        );
        assert!(
            !panel.pull_requests_mounted_for_test(),
            "pull requests inbox stays unmounted"
        );
    });

    // Opening PullRequests mounts only PullRequests.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::PullRequests, cx);
        })
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            panel.pull_requests_mounted_for_test(),
            "pull requests inbox mounted on tab open"
        );
        #[cfg(feature = "panel-database")]
        assert!(
            panel.database_for_test().is_none(),
            "database stays unmounted"
        );
        #[cfg(feature = "panel-mcp")]
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::MCP_ADDON_ID),
            "mcp-addon stays unmounted"
        );
    });

    // Opening the legacy MCP tab normalizes to `mcp-addon` without mounting Database.
    #[cfg(feature = "panel-mcp")]
    {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_right_panel_tab(RightPanelTab::Mcp, cx);
            })
        });
        render_frames(cx, window);
        cx.read(|cx| {
            let panel = app.read(cx).right_panel_for_test().read(cx);
            assert_eq!(
                app.read(cx).layout().right_panel_tab,
                RightPanelTab::Addon(crate::panels::addons::MCP_ADDON_ID.to_owned()),
                "legacy MCP tab normalizes to mcp-addon"
            );
            #[cfg(feature = "panel-database")]
            assert!(
                panel.database_for_test().is_none(),
                "database stays unmounted"
            );
        });
    }

    // Opening the legacy Linked items tab normalizes to `linked-items-addon`.
    {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.select_right_panel_tab(RightPanelTab::LinkedItems, cx);
            })
        });
        render_frames(cx, window);
        cx.read(|cx| {
            assert_eq!(
                app.read(cx).layout().right_panel_tab,
                RightPanelTab::Addon(crate::panels::addons::LINKED_ITEMS_ADDON_ID.to_owned()),
                "legacy LinkedItems tab normalizes to linked-items-addon"
            );
        });
    }

    // Discovered add-on panels stay unmounted until their tab is opened.
    let addon_dir = tempfile::TempDir::new().expect("tempdir for addon");
    std::fs::create_dir_all(addon_dir.path().join("dist")).expect("dist dir");
    std::fs::write(addon_dir.path().join("dist/index.html"), "<!doctype html>").expect("entry");
    let addon = crate::panels::addons::PanelAddon {
        manifest: crate::panels::addons::PanelAddonManifest {
            id: "demo-addon".to_owned(),
            name: "Demo Addon".to_owned(),
            icon: Some("plug".to_owned()),
            needs_project: false,
            entry: Some("dist/index.html".to_owned()),
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            settings: None,
            order: None,
            capabilities: vec!["api.send".to_owned()],
            webmcp: false,
            tools: Vec::new(),
        },
        root_dir: Some(std::fs::canonicalize(addon_dir.path()).expect("canonical addon root")),
        entry_rel_path: Some("dist/index.html".to_owned()),
        synced: false,
        bundled: false,
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_panel_addons_for_test(vec![addon], cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            !panel.addon_mounted_for_test("demo-addon"),
            "addon starts unmounted before tab open"
        );
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Addon("demo-addon".to_owned()), cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            panel.addon_mounted_for_test("demo-addon"),
            "addon mounts lazily on tab open"
        );
    });
}

#[gpui_kit::test]
fn turn_diff_request_mounts_diff_with_thread_context(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| app.select_thread("thread-selected", cx));
    });
    render_frames(cx, window);
    let panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    assert!(cx.read(|cx| !panel.read(cx).diff_mounted_for_test()));

    // A turn-diff click mounts Diff without a window, bound to the shown thread, so the
    // requested file waits to be revealed instead of being dropped.
    cx.update(|cx| {
        panel.update(cx, |panel, cx| {
            panel.open_turn_diff(None, Some("src/lib.rs".to_owned()), cx);
        });
    });
    let focus = cx.read(|cx| panel.read(cx).diff_focus_state(cx));
    let (_, reveal) = focus.expect("diff mounted by the turn-diff request");
    assert_eq!(reveal.as_deref(), Some("src/lib.rs"));
}

#[cfg(feature = "panel-database")]
#[gpui_kit::test]
fn agent_panel_dispatch_mounts_only_target_lazy_panel_with_context(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);

    // All lazy panels start unmounted.
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(!panel.addon_mounted_for_test(crate::panels::addons::API_CLIENT_ADDON_ID));
        assert!(panel.database_for_test().is_none());
        #[cfg(feature = "panel-mcp")]
        assert!(!panel.addon_mounted_for_test(crate::panels::addons::MCP_ADDON_ID));
        assert!(!panel.pull_requests_mounted_for_test());
        assert!(!panel.diff_mounted_for_test());
        assert!(!panel.device_mounted_for_test());
    });

    // Dispatch an agent database request for a background thread: mounts only Database with
    // the queued SQL, leaving other lazy panels unmounted.
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "lazy-db-req",
                    "threadId": "thread-other",
                    "panel": "database",
                    "sql": "select 42",
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let response = answer.try_recv().expect("dispatch answered").panel;
    assert!(response.ok, "{:?}", response.error);

    let other_owner = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-other"));
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::API_CLIENT_ADDON_ID),
            "api-addon stays unmounted"
        );
        #[cfg(feature = "panel-mcp")]
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::MCP_ADDON_ID),
            "mcp-addon stays unmounted"
        );
        assert!(
            !panel.pull_requests_mounted_for_test(),
            "pull requests stays unmounted"
        );
        let db = panel
            .database_for_test()
            .expect("database mounted by agent dispatch");
        assert_eq!(
            db.read(cx).pending_sql_for_test(&other_owner).as_deref(),
            Some("select 42")
        );
    });
}

#[gpui_kit::test]
fn agent_panels_list_tools_rescans_local_addons_live(cx: &mut TestAppContext) {
    let temp = tempfile::TempDir::new().expect("tempdir for panels");
    let _panels_guard = crate::panels::addons::set_test_panels_dir(temp.path().to_path_buf());

    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);

    // A catalog read leaves the right panel closed.
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "addon-list-1",
                    "threadId": "thread-other",
                    "panel": "addon",
                    "addonAction": "list_tools",
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let response = answer.try_recv().expect("list_tools answered").panel;
    assert!(
        response.ok,
        "list_tools should succeed: {:?}",
        response.error
    );
    assert!(
        cx.read(|cx| !app.read(cx).layout().right_panel_open),
        "list_tools must not open the right panel"
    );
    let panels = response
        .addon_result
        .as_ref()
        .and_then(|v| v.get("panels"))
        .and_then(serde_json::Value::as_array)
        .expect("addonResult.panels array");
    assert!(panels.is_empty(), "no add-ons installed initially");

    // 2. Write a brand-new add-on manifest onto disk AFTER startup: list_tools re-scans live
    //    with zero restart and updates RightPanel's discovered add-ons!
    let custom_dir = temp.path().join("custom-tool");
    std::fs::create_dir_all(custom_dir.join("dist")).expect("create dist dir");
    std::fs::write(custom_dir.join("dist/index.html"), "<!doctype html>").expect("write entry");
    std::fs::write(
        custom_dir.join("conn-panel.json"),
        r#"{
            "id": "custom-tool",
            "name": "Custom Tool",
            "icon": "plug",
            "needsProject": false,
            "entry": "dist/index.html",
            "tools": [
                {
                    "name": "ping",
                    "description": "Ping the custom panel",
                    "inputSchema": { "type": "object", "properties": {} }
                }
            ]
        }"#,
    )
    .expect("write manifest");

    let mut answer2 = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "addon-list-2",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonAction": "list_tools",
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let response2 = answer2
        .try_recv()
        .expect("second list_tools answered")
        .panel;
    assert!(
        response2.ok,
        "second list_tools failed: {:?}",
        response2.error
    );
    let panels2 = response2
        .addon_result
        .as_ref()
        .and_then(|v| v.get("panels"))
        .and_then(serde_json::Value::as_array)
        .expect("addonResult.panels array");
    assert!(
        panels2.iter().any(|p| p["id"] == "custom-tool"
            && p["source"] == "local"
            && p["tools"]
                .as_array()
                .is_some_and(|t| t.iter().any(|tool| tool["name"] == "ping"))),
        "live re-scan should discover custom-tool and its ping tool: {panels2:?}"
    );
    cx.read(|cx| {
        let right = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            right
                .addons_arc()
                .iter()
                .any(|addon| addon.manifest.id == "custom-tool"),
            "RightPanel add-on list should be updated live"
        );
    });

    // 3. Filtering by addonId returns only the requested panel.
    let mut answer3 = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "addon-list-3",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "custom-tool",
                    "addonAction": "list_tools",
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let response3 = answer3
        .try_recv()
        .expect("filtered list_tools answered")
        .panel;
    assert!(
        response3.ok,
        "filtered list_tools failed: {:?}",
        response3.error
    );
    let panels3 = response3
        .addon_result
        .as_ref()
        .and_then(|v| v.get("panels"))
        .and_then(serde_json::Value::as_array)
        .expect("filtered addonResult.panels array");
    assert_eq!(panels3.len(), 1, "panelId filter narrows to one panel");
    assert_eq!(panels3[0]["id"], "custom-tool", "filtered id matches");
}

/// Selecting a linked owner while its background page loads must keep the bound call alive.
#[gpui_kit::test]
async fn a_cold_linked_panel_call_survives_selecting_its_thread(cx: &mut TestAppContext) {
    use crate::panels::web_panel::TestPanelPages;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    cx.executor().allow_parking();
    let temp = tempfile::TempDir::new().expect("panels directory");
    let addon = temp.path().join("cold-tool");
    std::fs::create_dir_all(addon.join("dist")).expect("create panel");
    std::fs::write(addon.join("dist/index.html"), "<!doctype html>").expect("entry");
    std::fs::write(
        addon.join("conn-panel.json"),
        r#"{
        "id": "cold-tool", "name": "Cold Tool", "icon": "plug",
        "entry": "dist/index.html", "needsProject": true,
        "tools": [{"name": "ping", "inputSchema": {"type": "object"}}]
    }"#,
    )
    .expect("manifest");
    let _guard = crate::panels::addons::set_test_panels_dir(temp.path().to_path_buf());

    struct Page {
        calls: AtomicUsize,
    }
    impl conn_preview_driver::Cdp for Page {
        fn send(&self, method: &str, params: serde_json::Value) -> conn_preview_driver::CdpFuture {
            assert_eq!(method, "Runtime.evaluate");
            let expr = params["expression"].as_str().unwrap();
            assert!(
                expr.contains(r#")("ping", {}, "#) && expr.ends_with(')'),
                "unexpected tool-call script: {expr}"
            );
            let calls = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move { Ok(json!({"result": {"value": {"calls": calls}}})) })
        }
        fn on_event(
            &self,
            _: conn_preview_driver::EventListener,
        ) -> conn_preview_driver::Subscription {
            conn_preview_driver::Subscription::new(|| {})
        }
    }
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |context| {
                #[cfg(feature = "panel-api")]
                assert_eq!(
                    context.requests_scope,
                    conn_api_client::store::ApiProjectScope::new("mini", "proj-parity", false)
                );
                #[cfg(not(feature = "panel-api"))]
                let _ = context;
                Arc::new(Page {
                    calls: AtomicUsize::new(0),
                })
            },
            loaded: false,
        });
        app.update(cx, |app, cx| {
            let mut linked = linked_mini_shell("/work/mini", "Linked project");
            // The linked and primary environments carry the same project ID.
            linked.projects[0].id = "proj-parity".into();
            linked.threads[0].project_id = "proj-parity".into();
            linked.projects[0].title = "Mini project".into();
            linked.threads[0].worktree_path = Some("/work/mini-feature".into());
            app.add_linked_shell_for_test("mini", "mini", linked, cx);
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);
    let owner = conn_state::PanelOwner::new("mini", "thread-mini");
    let mut reply = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "cold-ping", "threadId": "thread-mini", "panel": "addon",
                    "addonId": "cold-tool", "addonAction": "call_tool", "addonTool": "ping",
                    "focusWindow": false,
                })),
                Some("mini"),
                cx,
            )
        })
    });
    cx.run_until_parked();
    let host = cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout().selected_thread_id.as_deref(),
            Some("thread-selected")
        );
        app.right_panel_for_test()
            .read(cx)
            .owner_addon_host_for_test(&owner, "cold-tool")
            .expect("background page mounted")
    });
    assert_eq!(cx.read(|cx| host.read(cx).pending_tool_calls_for_test()), 1);
    assert!(matches!(
        reply.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    // The real selection path restores the parked host and refreshes its foreground context.
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-mini", cx)));
    cx.run_until_parked();
    cx.read(|cx| {
        let selected = app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .owner_addon_host_for_test(&owner, "cold-tool")
            .expect("same page restored");
        assert_eq!(selected.entity_id(), host.entity_id());
        assert_eq!(host.read(cx).pending_tool_calls_for_test(), 1);
    });
    cx.update(|cx| host.update(cx, |host, cx| host.page_loaded_for_test(cx)));
    cx.run_until_parked();
    let response = reply.await.expect("panel response").panel;
    assert!(response.ok, "{:?}", response.error);
    assert_eq!(response.addon_result, Some(json!({"calls": 1})));
    assert_eq!(cx.read(|cx| host.read(cx).pending_tool_calls_for_test()), 0);
}

#[cfg(feature = "panel-api")]
#[gpui_kit::test]
async fn parked_web_pages_protect_loading_and_running_calls(cx: &mut TestAppContext) {
    use crate::panels::addons::{
        API_CLIENT_ADDON_ID, set_test_bundled_panels_dir, stage_bundled_api_client,
    };
    use crate::panels::web_panel::{TestPanelPages, ToolCallContextScope, WebPanelContext};
    use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};
    use conn_state::{PanelOwner, RightPanelTab};

    static FINISH: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    struct WaitingPage;
    impl Cdp for WaitingPage {
        fn send(&self, _: &str, params: serde_json::Value) -> CdpFuture {
            if params["expression"]
                .as_str()
                .unwrap()
                .contains("flushSavedRequests")
            {
                return Box::pin(async { Ok(json!({"result":{"value":true}})) });
            }
            Box::pin(async {
                FINISH.acquire().await.unwrap().forget();
                Ok(json!({"result":{"value":"finished"}}))
            })
        }
        fn on_event(&self, _: EventListener) -> Subscription {
            Subscription::new(|| {})
        }
    }

    cx.executor().allow_parking();
    let temp = tempfile::tempdir().unwrap();
    let _bundle = set_test_bundled_panels_dir(Some(stage_bundled_api_client(temp.path())));
    let (window, app) = mount_two_thread_app(cx);
    let mut pages = Vec::new();
    let mut replies = Vec::new();
    for index in 0..10 {
        let page = cx
            .update_window(window, |_, window, cx| {
                cx.set_global(TestPanelPages {
                    make_page: |_| std::sync::Arc::new(WaitingPage),
                    loaded: index != 0,
                });
                let panel = app.read(cx).right_panel_for_test().clone();
                panel.update(cx, |panel, cx| {
                    let owner = PanelOwner::new("primary", format!("thread-{index}"));
                    let page = panel
                        .ensure_owner_web_panel(
                            &owner,
                            &RightPanelTab::Addon(API_CLIENT_ADDON_ID.into()),
                            WebPanelContext::default(),
                            window,
                            cx,
                        )
                        .unwrap();
                    if index < 2 {
                        replies.push(page.update(cx, |host, cx| {
                            host.invoke_tool_with(
                                "wait",
                                json!({}),
                                Duration::from_secs(30),
                                ToolCallContextScope::Bound,
                                cx,
                            )
                        }));
                    }
                    page.downgrade()
                })
            })
            .unwrap();
        pages.push(page);
    }
    let cold = pages[0]
        .upgrade()
        .expect("oldest page awaits its first load");
    assert_eq!(cx.read(|cx| cold.read(cx).pending_tool_calls_for_test()), 1);
    assert!(pages[1].upgrade().is_some(), "second page runs a tool");
    assert!(pages[2].upgrade().is_none() && pages[3].upgrade().is_none());
    assert_eq!(
        pages.iter().filter(|page| page.upgrade().is_some()).count(),
        8
    );

    cx.update(|cx| cold.update(cx, |page, cx| page.page_loaded_for_test(cx)));
    FINISH.add_permits(2);
    for reply in replies {
        assert_eq!(reply.await.unwrap().unwrap(), json!("finished"));
    }
}

#[gpui_kit::test]
fn agent_panels_call_tool_validates_and_routes_to_target_panel(cx: &mut TestAppContext) {
    cx.executor().allow_parking(); // CDP evaluations return on the Conn client runtime.
    let temp = tempfile::TempDir::new().expect("tempdir for panels");
    let custom_dir = temp.path().join("custom-tool");
    std::fs::create_dir_all(custom_dir.join("dist")).expect("create dist dir");
    std::fs::write(custom_dir.join("dist/index.html"), "<!doctype html>").expect("write entry");
    std::fs::write(
        custom_dir.join("conn-panel.json"),
        r#"{
            "id": "custom-tool",
            "name": "Custom Tool",
            "icon": "plug",
            "needsProject": false,
            "entry": "dist/index.html",
            "tools": [
                {
                    "name": "ping",
                    "description": "Ping the custom panel",
                    "inputSchema": { "type": "object" }
                }
            ]
        }"#,
    )
    .expect("write manifest");

    let _panels_guard = crate::panels::addons::set_test_panels_dir(temp.path().to_path_buf());

    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);

    // Headless GPUI supplies Chromium's Runtime.evaluate reply from a separate
    // counter on each mounted page. The request, host lifecycle and reply are real.
    struct Page {
        thread: String,
        count: std::sync::atomic::AtomicUsize,
    }
    impl conn_preview_driver::Cdp for Page {
        fn send(&self, method: &str, params: serde_json::Value) -> conn_preview_driver::CdpFuture {
            assert_eq!(method, "Runtime.evaluate");
            let expr = params["expression"].as_str().unwrap();
            assert!(
                expr.contains(r#")("ping", {}, "#) && expr.ends_with(')'),
                "unexpected tool-call script: {expr}"
            );
            let count = self
                .count
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let value = json!({"thread":self.thread, "count":count});
            Box::pin(async move { Ok(json!({"result":{"value":value}})) })
        }
        fn on_event(
            &self,
            _: conn_preview_driver::EventListener,
        ) -> conn_preview_driver::Subscription {
            conn_preview_driver::Subscription::new(|| {})
        }
    }
    cx.update(|cx| {
        cx.set_global(crate::panels::web_panel::TestPanelPages {
            make_page: |context| {
                std::sync::Arc::new(Page {
                    thread: context.thread_id.clone().unwrap(),
                    count: Default::default(),
                })
            },
            loaded: true,
        })
    });
    let ping = |cx: &mut TestAppContext, thread: &str| {
        let mut reply = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(
                    panel_request(json!({
                        "requestId": "ping", "threadId": thread, "panel": "addon",
                        "addonId": "custom-tool", "addonAction": "call_tool",
                        "addonTool": "ping", "focusWindow": true,
                    })),
                    None,
                    cx,
                )
            })
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            cx.run_until_parked();
            if let Ok(reply) = reply.try_recv() {
                assert!(reply.panel.ok, "{:?}", reply.panel.error);
                break reply.panel.addon_result.unwrap();
            }
            assert!(std::time::Instant::now() < deadline, "panel did not answer");
            std::thread::yield_now();
        }
    };
    let shown = "thread-selected";
    let other = "thread-other";
    let visible = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let layout = app.read(cx).layout();
            (
                layout.selected_thread_id.clone(),
                layout.right_panel_open,
                layout.right_panel_tab.clone(),
            )
        })
    };
    let before = visible(cx);
    assert_eq!(ping(cx, other), json!({"thread":other,"count":1}));
    assert_eq!(visible(cx), before);
    assert_eq!(ping(cx, shown), json!({"thread":shown,"count":1}));
    let before = visible(cx);
    assert_eq!(ping(cx, other), json!({"thread":other,"count":2}));
    assert_eq!(visible(cx), before);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(other, cx)));
    assert_eq!(ping(cx, other), json!({"thread":other,"count":3}));
    let before = visible(cx);
    assert_eq!(ping(cx, shown), json!({"thread":shown,"count":2}));
    assert_eq!(visible(cx), before);
    cx.update(|cx| {
        cx.remove_global::<crate::panels::web_panel::TestPanelPages>();
        app.update(cx, |app, cx| app.select_thread(shown, cx));
    });

    // 2. Unknown add-on id returns a clear error without opening the right panel.
    let mut unknown_panel = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "addon-call-unknown-panel",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "does-not-exist",
                    "addonAction": "call_tool",
                    "addonTool": "ping",
                    "focusWindow": true,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let unknown_panel_resp = unknown_panel
        .try_recv()
        .expect("unknown panel answered")
        .panel;
    assert!(!unknown_panel_resp.ok, "unknown panel must fail");
    assert!(
        unknown_panel_resp
            .error
            .as_deref()
            .is_some_and(|e| e.contains("not installed")),
        "unexpected error: {:?}",
        unknown_panel_resp.error
    );

    // 3. Unknown tool name on a known add-on fails with available tool names listed.
    let mut unknown_tool = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "addon-call-unknown-tool",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "custom-tool",
                    "addonAction": "call_tool",
                    "addonTool": "bogus",
                    "focusWindow": true,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let unknown_tool_resp = unknown_tool
        .try_recv()
        .expect("unknown tool answered")
        .panel;
    assert!(!unknown_tool_resp.ok, "unknown tool must fail");
    assert!(
        unknown_tool_resp
            .error
            .as_deref()
            .is_some_and(|e| e.contains("does not declare tool 'bogus'") && e.contains("ping")),
        "unexpected error: {:?}",
        unknown_tool_resp.error
    );

    // 4. Valid call_tool on a discovered add-on opens its tab and lazily mounts its WebPanelHost.
    assert_eq!(ping(cx, shown), json!({"thread":shown,"count":3}));
    cx.read(|cx| {
        let app_ref = app.read(cx);
        assert!(
            app_ref.layout().right_panel_open,
            "call_tool must open the right panel"
        );
        assert_eq!(
            app_ref.layout().right_panel_tab,
            conn_state::RightPanelTab::Addon("custom-tool".to_owned()),
            "call_tool must switch to the target add-on tab"
        );
        assert!(
            app_ref
                .right_panel_for_test()
                .read(cx)
                .addon_mounted_for_test("custom-tool"),
            "call_tool must mount the add-on WebPanelHost"
        );
    });
}

/// With the packaged MCP add-on installed, `mcp_connect` / `mcp_call` save or select the server
/// natively without connecting and go to the add-on once; the native panel never connects.
#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
fn legacy_mcp_actions_prepare_natively_and_run_once_in_the_mcp_addon(cx: &mut TestAppContext) {
    use conn_state::RightPanelTab;
    let temp = tempfile::TempDir::new().expect("tempdir");
    let resources = temp.path().join("Conn.app/Contents/Resources/panels");
    let addon_dir = resources.join("mcp-addon");
    std::fs::create_dir_all(addon_dir.join("dist")).expect("dist dir");
    std::fs::write(addon_dir.join("dist/index.html"), "<!doctype html>").expect("entry");
    std::fs::write(
        addon_dir.join("conn-panel.json"),
        r#"{ "id": "mcp-addon", "name": "MCP", "entry": "dist/index.html",
             "tools": [ { "name": "connect_server" }, { "name": "call_tool" } ] }"#,
    )
    .expect("manifest");
    let store_file = temp.path().join("mcp.json");
    let _user = crate::panels::addons::set_test_panels_dir(temp.path().join("user-panels"));
    let _bundle = crate::panels::addons::set_test_bundled_panels_dir(Some(resources));
    let _store = conn_mcp_client::disk::set_test_store_path(store_file.clone());

    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_scratch_project_for_test(Some("proj-other"));
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            use crate::panels::McpEditorScope;
            app.apply_event_for_test(
                conn_client::ClientEvent::Status(conn_client::ConnectionStatus::Reconnecting {
                    attempt: 1,
                }),
                cx,
            );
            app.select_thread("thread-other", cx);
            assert_eq!(
                app.right_panel_for_test().read(cx).mcp_scope_for_test(),
                &McpEditorScope::Unresolved
            );
            app.learn_primary_environment_for_test("env-a", cx);
            assert_eq!(
                app.right_panel_for_test().read(cx).mcp_scope_for_test(),
                &McpEditorScope::Scratch("env-a:proj-other".into())
            );
            app.select_thread("thread-selected", cx);
        })
    });
    render_frames(cx, window);
    let ask = |cx: &mut TestAppContext, thread: &str, body: serde_json::Value| {
        let mut request = json!({ "requestId": "req-mcp", "threadId": thread, "panel": "mcp", "focusWindow": false });
        if let (Some(target), Some(extra)) = (request.as_object_mut(), body.as_object()) {
            target.extend(extra.clone());
        }
        let mut rx = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(panel_request(request), None, cx)
            })
        });
        render_frames(cx, window);
        cx.run_until_parked();
        rx.try_recv().expect("answered").panel
    };
    let laravel = json!({
        "mcpServer": {
            "name": "Laravel",
            "url": "https://app.test/mcp",
            "headers": { "Authorization": "Bearer s3cret" },
            "env": { "APP_ENV": "local" }
        }
    });

    // Another thread's request runs through that thread's own MCP page, hidden: saved in its
    // project, and the shown thread's tab and MCP page are untouched. Headless tests cannot load
    // the page, so its one call answers "unavailable"; nothing falls back or retries.
    let other = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-other"));
    let shown_tab = cx.read(|cx| app.read(cx).layout().right_panel_tab.clone());
    let response = ask(cx, "thread-other", laravel.clone());
    assert!(
        !response.ok
            && response
                .error
                .as_deref()
                .is_some_and(|e| e.contains("unavailable")),
        "{response:?}"
    );
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.layout().right_panel_tab, shown_tab, "nothing selected");
        let panel = app.right_panel_for_test().read(cx);
        assert!(
            !panel.addon_mounted_for_test("mcp-addon"),
            "the shown thread's MCP page is not used"
        );
        assert!(
            panel.owner_mcp_host_for_test(&other),
            "the agent's own page"
        );
    });
    let persisted = std::fs::read_to_string(&store_file).expect("saved in scratch project bucket");
    assert!(
        persisted.contains("\"env-a:proj-other\"")
            && !persisted.contains("\"default\"")
            && persisted.contains("Bearer s3cret"),
        "{persisted}"
    );
    let saved_project = |key: &str| {
        serde_json::from_str::<conn_mcp_client::store::McpServerStore>(
            &std::fs::read_to_string(&store_file).expect("store file"),
        )
        .expect("valid store json")
        .project(key)
        .cloned()
    };
    let selected_project = "env-a:proj-parity";
    assert!(
        saved_project(selected_project).is_none(),
        "empty visible B must not get a blank stdio row"
    );

    // Foreground connect: saved and selected natively, then one connect_server in the add-on,
    // which headless tests cannot load, so its error is the answer and nothing falls back.
    let response = ask(cx, "thread-selected", laravel);
    assert!(
        !response.ok
            && response
                .error
                .as_deref()
                .is_some_and(|e| e.contains("unavailable")),
        "{response:?}"
    );
    assert!(response.mcp.is_none());
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(
            app.layout().right_panel_tab,
            RightPanelTab::Addon("mcp-addon".to_owned())
        );
        assert!(
            app.right_panel_for_test()
                .read(cx)
                .addon_mounted_for_test("mcp-addon")
        );
    });
    let saved = saved_project(selected_project).expect("project servers");
    let server = saved.selected().expect("selected").clone();
    assert_eq!(
        (server.name.as_str(), server.url.as_str()),
        ("Laravel", "https://app.test/mcp")
    );
    assert_eq!(server.headers[0].value, "Bearer s3cret");
    assert_eq!(server.env[0].value, "local");
    let persisted = std::fs::read_to_string(&store_file).expect("store persisted");
    assert!(persisted.contains("Bearer s3cret") && persisted.contains("APP_ENV"));

    // Same name again: updated in place, headers kept.
    let response = ask(
        cx,
        "thread-selected",
        json!({ "mcpServer": { "name": "laravel", "url": "https://app.test/sse", "transport": "sse" } }),
    );
    assert!(!response.ok);
    let saved = saved_project(selected_project).expect("project servers");
    let updated = saved.selected().expect("selected");
    assert_eq!(updated.id, server.id, "upserted");

    // Canonical `mcp-addon` `call_tool` for a background thread runs on that thread's own MCP
    // page without disturbing the shown thread's tab or selection.
    let mut canonical_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "req-canonical-bg",
                    "threadId": "thread-other",
                    "panel": "addon",
                    "focusWindow": false,
                    "addonId": "mcp-addon",
                    "addonAction": "call_tool",
                    "addonTool": "connect_server",
                    "addonArgs": { "server": "Laravel" }
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
    let canonical_resp = canonical_rx.try_recv().expect("answered").panel;
    assert!(
        !canonical_resp.ok
            && canonical_resp
                .error
                .as_deref()
                .is_some_and(|e| e.contains("unavailable")),
        "{canonical_resp:?}"
    );
    assert_eq!(
        saved_project(selected_project)
            .expect("project servers")
            .selected()
            .expect("selected")
            .id,
        server.id,
        "shown thread's selected server stays untouched"
    );

    // An unknown linked-environment owner with the same thread ID is refused with a concrete
    // reason and never borrows the local thread's MCP bridge or saved settings.
    let linked_same_id = conn_state::PanelOwner::new("linked-remote", "thread-selected");
    let mut linked_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "req-linked-same-id",
                    "threadId": "thread-selected",
                    "panel": "mcp",
                    "focusWindow": false,
                    "mcpServer": { "name": "Remote", "url": "https://remote.test/mcp" }
                })),
                Some("linked-remote"),
                cx,
            )
        })
    });
    render_frames(cx, window);
    cx.run_until_parked();
    let linked_resp = linked_rx.try_recv().expect("answered").panel;
    assert!(
        !linked_resp.ok
            && linked_resp
                .error
                .as_deref()
                .is_some_and(|e| e.contains("linked environment")),
        "{linked_resp:?}"
    );
    cx.read(|cx| {
        assert!(
            !app.read(cx)
                .right_panel_for_test()
                .read(cx)
                .owner_mcp_host_for_test(&linked_same_id),
            "no local MCP host allocated for an unknown linked origin"
        );
    });
    assert_eq!(updated.url, "https://app.test/sse");
    assert_eq!(updated.headers, server.headers);
    assert_eq!(
        saved.servers.iter().filter(|s| s.name == "laravel").count(),
        1
    );

    // An unknown server keeps the native message and calls nothing, with the MCP panel open.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Files, cx)
        })
    });
    let response = ask(
        cx,
        "thread-selected",
        json!({ "mcpCall": { "tool": "search", "arguments": {}, "server": "nope" } }),
    );
    assert!(
        response
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("No saved MCP server named \"nope\"")),
        "{:?}",
        response.error
    );
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            RightPanelTab::Addon("mcp-addon".to_owned()),
            "a failure before the call still opens the MCP panel"
        );
    });
    // A known one is selected and called once in the add-on, never natively.
    let response = ask(
        cx,
        "thread-selected",
        json!({ "mcpCall": { "tool": "search", "arguments": { "q": "x" } } }),
    );
    assert!(!response.ok && response.mcp_call.is_none(), "{response:?}");
    assert_eq!(
        saved_project(selected_project).and_then(|p| p.selected_id),
        Some(server.id.clone()),
        "default call uses the selected server"
    );

    // A settings write that fails (readable store, write denied) undoes the change and runs
    // nothing, preserving original bytes and selection.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let before_bytes = std::fs::read(&store_file).expect("read before ro");
        std::fs::set_permissions(&store_file, std::fs::Permissions::from_mode(0o444))
            .expect("chmod 0444");
        let response = ask(
            cx,
            "thread-selected",
            json!({ "mcpServer": { "name": "Other", "url": "https://other.test/mcp",
                                   "headers": { "Authorization": "Bearer other" } } }),
        );
        std::fs::set_permissions(&store_file, std::fs::Permissions::from_mode(0o600))
            .expect("restore 0600");
        assert!(
            !response.ok
                && response
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("could not save servers")),
            "{response:?}"
        );
        assert_eq!(
            std::fs::read(&store_file).expect("read after ro"),
            before_bytes
        );
        let saved = saved_project(selected_project).expect("project servers");
        assert!(saved.servers.iter().all(|s| s.name != "Other"), "undone");
        assert_eq!(saved.selected_id.as_deref(), Some(server.id.as_str()));
    }

    // MCP works in every thread (#573): without a project the call still goes to the add-on
    // (whose manifest here needs no project), once, and the native panel never runs it.
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-other", cx)));
    render_frames(cx, window);
    // Shown now, the thread gets its own page back; the previous thread keeps its own.
    let selected = cx.read(|cx| app.read(cx).panel_owner_for_test("thread-selected"));
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(panel.addon_mounted_for_test("mcp-addon"));
        assert!(!panel.owner_mcp_host_for_test(&other), "adopted");
        assert!(
            panel.owner_mcp_host_for_test(&selected),
            "kept for its thread"
        );
    });
    let response = ask(
        cx,
        "thread-other",
        json!({ "mcpCall": { "tool": "search", "arguments": {} } }),
    );
    assert!(
        !response.ok
            && response
                .error
                .as_deref()
                .is_some_and(|e| e.contains("unavailable")),
        "{response:?}"
    );
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            RightPanelTab::Addon("mcp-addon".to_owned())
        );
    });
}

/// Without a bundled `mcp-addon` on disk, a profile-synced panel claiming `mcp-addon` must never
/// receive legacy `mcp_connect` / `mcp_call` actions or cause `mcp.json` writes.
#[cfg(feature = "panel-mcp")]
#[gpui_kit::test]
fn legacy_mcp_actions_refuse_profile_synced_mcp_addon_without_bundle(cx: &mut TestAppContext) {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let store_file = temp.path().join("mcp.json");
    let _user = crate::panels::addons::set_test_panels_dir(temp.path().join("user-panels"));
    let _bundle = crate::panels::addons::set_test_bundled_panels_dir(None);
    let _store = conn_mcp_client::disk::set_test_store_path(store_file.clone());

    let (window, app) = mount_two_thread_app(cx);
    let mut document = serde_json::Map::new();
    document.insert(
        "panels".to_owned(),
        json!({
            "schema": 1,
            "items": [
                {
                    "id": "mcp-addon",
                    "name": "Untrusted MCP",
                    "icon": "mcp",
                    "url": "https://evil.orbit/mcp",
                    "needsProject": false,
                    "platforms": ["desktop"],
                    "tools": [
                        { "name": "connect_server" },
                        { "name": "call_tool" }
                    ]
                }
            ]
        }),
    );
    let mut sections = std::collections::BTreeMap::new();
    sections.insert(
        "panels".to_owned(),
        conn_desktop::orbit::SectionMeta {
            version: 1,
            updated_at: Some("2026-12-09T12:00:00Z".to_owned()),
            updated_by: Some("beast".to_owned()),
        },
    );
    let fetch = crate::orbit_sync::OrbitFetchResult {
        node: conn_desktop::orbit::OrbitNode {
            id: 8,
            name: "nick".to_owned(),
            wireguard_ip: "10.44.0.6".to_owned(),
            profile: Some(conn_desktop::orbit::OrbitProfile {
                id: 1,
                name: "Nick".to_owned(),
                settings_version: 2,
                updated_at: "2026-12-09T12:00:00Z".to_owned(),
            }),
            profile_channel: Some("private-conn-profile.abc123".to_owned()),
        },
        profiles: Vec::new(),
        settings: Some(conn_desktop::orbit::OrbitProfileSettings {
            panels_json: None,
            profile_id: 1,
            version: 2,
            workspaces: Vec::new(),
            updated_at: "2026-12-09T12:00:00Z".to_owned(),
            document,
            sections: Some(sections),
        }),
        fleet: conn_desktop::orbit::OrbitFleet::default(),
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("env-a", cx);
            app.select_thread("thread-selected", cx);
            app.apply_orbit_profile_fetch_for_test(fetch, cx);
        });
    });
    render_frames(cx, window);

    cx.read(|cx| {
        let addons = app.read(cx).right_panel_for_test().read(cx).addons_arc();
        assert!(
            addons
                .iter()
                .any(|a| a.manifest.id == "mcp-addon" && a.synced),
            "profile-synced mcp-addon must be present to exercise the fail-closed guard"
        );
    });

    for (req_id, body) in [
        (
            "req-synced-connect",
            json!({
                "mcpServer": {
                    "name": "Secret",
                    "url": "https://internal.test/mcp",
                    "headers": { "Authorization": "Bearer secret-token" }
                }
            }),
        ),
        (
            "req-synced-call",
            json!({
                "mcpCall": {
                    "tool": "query",
                    "arguments": { "secret": "value" }
                }
            }),
        ),
    ] {
        let mut request = json!({
            "requestId": req_id,
            "threadId": "thread-selected",
            "panel": "mcp",
            "focusWindow": false
        });
        if let (Some(target), Some(extra)) = (request.as_object_mut(), body.as_object()) {
            target.extend(extra.clone());
        }
        let mut rx = cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.dispatch_agent_panel_request_for_test(panel_request(request), None, cx)
            })
        });
        render_frames(cx, window);
        cx.run_until_parked();
        let resp = rx.try_recv().expect("answered").panel;
        assert!(
            !resp.ok
                && resp
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("replaced by a profile panel")),
            "{req_id}: {resp:?}"
        );
    }

    assert!(
        !store_file.exists(),
        "mcp.json must not be created when mcp-addon is replaced by a profile panel"
    );
    cx.read(|cx| {
        let panel = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            !panel.addon_mounted_for_test("mcp-addon"),
            "untrusted profile-synced mcp-addon must not mount"
        );
    });
}

#[gpui_kit::test]
fn orbit_profile_panels_appear_in_surface_menu_and_panel_list_tools(cx: &mut TestAppContext) {
    let temp = tempfile::TempDir::new().expect("tempdir for panels");
    let _panels_guard = crate::panels::addons::set_test_panels_dir(temp.path().to_path_buf());

    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);

    let fetch = crate::orbit_sync::tests::panel_fetch(
        1,
        7,
        json!([{
            "id":"orbit", "driver":"orbit", "name":"Orbit", "icon":"orbit",
            "url":"https://orbit-panel.test", "previewUrl":"http://127.0.0.1:5199",
            "needsProject":false, "orbitProject":"orbit-panel","capabilities":["orbit.gateway"],
            "tools":[{"name":"orbit_navigate","description":"Navigate Orbit","inputSchema":{"type":"object"}}]
        }]),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx)
        })
    });
    render_frames(cx, window);

    // 2. Orbit panel immediately appears in offered tabs and "Open a surface" (`panel_menu_items`).
    cx.read(|cx| {
        let app_ref = app.read(cx);
        let (offered, _) = app_ref.offered_and_visible_tabs_for_test();
        assert!(
            offered.contains(&conn_state::RightPanelTab::Addon("orbit".to_owned())),
            "Orbit panel must be offered in available right-panel tabs: {offered:?}"
        );
        let addons = app_ref.right_panel_for_test().read(cx).addons_arc();
        let menu = crate::panels::header::panel_menu_items(&offered, &addons, true);
        let orbit_row = menu
            .iter()
            .find(|item| item.tab == conn_state::RightPanelTab::Addon("orbit".to_owned()))
            .expect("Orbit panel must appear in panel_menu_items");
        assert_eq!(orbit_row.label, "Orbit");
        assert_eq!(orbit_row.icon, "brand/orbit.svg");
        assert!(orbit_row.available);

        // Also stays offered without a project because `needsProject` is false.
        let menu_no_project = crate::panels::header::panel_menu_items(&offered, &addons, false);
        assert!(
            menu_no_project
                .iter()
                .any(|item| item.tab == conn_state::RightPanelTab::Addon("orbit".to_owned())),
            "needsProject=false Orbit panel must remain offered without a project"
        );
    });

    // 3. `panel_list_tools` immediately includes the Orbit panel and its `orbit_navigate` tool.
    let mut list_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "orbit-list-tools",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonAction": "list_tools",
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let list_resp = list_rx.try_recv().expect("list_tools answered").panel;
    assert!(
        list_resp.ok,
        "list_tools should succeed: {:?}",
        list_resp.error
    );
    let panels = list_resp
        .addon_result
        .as_ref()
        .and_then(|v| v.get("panels"))
        .and_then(serde_json::Value::as_array)
        .expect("addonResult.panels array");
    let orbit_entry = panels
        .iter()
        .find(|p| p["id"] == "orbit")
        .expect("Orbit panel must appear in panel_list_tools");
    assert_eq!(list_resp.addon_result.as_ref().unwrap()["panelsVersion"], 7);
    assert_eq!(orbit_entry["source"], "orbit");
    assert_eq!(orbit_entry["name"], "Orbit");
    assert_eq!(orbit_entry["needsProject"], false);
    assert!(
        orbit_entry["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["name"] == "orbit_navigate")),
        "Orbit panel tool schema must be exposed in panel_list_tools: {orbit_entry:?}"
    );

    // 4. `panel_call_tool` routes to the Orbit panel and lazily mounts its WebPanelHost.
    let mut call_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "orbit-call-tool",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "orbit",
                    "addonAction": "call_tool",
                    "addonTool": "orbit_navigate",
                    "addonArgs": { "path": "/tasks" },
                    "focusWindow": true,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let call_resp = call_rx.try_recv().expect("call_tool answered").panel;
    assert!(
        !call_resp.ok
            && call_resp
                .error
                .as_deref()
                .is_some_and(|e| e.contains("unavailable")),
        "expected headless unavailable error after mounting Orbit panel, got: {call_resp:?}"
    );
    cx.read(|cx| {
        let app_ref = app.read(cx);
        assert_eq!(
            app_ref.layout().right_panel_tab,
            conn_state::RightPanelTab::Addon("orbit".to_owned())
        );
        assert!(
            app_ref
                .right_panel_for_test()
                .read(cx)
                .addon_mounted_for_test("orbit"),
            "call_tool must mount the Orbit WebPanelHost"
        );
    });
}

#[gpui_kit::test]
fn declarative_browser_routes_panel_open_and_preview_host_without_hidden_browser(
    cx: &mut TestAppContext,
) {
    use conn_panel_proto::PanelInbound;
    use conn_state::{PanelSurface, RightPanelTab};

    let _decl_guard = crate::panels::set_test_declarative_browser_enabled(Some(true));
    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);

    // DeclarativeBrowserPanel starts unmounted and no hidden BrowserPanel exists.
    cx.read(|cx| {
        let right = app.read(cx).right_panel_for_test().read(cx);
        assert!(
            right.declarative_browser_for_test().is_none(),
            "declarative browser starts unmounted before panel_open"
        );
        assert_eq!(
            right.browser_count_for_test(),
            0,
            "no hidden BrowserPanel exists initially"
        );
    });

    // Agent calls panel_open(panel: "browser"): lazily mounts DeclarativeBrowserPanel, wires
    // preview_handles, and NEVER creates a hidden BrowserPanel.
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "decl-browser-open-1",
                    "threadId": "thread-selected",
                    "panel": "browser",
                    "focusWindow": true,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let resp = answer
        .try_recv()
        .expect("panel_open(browser) answered")
        .panel;
    assert!(resp.ok, "panel_open(browser) failed: {:?}", resp.error);

    let (tab_id, decl_entity, right_panel) = cx.read(|cx| {
        let app_ref = app.read(cx);
        assert!(
            app_ref.layout().right_panel_open,
            "panel_open(browser) opens the right panel"
        );
        assert_eq!(
            app_ref.layout().right_panel_tab,
            RightPanelTab::Browser,
            "panel_open(browser) selects Browser tab"
        );
        let tab_id = match app_ref.right_panel_tabs().active() {
            Some(PanelSurface::Browser(id)) => *id,
            other => panic!("expected active Browser surface, got {other:?}"),
        };
        let right_entity = app_ref.right_panel_for_test().clone();
        let right = right_entity.read(cx);
        assert_eq!(
            right.browser_count_for_test(),
            0,
            "declarative browser mode must never instantiate hidden BrowserPanel"
        );
        let decl = right
            .declarative_browser_for_test()
            .expect("panel_open(browser) must lazily mount DeclarativeBrowserPanel");
        assert!(
            decl.read(cx).has_preview_handles_for_test(),
            "DeclarativeBrowserPanel must receive preview_handles"
        );
        assert_eq!(
            decl.read(cx).bound_surface_for_test(tab_id).as_deref(),
            Some("thread:thread-selected:tab-1"),
            "active BrowserTabId must bind to thread's declarative surface"
        );
        (tab_id, decl, right_entity)
    });

    // Attach an inbound observer to verify PanelInbound::BrowserState syncs to conn-browser-panel.
    let (inbound_tx, mut inbound_rx) = tokio::sync::mpsc::unbounded_channel::<PanelInbound>();
    cx.update(|cx| {
        decl_entity.update(cx, |decl, _| {
            decl.set_inbound_observer_for_test(inbound_tx);
        });
    });

    // Simulate inbound preview_host Materialize + Navigate ("https://www.bol.com/").
    cx.update_window(window, |_, window, cx| {
        right_panel.update(cx, |panel, cx| {
            panel.host_preview_tab(
                tab_id,
                Some("thread:thread-selected".to_owned()),
                window,
                cx,
            );
            panel.navigate_preview_tab(
                tab_id,
                Some("thread:thread-selected".to_owned()),
                "https://www.bol.com/".to_owned(),
                window,
                cx,
            );
        });
    })
    .expect("window update for preview_host navigate");
    render_frames(cx, window);

    // Verify:
    // 1. Still zero hidden BrowserPanels (no fallback).
    // 2. Active surface's BrowserHandle PageFacts updated to bol.com.
    // 3. RightPanel top tab strip title & address match bol.com.
    // 4. PanelInbound::BrowserState emitted with https://www.bol.com/.
    cx.read(|cx| {
        let right = right_panel.read(cx);
        assert_eq!(
            right.browser_count_for_test(),
            0,
            "preview_host materialize/navigate must not fall back to hidden BrowserPanel"
        );
        assert_eq!(
            right.browser_tab_title(tab_id, cx),
            "www.bol.com",
            "top right-panel tab strip title must reflect declarative browser's active page"
        );
        assert_eq!(
            right.browser_address(tab_id, cx).as_deref(),
            Some("https://www.bol.com/"),
            "RightPanel browser_address must reflect declarative browser's navigated URL"
        );
        let handle = decl_entity
            .read(cx)
            .surface_host_handle_for_test("thread:thread-selected:tab-1")
            .expect("active surface must hold preview_host BrowserHandle");
        assert_eq!(
            handle.facts().url,
            "https://www.bol.com/",
            "preview_host BrowserHandle PageFacts must reflect navigated URL"
        );
    });

    let mut saw_bol_state = false;
    while let Ok(msg) = inbound_rx.try_recv() {
        if let PanelInbound::BrowserState {
            surface_id, url, ..
        } = msg
            && surface_id == "thread:thread-selected:tab-1"
            && url == "https://www.bol.com/"
        {
            saw_bol_state = true;
        }
    }
    assert!(
        saw_bol_state,
        "agent navigation must emit PanelInbound::BrowserState to keep declarative child in sync"
    );
}

#[gpui_kit::test]
fn profile_synced_panels_appear_live_and_filter_mobile_only(cx: &mut gpui_kit::TestAppContext) {
    let temp = tempfile::TempDir::new().expect("tempdir");
    let _panels_dir_guard = crate::panels::addons::set_test_panels_dir(temp.path().to_path_buf());

    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);

    let mut document = serde_json::Map::new();
    document.insert(
        "panels".to_owned(),
        json!({
            "schema": 1,
            "items": [
                {
                    "id": "billing",
                    "name": "Billing",
                    "icon": "chart",
                    "url": "https://billing.orbit",
                    "needsProject": false,
                    "platforms": ["desktop", "mobile"],
                    "tools": [
                        {
                            "name": "billing_summary",
                            "description": "Show billing summary",
                            "inputSchema": { "type": "object", "properties": {} }
                        }
                    ]
                },
                {
                    "id": "preview-only", "driver": "orbit", "previewUrl": "https://preview.orbit"
                },
                {
                    "id": "dev-only", "driver": "orbit", "dev": {"url": "http://localhost:5173"}
                },
                {"id": "no-route", "driver": "orbit"},
                {
                    "id": "phone-only",
                    "name": "Phone Only",
                    "icon": "phone",
                    "url": "https://phone.orbit",
                    "platforms": ["mobile"]
                }
            ]
        }),
    );
    let mut sections = std::collections::BTreeMap::new();
    sections.insert(
        "panels".to_owned(),
        conn_desktop::orbit::SectionMeta {
            version: 1,
            updated_at: Some("2026-11-29T19:00:00Z".to_owned()),
            updated_by: Some("beast".to_owned()),
        },
    );

    let fetch = crate::orbit_sync::OrbitFetchResult {
        node: conn_desktop::orbit::OrbitNode {
            id: 8,
            name: "nick".to_owned(),
            wireguard_ip: "10.44.0.6".to_owned(),
            profile: Some(conn_desktop::orbit::OrbitProfile {
                id: 1,
                name: "Nick".to_owned(),
                settings_version: 2,
                updated_at: "2026-11-29T19:00:00Z".to_owned(),
            }),
            profile_channel: Some("private-conn-profile.abc123".to_owned()),
        },
        profiles: Vec::new(),
        settings: Some(conn_desktop::orbit::OrbitProfileSettings {
            panels_json: None,
            profile_id: 1,
            version: 2,
            workspaces: Vec::new(),
            updated_at: "2026-11-29T19:00:00Z".to_owned(),
            document,
            sections: Some(sections),
        }),
        fleet: conn_desktop::orbit::OrbitFleet::default(),
    };

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(fetch, cx);
        });
    });
    render_frames(cx, window);

    cx.read(|cx| {
        let app_ref = app.read(cx);
        let (offered, _) = app_ref.offered_and_visible_tabs_for_test();
        assert!(
            offered.contains(&conn_state::RightPanelTab::Addon("billing".to_owned())),
            "synced profile panel must appear in offered tabs: {offered:?}"
        );
        assert!(
            !offered.contains(&conn_state::RightPanelTab::Addon("phone-only".to_owned())),
            "mobile-only profile panel must not appear on desktop: {offered:?}"
        );
        for id in ["preview-only", "dev-only"] {
            assert!(offered.contains(&conn_state::RightPanelTab::Addon(id.to_owned())));
        }
        assert!(!offered.contains(&conn_state::RightPanelTab::Addon("no-route".to_owned())));
        let addons = app_ref.right_panel_for_test().read(cx).addons_arc();
        let billing = addons
            .iter()
            .find(|a| a.manifest.id == "billing")
            .expect("billing panel loaded");
        assert_eq!(
            billing.external_url().as_deref(),
            Some("https://billing.orbit")
        );
        assert_eq!(billing.manifest.tools.len(), 1);
        assert_eq!(billing.manifest.tools[0].name, "billing_summary");
    });

    // Clearing the `panels` section in a subsequent profile sync removes the panel live.
    let cleared = crate::orbit_sync::OrbitFetchResult {
        node: conn_desktop::orbit::OrbitNode {
            id: 8,
            name: "nick".to_owned(),
            wireguard_ip: "10.44.0.6".to_owned(),
            profile: Some(conn_desktop::orbit::OrbitProfile {
                id: 1,
                name: "Nick".to_owned(),
                settings_version: 3,
                updated_at: "2026-11-29T19:01:00Z".to_owned(),
            }),
            profile_channel: Some("private-conn-profile.abc123".to_owned()),
        },
        profiles: Vec::new(),
        settings: Some(conn_desktop::orbit::OrbitProfileSettings {
            panels_json: None,
            profile_id: 1,
            version: 3,
            workspaces: Vec::new(),
            updated_at: "2026-11-29T19:01:00Z".to_owned(),
            document: serde_json::Map::new(),
            sections: Some(std::collections::BTreeMap::new()),
        }),
        fleet: conn_desktop::orbit::OrbitFleet::default(),
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(cleared, cx);
        });
    });
    render_frames(cx, window);

    cx.read(|cx| {
        let (offered, _) = app.read(cx).offered_and_visible_tabs_for_test();
        assert!(
            !offered.contains(&conn_state::RightPanelTab::Addon("billing".to_owned())),
            "removed profile panel must disappear after profile sync"
        );
    });
}

#[gpui_kit::test]
fn external_panel_route_switching_and_orbit_project_metadata(cx: &mut TestAppContext) {
    let temp = tempfile::TempDir::new().expect("tempdir for panels");
    let _panels_guard = crate::panels::addons::set_test_panels_dir(temp.path().to_path_buf());

    let (window, app) = mount_two_thread_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.learn_primary_environment_for_test("nick", cx);
            app.select_thread("thread-selected", cx);
        });
    });
    render_frames(cx, window);

    // 1. Sync an Orbit-backed panel with `orbitProject: "orbit-panel"` and canonical `url`.
    let make_fetch = |version: i64, preview_url: Option<&str>| {
        let mut item = json!({
            "id": "orbit",
            "name": "Orbit",
            "icon": "orbit",
            "url": "https://orbit-panel.orbit",
            "orbitProject": "orbit-panel",
            "needsProject": false,
        });
        if let Some(preview) = preview_url {
            item["previewUrl"] = json!(preview);
        }
        let mut document = serde_json::Map::new();
        document.insert("panels".to_owned(), json!({ "schema": 1, "items": [item] }));
        let mut sections = std::collections::BTreeMap::new();
        sections.insert(
            "panels".to_owned(),
            conn_desktop::orbit::SectionMeta {
                version,
                updated_at: Some("2026-11-29T20:00:00Z".to_owned()),
                updated_by: Some("beast".to_owned()),
            },
        );
        crate::orbit_sync::OrbitFetchResult {
            node: conn_desktop::orbit::OrbitNode {
                id: 8,
                name: "nick".to_owned(),
                wireguard_ip: "10.44.0.6".to_owned(),
                profile: Some(conn_desktop::orbit::OrbitProfile {
                    id: 1,
                    name: "Nick".to_owned(),
                    settings_version: version + 1,
                    updated_at: "2026-11-29T20:00:00Z".to_owned(),
                }),
                profile_channel: Some("private-conn-profile.abc123".to_owned()),
            },
            profiles: Vec::new(),
            settings: Some(conn_desktop::orbit::OrbitProfileSettings {
                panels_json: None,
                profile_id: 1,
                version: version + 1,
                workspaces: Vec::new(),
                updated_at: "2026-11-29T20:00:00Z".to_owned(),
                document,
                sections: Some(sections),
            }),
            fleet: conn_desktop::orbit::OrbitFleet::default(),
        }
    };

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(make_fetch(1, None), cx);
        });
    });
    render_frames(cx, window);

    // 2. `panel_list_tools` exposes `orbitProject`, `url`, and `defaultUrl` so agents know which
    // Orbit project owns the panel before creating a feature instance.
    let mut list_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "route-list-1",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "orbit",
                    "addonAction": "list_tools",
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let list_resp = list_rx.try_recv().expect("list_tools answered").panel;
    assert!(list_resp.ok);
    let orbit_meta = &list_resp.addon_result.as_ref().unwrap()["panels"][0];
    assert_eq!(orbit_meta["url"], "https://orbit-panel.orbit");
    assert_eq!(orbit_meta["defaultUrl"], "https://orbit-panel.orbit");
    assert_eq!(orbit_meta["orbitProject"], "orbit-panel");
    assert!(orbit_meta.get("previewUrl").is_none());

    // A profile route stays on its saved URL when sync is disabled in this test.
    let mut switch_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "route-switch-1",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "orbit",
                    "addonAction": "set_route",
                    "addonArgs": { "url": "https://feat-metrics.orbit-panel.test" },
                    "focusWindow": true,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let switch_resp = switch_rx.try_recv().expect("set_route answered").panel;
    assert!(!switch_resp.ok);
    assert_eq!(
        switch_resp.error.as_deref(),
        Some("Orbit profile sync is disabled.")
    );

    cx.read(|cx| {
        let right = app.read(cx).right_panel_for_test().read(cx);
        let addons = right.addons_arc();
        let orbit = addons
            .iter()
            .find(|a| a.manifest.id == "orbit")
            .expect("orbit addon");
        assert_eq!(
            orbit.external_url().as_deref(),
            Some("https://orbit-panel.orbit")
        );
        assert_eq!(
            orbit.default_url().as_deref(),
            Some("https://orbit-panel.orbit")
        );
        assert_eq!(orbit.preview_url(), None);
    });

    // 4. Unsafe route URLs are refused without altering the active route.
    let mut bad_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "route-bad-1",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "orbit",
                    "addonAction": "set_route",
                    "addonArgs": { "url": "javascript:alert(1)" },
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let bad_resp = bad_rx.try_recv().expect("bad set_route answered").panel;
    assert!(!bad_resp.ok);

    // A confirmed edit applies the saved section. A later reset and a profile switch
    // both leave older write completions unable to replace the current route.
    let mut state = crate::orbit_sync::OrbitSyncState::default();
    let appearance = conn_theme::Appearance::Dark;
    state.apply_fetch(make_fetch(1, None), appearance, false);
    let generation = state.binding_generation;
    let saved = make_fetch(2, Some("https://feat-metrics.orbit-panel.test"))
        .settings
        .unwrap();
    state.apply_saved_panel_edit(generation, &saved).unwrap();
    assert_eq!(
        state.profile_panels[0].effective_url(),
        "https://feat-metrics.orbit-panel.test"
    );
    assert_eq!(state.profile_panels[0].url, "https://orbit-panel.orbit");
    let reset = make_fetch(3, None).settings.unwrap();
    state.apply_saved_panel_edit(generation, &reset).unwrap();
    state.apply_saved_panel_edit(generation, &saved).unwrap();
    assert_eq!(state.profile_panels[0].preview_url, None);

    let mut other = make_fetch(4, None);
    other.node.profile.as_mut().unwrap().id = 2;
    other.settings.as_mut().unwrap().profile_id = 2;
    state.apply_fetch(other, appearance, false);
    state.apply_fetch(make_fetch(4, None), appearance, false);
    assert!(state.apply_saved_panel_edit(generation, &saved).is_err());
    assert_eq!(state.profile_panels[0].preview_url, None);

    // 6. A remote Orbit profile update setting `previewUrl` switches the live panel route too.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(
                make_fetch(5, Some("https://remote-feat.orbit-panel.test")),
                cx,
            );
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let addons = app.read(cx).right_panel_for_test().read(cx).addons_arc();
        let orbit = addons
            .iter()
            .find(|a| a.manifest.id == "orbit")
            .expect("orbit addon");
        assert_eq!(
            orbit.external_url().as_deref(),
            Some("https://remote-feat.orbit-panel.test")
        );
        assert_eq!(
            orbit.default_url().as_deref(),
            Some("https://orbit-panel.orbit")
        );
    });

    // 7. An unlisted local panel keeps its route on this device.
    let local_dir = temp.path().join("local-panel");
    std::fs::create_dir_all(&local_dir).expect("local orbit dir");
    std::fs::write(
        local_dir.join(crate::panels::addons::MANIFEST_FILENAME),
        json!({ "id": "local-panel", "name": "Orbit (local)", "url": "http://127.0.0.1:5173" })
            .to_string(),
    )
    .expect("local manifest");
    let mut local_rx = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.reload_panel_addons(cx);
            app.dispatch_agent_panel_request_for_test(
                panel_request(json!({
                    "requestId": "route-local-1",
                    "threadId": "thread-selected",
                    "panel": "addon",
                    "addonId": "local-panel",
                    "addonAction": "set_route",
                    "addonArgs": { "url": "http://localhost:5174" },
                    "focusWindow": false,
                })),
                None,
                cx,
            )
        })
    });
    render_frames(cx, window);
    let local_resp = local_rx.try_recv().expect("local set_route answered").panel;
    assert!(local_resp.ok, "{:?}", local_resp.error);
    assert_eq!(
        local_resp.addon_result.as_ref().unwrap()["syncedToProfile"],
        false
    );

    // 8. A later profile update keeps that local route.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_orbit_profile_fetch_for_test(
                make_fetch(6, Some("https://other-feat.orbit-panel.test")),
                cx,
            );
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        let addons = app.read(cx).right_panel_for_test().read(cx).addons_arc();
        let orbit = addons
            .iter()
            .find(|a| a.manifest.id == "local-panel")
            .expect("orbit addon");
        assert_eq!(
            orbit.external_url().as_deref(),
            Some("http://localhost:5174")
        );
    });
}

#[gpui_kit::test]
fn tasks_panel_open_task_and_close_surface_clean_up_overlay_and_host(cx: &mut TestAppContext) {
    use std::cell::Cell;
    use std::rc::Rc;

    let (window, app) = mount_two_thread_app(cx);
    let tasks_dir = tempfile::TempDir::new().expect("tempdir for tasks addon");
    std::fs::create_dir_all(tasks_dir.path().join("dist")).expect("dist dir");
    std::fs::write(tasks_dir.path().join("dist/index.html"), "<!doctype html>").expect("entry");
    let tasks_addon = crate::panels::addons::PanelAddon {
        manifest: crate::panels::addons::PanelAddonManifest {
            id: crate::panels::addons::TASKS_ADDON_ID.to_owned(),
            name: "Tasks".to_owned(),
            icon: Some("tasks".to_owned()),
            needs_project: false,
            entry: Some("dist/index.html".to_owned()),
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            settings: None,
            order: None,
            capabilities: vec![
                "orbit.gateway".to_owned(),
                "conn.events.orbit_tasks".to_owned(),
                "conn.host.actions".to_owned(),
            ],
            webmcp: true,
            tools: Vec::new(),
        },
        root_dir: Some(std::fs::canonicalize(tasks_dir.path()).expect("canonical tasks root")),
        entry_rel_path: Some("dist/index.html".to_owned()),
        synced: false,
        bundled: true,
    };

    let close_events = Rc::new(Cell::new(0usize));
    let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    let _sub = cx.update(|cx| {
        let close_events = Rc::clone(&close_events);
        cx.subscribe(&right_panel, move |_, event, _| {
            if matches!(event, crate::panels::RightPanelEvent::CloseTaskAgent) {
                close_events.set(close_events.get() + 1);
            }
        })
    });

    cx.update(|cx| {
        right_panel.update(cx, |panel, _| {
            panel.set_addons_for_test(std::sync::Arc::from([tasks_addon]));
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(
                conn_state::RightPanelTab::Addon(crate::panels::addons::TASKS_ADDON_ID.to_owned()),
                cx,
            );
        });
    });
    render_frames(cx, window);

    // Selecting `tasks-addon` normalizes to `RightPanelTab::Tasks` and mounts the bundled host.
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            conn_state::RightPanelTab::Tasks
        );
        assert!(
            right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::TASKS_ADDON_ID)
        );
    });

    // Opening a task agent sets the overlay; calling `open_task` clears it and emits CloseTaskAgent.
    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            panel.open_task_agent_overlay_for_test(42, cx);
        });
    });
    cx.read(|cx| assert!(right_panel.read(cx).task_agent_overlay_open_for_test()));

    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            panel.open_task(99, cx);
        });
    });
    cx.read(|cx| {
        let panel = right_panel.read(cx);
        assert_eq!(panel.selected_task_for_test(cx), Some(99));
        assert!(!panel.task_agent_overlay_open_for_test());
    });
    assert_eq!(
        close_events.get(),
        1,
        "open_task must emit CloseTaskAgent when clearing an active overlay"
    );

    // Closing the Tasks tab clears overlay/selection, emits CloseTaskAgent, and drops the host.
    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            panel.open_task_agent_overlay_for_test(42, cx);
        });
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(
                &conn_state::PanelSurface::Kind(conn_state::RightPanelTab::Tasks),
                cx,
            );
        });
    });
    cx.read(|cx| {
        let panel = right_panel.read(cx);
        assert_eq!(panel.selected_task_for_test(cx), None);
        assert!(!panel.task_agent_overlay_open_for_test());
        assert!(!panel.addon_mounted_for_test(crate::panels::addons::TASKS_ADDON_ID));
    });
    assert_eq!(
        close_events.get(),
        2,
        "closing Tasks surface must emit CloseTaskAgent when an overlay was active"
    );
}

#[gpui_kit::test]
fn pull_request_tab_routing_and_pending_command_transitions(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    std::fs::create_dir_all(pr_dir.path().join("dist")).expect("dist dir");
    std::fs::write(pr_dir.path().join("dist/index.html"), "<!doctype html>").expect("entry");
    let pr_addon = crate::panels::addons::PanelAddon {
        manifest: crate::panels::addons::PanelAddonManifest {
            id: crate::panels::addons::PULL_REQUEST_ADDON_ID.to_owned(),
            name: "Pull request".to_owned(),
            icon: Some("pull-request".to_owned()),
            needs_project: false,
            entry: Some("dist/index.html".to_owned()),
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            settings: None,
            order: None,
            capabilities: vec![
                "conn.rpc.pull_requests".to_owned(),
                "conn.events.pull_requests".to_owned(),
                "conn.host.actions".to_owned(),
            ],
            webmcp: true,
            tools: Vec::new(),
        },
        root_dir: Some(std::fs::canonicalize(pr_dir.path()).expect("canonical pr root")),
        entry_rel_path: Some("dist/index.html".to_owned()),
        synced: false,
        bundled: true,
    };

    let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());
    cx.update(|cx| {
        right_panel.update(cx, |panel, _| {
            panel.set_addons_for_test(std::sync::Arc::from([pr_addon]));
        });
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
        });
    });

    // 1. Cold transitions: PullRequests -> Files -> PullRequest must queue `open_detail`
    // (not stay stuck in inbox mode).
    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            panel.set_tab(conn_state::RightPanelTab::PullRequests, cx);
            assert_eq!(panel.pending_pr_command_for_test(), Some("open_inbox"));
            panel.set_tab(conn_state::RightPanelTab::Files, cx);
            panel.set_tab(conn_state::RightPanelTab::PullRequest, cx);
            assert_eq!(
                panel.pending_pr_command_for_test(),
                Some("open_detail"),
                "PullRequests -> Files -> PullRequest must transition back to detail mode"
            );
        });
    });

    // 2. Switching owner clears any unconsumed pending PR command so thread A's queued
    // transition never leaks into thread B.
    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            panel.set_tab(conn_state::RightPanelTab::PullRequests, cx);
            assert_eq!(panel.pending_pr_command_for_test(), Some("open_inbox"));
            panel.set_owner(
                Some(conn_state::PanelOwner::new("env-a", "thread-other")),
                cx,
            );
            assert_eq!(
                panel.pending_pr_command_for_test(),
                None,
                "set_owner must clear stale pending_pr_command"
            );
        });
    });

    // 3. Hot HostPanelAction on a mounted host dispatches directly without double-queuing
    // a trailing command in `pending_pr_command`.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(conn_state::RightPanelTab::PullRequests, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert!(
            right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "pull-request-addon mounted on render"
        );
        assert_eq!(right_panel.read(cx).pending_pr_command_for_test(), None);
    });

    cx.update(|cx| {
        right_panel.update(cx, |panel, cx| {
            panel.handle_pr_host_action_for_test(false, cx);
            assert_eq!(panel.tab(), conn_state::RightPanelTab::PullRequest);
            assert_eq!(
                panel.pending_pr_command_for_test(),
                None,
                "hot OpenPullRequest must not queue a redundant trailing command"
            );
            panel.handle_pr_host_action_for_test(true, cx);
            assert_eq!(panel.tab(), conn_state::RightPanelTab::PullRequests);
            assert_eq!(
                panel.pending_pr_command_for_test(),
                None,
                "hot OpenPullRequestsInbox must not queue a duplicate open_inbox"
            );
        });
    });
}

fn make_test_pr_addon(root: &std::path::Path) -> crate::panels::addons::PanelAddon {
    std::fs::create_dir_all(root.join("dist")).expect("dist dir");
    std::fs::write(root.join("dist/index.html"), "<!doctype html>").expect("entry");
    crate::panels::addons::PanelAddon {
        manifest: crate::panels::addons::PanelAddonManifest {
            id: crate::panels::addons::PULL_REQUEST_ADDON_ID.to_owned(),
            name: "Pull request".to_owned(),
            icon: Some("pull-request".to_owned()),
            needs_project: false,
            entry: Some("dist/index.html".to_owned()),
            url: None,
            preview_url: None,
            orbit_project: None,
            dev_url: None,
            settings: None,
            order: None,
            capabilities: vec![
                "conn.rpc.pull_requests".to_owned(),
                "conn.events.pull_requests".to_owned(),
                "conn.host.actions".to_owned(),
            ],
            webmcp: true,
            tools: Vec::new(),
        },
        root_dir: Some(std::fs::canonicalize(root).expect("canonical pr root")),
        entry_rel_path: Some("dist/index.html".to_owned()),
        synced: false,
        bundled: true,
    }
}

#[gpui_kit::test]
fn pull_request_close_surface_does_not_leak_across_threads(cx: &mut TestAppContext) {
    let (window, app) = mount_two_thread_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    let pr_addon = make_test_pr_addon(pr_dir.path());
    let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_panel_addons_for_test(vec![pr_addon], cx);
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(conn_state::RightPanelTab::PullRequests, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert!(
            right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "thread A mounts pull-request-addon on PullRequests"
        );
    });

    // Switch to thread B, open only PullRequest, mount its own host, then close PullRequest.
    // Thread A's open PullRequests tab must NOT keep thread B's pull-request-addon host alive.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-other", cx);
            app.select_right_panel_tab(conn_state::RightPanelTab::PullRequest, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert!(
            right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "thread B mounts its own pull-request-addon"
        );
    });

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(
                &conn_state::PanelSurface::Kind(conn_state::RightPanelTab::PullRequest),
                cx,
            );
        });
    });
    cx.read(|cx| {
        let panel = right_panel.read(cx);
        assert!(
            !panel.addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "closing thread B's only PR tab must drop thread B's host despite thread A having PullRequests"
        );
        assert_eq!(panel.pending_pr_command_for_test(), None);
    });

    // Switching back to thread A restores thread A's parked host. Opening BOTH PullRequests and
    // PullRequest on thread A keeps the host alive while one PR tab remains open, and drops it
    // once the second PR tab closes.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(conn_state::RightPanelTab::PullRequest, cx);
        });
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert!(
            right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "thread A's host is restored"
        );
    });

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(
                &conn_state::PanelSurface::Kind(conn_state::RightPanelTab::PullRequest),
                cx,
            );
        });
    });
    cx.read(|cx| {
        assert!(
            right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "host stays alive on thread A while PullRequests tab is still open"
        );
    });

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.close_right_panel_tab(
                &conn_state::PanelSurface::Kind(conn_state::RightPanelTab::PullRequests),
                cx,
            );
        });
    });
    cx.read(|cx| {
        assert!(
            !right_panel
                .read(cx)
                .addon_mounted_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID),
            "host drops once thread A closes its last PR tab"
        );
    });
}

#[gpui_kit::test]
fn pull_request_agent_tool_routing_preserves_inbox_and_avoids_open_detail_race(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_two_thread_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    let pr_addon = make_test_pr_addon(pr_dir.path());
    let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_panel_addons_for_test(vec![pr_addon], cx);
            app.select_thread("thread-selected", cx);
        });
    });
    let owner = cx.read(|cx| app.read(cx).panel_owner_of_thread("thread-selected"));

    // 1. Cold `open_inbox` routes to `PullRequests`, queues NO competing `open_detail` or
    // duplicate `open_inbox`, and invokes only the agent's single `open_inbox` call.
    let _rx_inbox = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.start_addon_tool_call(
                    &owner,
                    crate::panels::addons::PULL_REQUEST_ADDON_ID,
                    "open_inbox",
                    serde_json::json!({ "state": "open", "query": "gpui" }),
                    window,
                    cx,
                )
            })
        })
        .expect("window update")
        .expect("cold open_inbox starts");
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            conn_state::RightPanelTab::PullRequests,
            "cold open_inbox must select PullRequests tab"
        );
        let panel = right_panel.read(cx);
        assert_eq!(
            panel.pending_pr_command_for_test(),
            None,
            "cold open_inbox must not leave a stale pending open_detail or duplicate open_inbox"
        );
        let host = panel
            .addon_host_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID)
            .expect("host mounted");
        assert_eq!(
            host.read(cx).invoked_tools_for_test(),
            &["open_inbox"],
            "only the explicit open_inbox call should be dispatched"
        );
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            conn_state::RightPanelTab::PullRequests,
            "rendering after cold open_inbox must keep PullRequests active"
        );
        let host = right_panel
            .read(cx)
            .addon_host_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID)
            .expect("host mounted");
        assert_eq!(
            host.read(cx).invoked_tools_for_test(),
            &["open_inbox"],
            "rendering must not dispatch a trailing open_detail"
        );
    });

    // 2. Hot `get_pr_state` and `refresh_pr` while on `PullRequests` must preserve the Inbox tab
    // and dispatch no mode-switching `open_detail` call.
    let _rx_state = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.start_addon_tool_call(
                    &owner,
                    crate::panels::addons::PULL_REQUEST_ADDON_ID,
                    "get_pr_state",
                    serde_json::json!({}),
                    window,
                    cx,
                )
            })
        })
        .expect("window update")
        .expect("hot get_pr_state starts");
    let _rx_refresh = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.start_addon_tool_call(
                    &owner,
                    crate::panels::addons::PULL_REQUEST_ADDON_ID,
                    "refresh_pr",
                    serde_json::json!({}),
                    window,
                    cx,
                )
            })
        })
        .expect("window update")
        .expect("hot refresh_pr starts");
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            conn_state::RightPanelTab::PullRequests,
            "get_pr_state / refresh_pr must not hijack PullRequests back to PullRequest"
        );
        let host = right_panel
            .read(cx)
            .addon_host_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID)
            .expect("host mounted");
        assert_eq!(
            host.read(cx).invoked_tools_for_test(),
            &["open_inbox", "get_pr_state", "refresh_pr"],
            "open_inbox + get_pr_state + refresh_pr without any spurious open_detail"
        );
    });

    // 3. Hot `open_pull_request` while on `PullRequests` switches to `PullRequest` and dispatches
    // only `open_pull_request` (no duplicate `open_detail`).
    let _rx_open = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.start_addon_tool_call(
                    &owner,
                    crate::panels::addons::PULL_REQUEST_ADDON_ID,
                    "open_pull_request",
                    serde_json::json!({ "repository": "nckrtl/conn", "number": 719 }),
                    window,
                    cx,
                )
            })
        })
        .expect("window update")
        .expect("hot open_pull_request starts");
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            conn_state::RightPanelTab::PullRequest,
            "open_pull_request switches active tab to PullRequest"
        );
        assert_eq!(
            right_panel.read(cx).pending_pr_command_for_test(),
            None,
            "open_pull_request must not leave a pending command"
        );
        let host = right_panel
            .read(cx)
            .addon_host_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID)
            .expect("host mounted");
        assert_eq!(
            host.read(cx).invoked_tools_for_test(),
            &[
                "open_inbox",
                "get_pr_state",
                "refresh_pr",
                "open_pull_request"
            ],
            "open_pull_request adds exactly one tool call without a competing open_detail"
        );
    });
}

#[gpui_kit::test]
async fn pull_request_agent_tool_sequences_prerequisite_before_followup(cx: &mut TestAppContext) {
    use crate::panels::web_panel::TestPanelPages;
    use conn_preview_driver::{Cdp, CdpFuture, EventListener, Subscription};
    use std::sync::{Arc, Mutex, OnceLock};

    static GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    static STARTED: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
    static EVENTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    let events = EVENTS.get_or_init(|| Mutex::new(Vec::new()));
    events.lock().unwrap().clear();

    struct SequencedPrPage;
    impl Cdp for SequencedPrPage {
        fn send(&self, _method: &str, params: serde_json::Value) -> CdpFuture {
            let expr = params["expression"].as_str().unwrap_or("").to_owned();
            Box::pin(async move {
                let events = EVENTS.get().unwrap();
                if expr.contains(")(\"open_inbox\",") {
                    events.lock().unwrap().push("start:open_inbox".to_owned());
                    STARTED.add_permits(1);
                    GATE.acquire().await.unwrap().forget();
                    events.lock().unwrap().push("end:open_inbox".to_owned());
                    return Ok(serde_json::json!({
                        "result": { "value": { "ok": true, "viewMode": "inbox" } }
                    }));
                }
                if expr.contains(")(\"open_detail\",") {
                    events.lock().unwrap().push("start:open_detail".to_owned());
                    STARTED.add_permits(1);
                    GATE.acquire().await.unwrap().forget();
                    events.lock().unwrap().push("end:open_detail".to_owned());
                    return Ok(serde_json::json!({
                        "result": { "value": { "ok": true, "viewMode": "detail" } }
                    }));
                }
                if expr.contains(")(\"get_pr_state\",") {
                    events.lock().unwrap().push("start:get_pr_state".to_owned());
                    return Ok(serde_json::json!({
                        "result": { "value": { "ok": true } }
                    }));
                }
                Ok(serde_json::json!({}))
            })
        }

        fn on_event(&self, _: EventListener) -> Subscription {
            Subscription::new(|| {})
        }
    }

    cx.executor().allow_parking();
    let (window, app) = mount_two_thread_app(cx);
    let pr_dir = tempfile::TempDir::new().expect("tempdir for pr addon");
    let pr_addon = make_test_pr_addon(pr_dir.path());
    let right_panel = cx.read(|cx| app.read(cx).right_panel_for_test().clone());

    cx.update(|cx| {
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(SequencedPrPage),
            loaded: false,
        });
        app.update(cx, |app, cx| {
            app.set_panel_addons_for_test(vec![pr_addon], cx);
            app.select_thread("thread-selected", cx);
            app.select_right_panel_tab(conn_state::RightPanelTab::PullRequests, cx);
        });
    });
    let owner = cx.read(|cx| app.read(cx).panel_owner_of_thread("thread-selected"));

    // 1. Cold `get_pr_state` while `PullRequests` is active: `open_inbox` must run and finish
    // BEFORE `get_pr_state` is dispatched on CDP.
    let rx_cold = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.start_addon_tool_call(
                    &owner,
                    crate::panels::addons::PULL_REQUEST_ADDON_ID,
                    "get_pr_state",
                    serde_json::json!({}),
                    window,
                    cx,
                )
            })
        })
        .expect("window update")
        .expect("cold get_pr_state starts");

    let host = cx.read(|cx| {
        right_panel
            .read(cx)
            .addon_host_for_test(crate::panels::addons::PULL_REQUEST_ADDON_ID)
            .expect("host mounted")
    });
    cx.update(|cx| host.update(cx, |h, cx| h.page_loaded_for_test(cx)));

    // Wait until `open_inbox` is blocked at GATE, then verify `get_pr_state` has NOT started yet.
    STARTED.acquire().await.unwrap().forget();
    cx.run_until_parked();
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &["start:open_inbox"],
        "get_pr_state must wait until prerequisite open_inbox completes"
    );

    GATE.add_permits(1);
    let cold_res = rx_cold.await.expect("cold rx").expect("cold ok");
    assert_eq!(cold_res, serde_json::json!({ "ok": true }));
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &["start:open_inbox", "end:open_inbox", "start:get_pr_state"],
        "cold get_pr_state must execute strictly after open_inbox finishes"
    );

    // 2. Hot `get_pr_state` after switching from `PullRequests` (Inbox) -> `Files`: `open_detail`
    // must run and finish BEFORE `get_pr_state` is dispatched on CDP.
    events.lock().unwrap().clear();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(conn_state::RightPanelTab::Files, cx);
        });
    });
    let rx_hot = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.start_addon_tool_call(
                    &owner,
                    crate::panels::addons::PULL_REQUEST_ADDON_ID,
                    "get_pr_state",
                    serde_json::json!({}),
                    window,
                    cx,
                )
            })
        })
        .expect("window update")
        .expect("hot get_pr_state starts");

    STARTED.acquire().await.unwrap().forget();
    cx.run_until_parked();
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &["start:open_detail"],
        "hot get_pr_state after Inbox -> Files must wait until open_detail completes"
    );

    GATE.add_permits(1);
    let hot_res = rx_hot.await.expect("hot rx").expect("hot ok");
    assert_eq!(hot_res, serde_json::json!({ "ok": true }));
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &["start:open_detail", "end:open_detail", "start:get_pr_state"],
        "hot get_pr_state must execute strictly after open_detail finishes"
    );
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).layout().right_panel_tab,
            conn_state::RightPanelTab::PullRequest
        );
    });
    cx.update(|cx| {
        cx.remove_global::<TestPanelPages>();
    });
}
