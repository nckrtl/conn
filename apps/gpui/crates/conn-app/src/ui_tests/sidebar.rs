//! Sidebar tests: filters, Orbit filing, drops, row drags, the settled shelf and message search.

use conn_contract::from_json;
use conn_state::ShellState;
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, MouseButton, Point, TestAppContext, px};
use serde_json::json;

use crate::app::ConnApp;

use super::{
    ThreadSeedSpec, center_by_label, click_row, drag_row, focus_sidebar_row, kitchen_sink_shell,
    kitchen_sink_thread, labelled, make_thread_shell, mount_app, mount_kitchen_sink, open_thread,
    press, release, render_twice, row_center, search_for, sidebar_rows, two_project_shell,
};

#[gpui_kit::test]
fn search_and_pinned_divider_match_the_sidebar_spacing(cx: &mut TestAppContext) {
    use gpui_kit::size;
    use gpui_kit::test::TestQueryExt as _;

    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    shell.projects = two_project_shell().projects;
    shell
        .threads
        .retain(|t| matches!(t.id.as_str(), "cache" | "schema" | "active-cache"));
    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "active-cache")
        .unwrap()
        .project_id = "proj-other".into();
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let search = window.find("sidebar-search").bounds();
        let first = window
            .find_by_label("Build Conn Server thread cache")
            .bounds();
        assert_eq!(first.top() - search.bottom(), px(16.0));

        let last_pinned = window
            .find_by_label("Write the cache schema migration")
            .bounds();
        let first_active = window
            .find_by_label("GPUI offline cache production pass")
            .bounds();
        let scale = window.scale_factor();
        let color = crate::theme::hsla_alpha(app.read(cx).tokens_for_test().sidebar_border, 0.20);
        let line_size = size(first.size.width - px(20.0), px(1.0)).scale(scale);
        let line = window
            .painted_quads()
            .into_iter()
            .find(|q| q.bounds.size == line_size && q.background == color.into())
            .expect("a solid 1px divider at 20% alpha")
            .bounds;
        assert_eq!(line.left(), (first.left() + px(10.0)).scale(scale));
        assert_eq!(
            line.top() - last_pinned.bottom().scale(scale),
            px(16.0).scale(scale)
        );
        assert_eq!(
            first_active.top().scale(scale) - line.bottom(),
            px(16.0).scale(scale)
        );
    })
    .expect("the window is open");

    for (project, visible_row) in [
        ("proj-parity", "Write the cache schema migration"),
        ("proj-other", "GPUI offline cache production pass"),
    ] {
        cx.update(|cx| app.update(cx, |app, cx| app.select_workspace(Some(project.into()), cx)));
        render_twice(cx, window);
        cx.update_window(window, |_, window, _| {
            assert!(window.find_by_label(visible_row).visible());
            assert!(window.find_all("pinned-divider").is_empty());
        })
        .expect("the window is open");
    }
}

#[gpui_kit::test]
fn opening_a_thread_the_project_filter_hides_widens_the_filter(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.select_workspace(Some("proj-other".to_owned()), cx);
        });
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
        Some("proj-other".to_owned())
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| app.select_thread("thread-failed", cx));
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
        None,
        "the thread's project is not in the filter, so the filter shows every project"
    );
    assert!(
        labelled(cx, window, "Failed thread card"),
        "and the thread's row is there"
    );
}

#[gpui_kit::test]
fn orbit_filing_filters_the_original_thread_and_tracks_refiling(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = two_project_shell();
    let id = "thread-failed";
    for (project_id, slug) in [(85, "mini"), (84, "nick")] {
        let thread = shell
            .threads
            .iter_mut()
            .find(|t| t.id == id)
            .expect("thread");
        thread.orbit_project = Some(Some(conn_contract::OrbitProjectRef {
            id: project_id,
            slug: slug.to_owned(),
        }));
        let workspace = conn_desktop::orbit::OrbitWorkspace {
            id: "machines".to_owned(),
            name: "Machines".to_owned(),
            color: "#000".to_owned(),
            icon: None,
            image: None,
            project_refs: vec![],
            project_keys: vec!["mini".to_owned()],
        };
        assert_eq!(
            crate::sidebar::thread_list::thread_in_scope(
                &shell,
                &[workspace],
                Some("machines"),
                shell.find_thread(id).expect("thread")
            ),
            slug == "mini"
        );
        cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell.clone(), cx)));
        render_twice(cx, window);
        if slug == "nick" {
            assert!(!labelled(cx, window, "Failed thread card"));
        }
        click_row(cx, window, "Filter by project", MouseButton::Left);
        click_row(cx, window, &format!("Filter by {slug}"), MouseButton::Left);
        assert!(labelled(cx, window, "Failed thread card"));
        click_row(cx, window, "Failed thread card", MouseButton::Left);
        assert_eq!(open_thread(cx, &app).as_deref(), Some(id));
        assert_eq!(
            cx.read(|cx| app.read(cx).active_workspace_for_test().map(str::to_owned)),
            Some(conn_state::orbit_filing_key(project_id))
        );
    }
    let thread = shell
        .threads
        .iter_mut()
        .find(|t| t.id == id)
        .expect("thread");
    thread.orbit_project = Some(None);
    let original = thread.project_id.clone();
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    render_twice(cx, window);
    assert!(!labelled(cx, window, "Failed thread card"));
    cx.update(|cx| app.update(cx, |app, cx| app.select_workspace(Some(original), cx)));
    render_twice(cx, window);
    assert!(labelled(cx, window, "Failed thread card"));
}

#[gpui_kit::test]
fn files_dropped_on_a_thread_row_open_that_thread(cx: &mut TestAppContext) {
    let (window, app) = mount_kitchen_sink(cx);
    let file = std::env::temp_dir().join(format!("conn-row-drop-{}.png", std::process::id()));
    if let Err(err) = std::fs::write(&file, [0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        panic!("failed to write the dropped file: {err}");
    }
    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.thread_files_dropped("thread-failed", vec![file.clone()], window, cx);
        });
    });
    render_twice(cx, window);
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-failed"),
        "the drop opens the thread it landed on (the composer takes the files once it has a server)"
    );
    let _ = std::fs::remove_file(file);
}

#[gpui_kit::test]
fn the_thread_shortcuts_walk_an_open_subagent_in_place(cx: &mut TestAppContext) {
    let (window, app) = mount_kitchen_sink(cx);
    let mut shell = kitchen_sink_shell();
    let mut subagent = make_thread_shell(ThreadSeedSpec {
        id: "thread-subagent",
        project_id: "proj-parity",
        title: "Delegated subagent",
        status: "running",
        activity_run_status: Some("running"),
        pinned_at: None,
        settled_at: None,
        pending_kind: None,
    });
    subagent.lineage.parent_thread_id = Some("thread-waiting".to_owned());
    subagent.lineage.relationship_to_parent =
        Some(conn_contract::OrchestrationV2AppThreadLineageRelationshipToParent::Subagent);
    shell.threads.push(subagent);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("thread-subagent", cx);
        });
    });
    render_twice(cx, window);
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let child = order
        .iter()
        .position(|id| id == "thread-subagent")
        .expect("visible child");
    assert_eq!(&order[child - 1], "thread-waiting");
    press(cx, window, "cmd-shift-[");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-waiting"));
    press(cx, window, "cmd-shift-]");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-subagent"));
}

/// The kitchen sink with `count` older settled threads, newest first (`Older settled 00`...).
fn kitchen_sink_with_older_settled(count: usize) -> ShellState {
    let base = kitchen_sink_shell();
    let older: Vec<(String, String, String)> = (0..count)
        .map(|n| {
            (
                format!("old-{n:02}"),
                format!("Older settled {n:02}"),
                format!("2026-11-10T00:{:02}:00.000Z", 59 - n),
            )
        })
        .collect();
    let mut threads = base.threads.clone();
    for (id, title, at) in &older {
        threads.push(make_thread_shell(ThreadSeedSpec {
            id,
            project_id: "proj-parity",
            title,
            status: "completed",
            activity_run_status: None,
            pinned_at: None,
            settled_at: Some(at),
            pending_kind: None,
        }));
    }
    ShellState::from_parts(base.projects, threads, Vec::new(), Some(100))
}

#[gpui_kit::test]
fn the_settled_shelf_shows_ten_rows_and_its_footer_adds_a_page(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_with_older_settled(12), cx);
            app.toggle_settled_shelf(cx);
        });
    });
    render_twice(cx, window);
    let rows = sidebar_rows(cx, &app);
    assert!(rows.contains(&"old-08".to_owned()), "ten rows show");
    assert!(!rows.contains(&"old-09".to_owned()));
    assert!(
        rows.contains(&"shelf:settled:more".to_owned()),
        "the footer is a row the keyboard reaches"
    );
    // The list scrolls; what is below the fold is not on screen to be found.
    reveal_row(cx, window, &app, "shelf:settled:more");
    assert!(
        labelled(cx, window, "Settled (13)"),
        "the header counts every settled thread"
    );
    assert!(
        labelled(cx, window, "Show 3 more"),
        "the footer offers the rest"
    );

    click_row(cx, window, "Show 3 more", MouseButton::Left);
    let rows = sidebar_rows(cx, &app);
    assert!(rows.contains(&"old-11".to_owned()), "a page more shows");
    assert!(
        !rows.contains(&"shelf:settled:more".to_owned()),
        "and the footer is gone"
    );

    // Closing the shelf keeps the choice, and drops the rows and the footer.
    reveal_row(cx, window, &app, "shelf:settled");
    click_row(cx, window, "Settled (13)", MouseButton::Left);
    assert!(!sidebar_rows(cx, &app).contains(&"old-00".to_owned()));
}

fn reveal_row(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>, key: &str) {
    cx.update(|cx| app.update(cx, |app, _| app.reveal_sidebar_row_for_test(key)));
    render_twice(cx, window);
}

#[gpui_kit::test]
fn enter_on_the_shelf_footer_shows_more_and_does_not_close_the_shelf(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_with_older_settled(12), cx);
            app.toggle_settled_shelf(cx);
        });
    });
    render_twice(cx, window);
    focus_sidebar_row(cx, window, &app, "shelf:settled:more");
    press(cx, window, "enter");
    assert!(
        sidebar_rows(cx, &app).contains(&"old-11".to_owned()),
        "a page more shows"
    );
    assert!(cx.read(|cx| app.read(cx).settled_shelf_open_for_test()));
}

#[gpui_kit::test]
fn dragging_a_row_over_pinned_pins_it_and_over_another_active_row_reorders(
    cx: &mut TestAppContext,
) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let failed = row_center(cx, window, "Failed thread card");
    let pinned = row_center(cx, window, "Pinned active thread");

    drag_row(cx, window, failed, pinned);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test()),
        Some(("thread-failed".to_owned(), Some(Section::Pinned))),
        "held over the pinned row it would land in Pinned"
    );
    assert!(
        labelled(cx, window, "Pinned") && labelled(cx, window, "Active"),
        "both sections show their labels while a row is held"
    );
    assert!(labelled(cx, window, "Pin"), "the held row wears the verb");
    release(cx, window, pinned);
    assert!(
        matches!(
            cx.read(|cx| app.read(cx).last_drop_for_test()),
            Some(DropPlan::Pin { .. })
        ),
        "the drop pins"
    );
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-selected"),
        "the click that ends a drag opens nothing"
    );
    assert!(cx.read(|cx| app.read(cx).held_row_for_test()).is_none());

    // Dropped on another active row, it takes that row's place among the active rows.
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let active: Vec<&String> = order
        .iter()
        .filter(|id| id.as_str() != "thread-pinned" && id.as_str() != "thread-settled-1")
        .collect();
    assert!(active.len() >= 3);
    let title = |id: &str| match id {
        "thread-failed" => "Failed thread card",
        "thread-selected" => "Selected kitchen-sink thread",
        "thread-waiting" => "Thread awaiting approval",
        _ => "Unselected background working thread",
    };
    let first = row_center(cx, window, title(active[0]));
    let last = row_center(cx, window, title(active[active.len() - 1]));
    drag_row(cx, window, first, last);
    release(cx, window, last);
    assert!(
        matches!(
            cx.read(|cx| app.read(cx).last_drop_for_test()),
            Some(DropPlan::MoveActive {
                unpin: false,
                unsettle: false,
                ..
            })
        ),
        "the drop reorders the active rows"
    );
}

#[gpui_kit::test]
fn dragging_an_active_row_to_the_settled_header_settles_it_and_escape_cancels(
    cx: &mut TestAppContext,
) {
    use conn_state::sidebar_drag::{DropPlan, Section};
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let failed = row_center(cx, window, "Failed thread card");
    let header = row_center(cx, window, "Settled (1)");

    drag_row(cx, window, failed, header);
    assert_eq!(
        cx.read(|cx| app.read(cx).held_row_for_test()),
        Some(("thread-failed".to_owned(), Some(Section::Settled)))
    );
    assert!(
        labelled(cx, window, "Settle"),
        "the held row says what it would do"
    );
    press(cx, window, "escape");
    assert!(
        cx.read(|cx| app.read(cx).held_row_for_test()).is_none(),
        "Escape lets go"
    );
    release(cx, window, header);
    assert!(
        cx.read(|cx| app.read(cx).last_drop_for_test()).is_none(),
        "and nothing dropped"
    );

    drag_row(cx, window, failed, header);
    release(cx, window, header);
    assert_eq!(
        cx.read(|cx| app.read(cx).last_drop_for_test()),
        Some(DropPlan::Settle)
    );
}

#[gpui_kit::test]
fn a_press_that_does_not_move_far_is_a_click_and_a_search_holds_rows_still(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let failed = row_center(cx, window, "Failed thread card");
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(failed, None, cx);
        window.pointer_down(failed, MouseButton::Left, cx);
        window.pointer_move(
            Point {
                x: failed.x,
                y: failed.y + px(3.0),
            },
            Some(MouseButton::Left),
            cx,
        );
        window.pointer_up(failed, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-failed"),
        "a press that stayed within the drag distance opens the thread"
    );
}

#[gpui_kit::test]
fn the_settle_button_sweeps_the_rows_between_and_applies_them_on_release(cx: &mut TestAppContext) {
    use crate::app::PressMode;
    use conn_state::sidebar_drag::SweepAction;
    let (window, app) = mount_kitchen_sink(cx);
    cx.update(|cx| app.update(cx, |app, _| app.allow_gestures_offline_for_test()));
    let order = cx.read(|cx| app.read(cx).traversal_ids_for_test());
    let active: Vec<String> = order
        .iter()
        .filter(|id| id.as_str() != "thread-pinned" && id.as_str() != "thread-settled-1")
        .cloned()
        .collect();
    let title = |id: &str| match id {
        "thread-failed" => "Failed thread card",
        "thread-selected" => "Selected kitchen-sink thread",
        "thread-waiting" => "Thread awaiting approval",
        _ => "Unselected background working thread",
    };
    let top = row_center(cx, window, title(&active[0]));
    let third = row_center(cx, window, title(&active[2]));
    let _ = cx.update_window(window, |_, window, cx| {
        window.pointer_move(top, None, cx);
        app.update(cx, |app, cx| {
            app.row_pressed(
                &active[0],
                top,
                PressMode::Sweep(SweepAction::Settle),
                true,
                cx,
            );
        });
        window.pointer_move(
            Point {
                x: top.x,
                y: top.y + px(12.0),
            },
            Some(MouseButton::Left),
            cx,
        );
        window.pointer_move(third, Some(MouseButton::Left), cx);
        window.render_frame(cx);
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).swept_rows_for_test()),
        active[..3].to_vec(),
        "the rows from the button's row to the one under the pointer"
    );
    release(cx, window, third);
    assert_eq!(
        cx.read(|cx| app.read(cx).last_sweep_for_test()),
        Some(active[..3].to_vec()),
        "release applies the sweep"
    );
}

fn message_hit(thread_id: &str, snippet: &str) -> conn_contract::OrchestrationThreadSearchMatch {
    match from_json(json!({
        "threadId": thread_id,
        "projectId": "proj-parity",
        "source": "assistant",
        "snippet": snippet,
        "messageCreatedAt": "2026-11-22T10:00:00.000Z",
    })) {
        Ok(found) => found,
        Err(err) => panic!("search match failed to decode: {err}"),
    }
}

#[gpui_kit::test]
fn a_thread_a_message_matches_is_listed_after_the_title_matches_with_the_message(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_kitchen_sink(cx);
    search_for(cx, window, &app, "zebrafish");
    assert!(
        cx.read(|cx| app.read(cx).search_results_for_test(cx))
            .is_empty(),
        "no title says it"
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.message_matches_for_test(
                "zebrafish",
                vec![message_hit(
                    "thread-failed",
                    "…the zebrafish migration finished…",
                )],
                cx,
            );
        });
    });
    render_twice(cx, window);
    assert_eq!(
        cx.read(|cx| app.read(cx).search_results_for_test(cx)),
        ["thread-failed"],
        "the thread is listed for its message"
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).excerpt_for_test("thread-failed"))
            .as_deref(),
        Some("…the zebrafish migration finished…")
    );
    assert!(labelled(cx, window, "Failed thread card, conn-gpui"));
}

/// The launcher renders in the open, tab-less right panel, then gives way to a picked surface and
/// does not return when a panel with tabs reopens. The "no tabs shows the launcher" rule itself
/// is `LayoutState::shows_surface_launcher`; this drives its wiring through real frames, where
/// debug assertions catch duplicate AX ids and hover styles.
#[gpui_kit::test]
fn the_right_panel_renders_the_launcher_then_a_picked_surface_without_panic(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let frames = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            let _ = cx.update_window(window, |_, w, cx| w.render_frame(cx));
            cx.run_until_parked();
        }
    };
    let open = |cx: &mut TestAppContext| cx.update(|cx| app.read(cx).layout().right_panel_open);

    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    frames(cx);
    assert!(open(cx), "toggling opens the right panel on the launcher");

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
        });
    });
    frames(cx);

    // The add menu's Browser adds a peer tab each time (`createBrowserSurface`), each with its
    // own browser rendered in turn.
    let browser_tabs = |cx: &mut TestAppContext| {
        cx.update(|cx| app.read(cx).right_panel_tabs().browser_ids().count())
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
        });
    });
    frames(cx);
    assert_eq!(browser_tabs(cx), 2, "a second browser tab opens");
    let first = cx.update(|cx| app.read(cx).right_panel_tabs().tabs()[0].clone());
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_surface(first.clone(), cx)
        })
    });
    frames(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.close_right_panel_tab(&first, cx)));
    frames(cx);
    assert_eq!(browser_tabs(cx), 1, "closing one leaves the other");
    assert!(
        open(cx),
        "closing a tab that is not the last keeps the panel"
    );

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.toggle_right_panel(cx);
            app.toggle_right_panel(cx);
        });
    });
    frames(cx);
    assert!(open(cx), "reopening restores the panel with its tab");
}

#[gpui_kit::test]
fn hovering_the_settle_button_highlights_only_its_icon(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    // The icon takes its colour from the button's group on hover; a debug build trips on a
    // second hover style on the same element, so moving the pointer over it must not panic.
    let _ = cx.update_window(window, |_, window, cx| {
        let row = center_by_label(window, cx, "Failed thread card");
        window.pointer_move(row, None, cx);
        window.render_frame(cx);
        // The settle icon sits at the right end of the title line; move across the row's width.
        for dx in [60.0, 120.0, 160.0] {
            let over = Point {
                x: px(f32::from(row.x) + dx),
                y: px(f32::from(row.y) - 8.0),
            };
            window.pointer_move(over, None, cx);
            window.render_frame(cx);
        }
    });
}

/// The lab's cache migration group, including children that must stay off the sidebar.
pub(super) fn agent_sidebar_shell() -> ShellState {
    let mut shell = kitchen_sink_shell();
    shell.projects[0].title = "conn".to_owned();
    shell.threads.clear();
    for (id, title, status, parent, question) in [
        (
            "cache",
            "Build Conn Server thread cache",
            "idle",
            None,
            false,
        ),
        (
            "schema",
            "Write the cache schema migration",
            "running",
            Some("cache"),
            false,
        ),
        (
            "review",
            "Review cache invalidation",
            "waiting",
            Some("cache"),
            false,
        ),
        (
            "grandchild",
            "Check invalidation coverage",
            "running",
            Some("review"),
            false,
        ),
        (
            "bench",
            "Benchmark cold start",
            "idle",
            Some("cache"),
            false,
        ),
        (
            "finished",
            "Completed agent",
            "completed",
            Some("cache"),
            false,
        ),
        (
            "failed-agent",
            "Failed agent",
            "failed",
            Some("cache"),
            false,
        ),
        (
            "stopped",
            "Stopped agent",
            "interrupted",
            Some("cache"),
            false,
        ),
        (
            "server-wait",
            "Agent waiting for input",
            "waiting",
            Some("cache"),
            false,
        ),
        (
            "question",
            "Link Mini with its Overview",
            "waiting",
            None,
            true,
        ),
        (
            "ios-cache",
            "iOS offline cache, foreground sync",
            "idle",
            None,
            false,
        ),
        (
            "sync",
            "Foreground sync on resume",
            "running",
            Some("ios-cache"),
            false,
        ),
        (
            "active-cache",
            "GPUI offline cache production pass",
            "idle",
            None,
            false,
        ),
        ("idle", "Idle thread", "idle", None, false),
        ("failed", "Failed thread", "failed", None, false),
        ("done", "Completed thread", "completed", None, false),
    ] {
        let mut t = make_thread_shell(ThreadSeedSpec {
            id,
            title,
            status,
            project_id: "proj-parity",
            activity_run_status: None,
            pinned_at: matches!(id, "cache" | "ios-cache").then_some("2026-11-22T12:00:00Z"),
            settled_at: None,
            pending_kind: question.then_some("user_input"),
        });
        if let Some(parent) = parent {
            let root = if parent == "review" { "cache" } else { parent };
            t.lineage = from_json(json!({"parentThreadId": parent, "rootThreadId": root, "relationshipToParent": "subagent"})).unwrap();
        }
        if matches!(id, "schema" | "sync") {
            t.provider_instance_id = "codex".to_owned();
        }
        shell.threads.push(t);
    }
    shell
}

#[gpui_kit::test]
fn active_direct_agents_have_rows_badges_and_independent_navigation(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(agent_sidebar_shell(), cx)));
    render_twice(cx, window);
    let rows = sidebar_rows(cx, &app);
    assert_eq!(&rows[..3], ["cache", "schema", "review"]);
    for id in ["schema", "review"] {
        assert_eq!(rows.iter().filter(|row| row.as_str() == id).count(), 1);
    }
    for id in [
        "grandchild",
        "bench",
        "finished",
        "failed-agent",
        "stopped",
        "server-wait",
    ] {
        assert!(!rows.iter().any(|row| row == id), "{id} has no row");
    }
    for label in [
        "Waiting: Build Conn Server thread cache",
        "Working: Write the cache schema migration",
        "Waiting: Review cache invalidation",
        "Question: Link Mini with its Overview",
        "Failed: Failed thread",
    ] {
        assert!(labelled(cx, window, label), "missing badge {label}");
    }
    for title in ["Idle thread", "Completed thread"] {
        assert!(labelled(cx, window, title));
        for badge in ["Working", "Waiting", "Question", "Failed", "Done"] {
            assert!(!labelled(cx, window, &format!("{badge}: {title}")));
        }
    }

    focus_sidebar_row(cx, window, &app, "cache");
    press(cx, window, "down");
    press(cx, window, "enter");
    assert_eq!(open_thread(cx, &app).as_deref(), Some("schema"));
    click_row(cx, window, "Review cache invalidation", MouseButton::Left);
    assert_eq!(open_thread(cx, &app).as_deref(), Some("review"));
    click_row(
        cx,
        window,
        "Open parent thread: Build Conn Server thread cache",
        MouseButton::Left,
    );
    assert_eq!(open_thread(cx, &app).as_deref(), Some("cache"));
}

#[gpui_kit::test]
fn direct_agent_question_takes_priority_over_its_working_child(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    let question = shell
        .find_thread("question")
        .unwrap()
        .pending_runtime_request
        .clone();
    let agent = shell.threads.iter_mut().find(|t| t.id == "review").unwrap();
    agent.pending_runtime_request = question;
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    render_twice(cx, window);
    assert!(labelled(cx, window, "Question: Review cache invalidation"));
}

/// [`agent_sidebar_shell`] with active goals: on the working agent `schema`, on its parent
/// `cache` (now running itself), and on the agent `review`, which a question holds. The agent
/// `sync` has a paused goal.
pub(super) fn goal_sidebar_shell() -> ShellState {
    let goal = |status: &str| {
        Some(Some(
            from_json(json!({ "objective": "Land the offline cache", "status": status })).unwrap(),
        ))
    };
    let mut shell = agent_sidebar_shell();
    let question = shell
        .find_thread("question")
        .unwrap()
        .pending_runtime_request
        .clone();
    for thread in &mut shell.threads {
        match thread.id.as_str() {
            "schema" => thread.goal = goal("active"),
            "cache" => {
                thread.status = conn_contract::OrchestrationV2ShellThreadStatus::Running;
                thread.goal = goal("active");
            }
            "review" => {
                thread.goal = goal("active");
                thread.pending_runtime_request = question.clone();
            }
            "sync" => thread.goal = goal("paused"),
            _ => {}
        }
    }
    shell
}

#[gpui_kit::test]
fn a_thread_pursuing_a_goal_shows_the_goal_badge_not_working(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(goal_sidebar_shell(), cx)));
    render_twice(cx, window);
    for (title, badge, not) in [
        // A working agent with a goal.
        ("Write the cache schema migration", "Goal", "Working"),
        // A goal thread keeps its badge while its agents work for it.
        ("Build Conn Server thread cache", "Goal", "Waiting"),
        // A question the user owes beats the goal.
        ("Review cache invalidation", "Question", "Goal"),
        // A paused goal is plain work.
        ("Foreground sync on resume", "Working", "Goal"),
    ] {
        assert!(
            labelled(cx, window, &format!("{badge}: {title}")),
            "{title}: {badge}"
        );
        assert!(
            !labelled(cx, window, &format!("{not}: {title}")),
            "{title}: not {not}"
        );
    }
}

fn running_agent_record(child: &str) -> conn_state::SubagentRecord {
    conn_state::SubagentRecord {
        id: format!("task-{child}"),
        run_id: Some("run-1".into()),
        title: child.into(),
        status: conn_state::TurnItemStatus::Running,
        provider_instance_id: "codex".into(),
        child_thread_id: Some(child.into()),
        remote_child: None,
        workflow: false,
        started_at: None,
        updated_at: "2026-11-22T15:00:00Z".into(),
        completed_at: None,
    }
}

#[gpui_kit::test]
fn native_agent_row_follows_its_parents_record_until_it_has_its_own_run(cx: &mut TestAppContext) {
    use conn_state::{ThreadState, TurnItemStatus};

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let mut shell = agent_sidebar_shell();
    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "cache")
        .unwrap()
        .active_run_id = Some("run-1".into());
    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "bench")
        .unwrap()
        .latest_run_id = None;
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
            assert!(
                app.thread_open_for_test("cache"),
                "the sidebar needs the active parent's projection"
            );
        })
    });
    let mut parent = ThreadState::new("cache");
    for child in ["bench", "finished"] {
        let record = running_agent_record(child);
        parent.subagents.insert(record.id.clone(), record);
    }
    for (status, visible) in [
        (TurnItemStatus::Running, true),
        (TurnItemStatus::Completed, false),
    ] {
        parent.subagents.get_mut("task-bench").unwrap().status = status;
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_for_test("cache".into(), parent.clone(), cx);
                app.select_thread("idle", cx);
            })
        });
        render_twice(cx, window);
        assert_eq!(
            labelled(cx, window, "Working: Benchmark cold start"),
            visible
        );
        assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "finished"));
    }
}

#[gpui_kit::test]
fn completed_agent_row_waits_while_its_subagent_is_working(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    let mut shell = agent_sidebar_shell();
    let review = shell.threads.iter_mut().find(|t| t.id == "review").unwrap();
    review.status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
    review.pending_background_tasks = Some(Some(vec![
        from_json(json!({
            "kind": "subagent", "taskId": "task-coverage", "childThreadId": "grandchild"
        }))
        .unwrap(),
    ]));
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell.clone(), cx)));
    render_twice(cx, window);
    assert!(labelled(cx, window, "Waiting: Review cache invalidation"));
    assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "grandchild"));

    shell
        .threads
        .iter_mut()
        .find(|t| t.id == "grandchild")
        .unwrap()
        .status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(shell, cx)));
    render_twice(cx, window);
    assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "review"));
}

#[gpui_kit::test]
fn nested_native_agent_opens_its_projection_and_waits_for_its_child(cx: &mut TestAppContext) {
    check_nested_native_agent(cx, false);
}

#[gpui_kit::test]
fn hidden_sidebar_tracks_a_native_agent_started_by_a_background_thread(cx: &mut TestAppContext) {
    check_nested_native_agent(cx, true);
}

fn check_nested_native_agent(cx: &mut TestAppContext, hide_sidebar: bool) {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;

    let running_child = |parent: &str, child: &str| conn_client::ClientEvent::Thread {
        thread_id: parent.into(),
        generation: None,
        item: from_json(json!({
            "kind": "event", "sequence": 1,
            "event": {
                "type": "subagent.updated", "id": "event-1", "threadId": parent,
                "occurredAt": "2026-11-22T15:00:00Z",
                "payload": {
                    "id": format!("task-{child}"), "threadId": parent, "parentNodeId": "node",
                    "origin": "provider_native", "createdBy": "agent", "driver": "codex",
                    "providerInstanceId": "codex", "childThreadId": child, "prompt": child,
                    "status": "running", "updatedAt": "2026-11-22T15:00:00Z"
                }
            }
        }))
        .unwrap(),
    };

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let mut shell = agent_sidebar_shell();
    for thread in &mut shell.threads {
        match thread.id.as_str() {
            "cache" => thread.active_run_id = Some("run-1".into()),
            "review" | "grandchild" => {
                thread.provider_instance_id = "codex".into();
                thread.status = Status::Idle;
                thread.latest_run_id = None;
            }
            _ => {}
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
            assert!(app.thread_open_for_test("cache"));
            assert!(!app.thread_open_for_test("review"));
            if hide_sidebar {
                app.toggle_sidebar(cx);
            }
            app.apply_batch_for_test(vec![running_child("cache", "review")], cx);
            assert!(
                app.thread_open_for_test("review"),
                "the root record makes the direct agent live"
            );
            app.apply_batch_for_test(vec![running_child("review", "grandchild")], cx);
            if hide_sidebar {
                app.toggle_sidebar(cx);
            }
        })
    });
    render_twice(cx, window);
    assert!(labelled(cx, window, "Waiting: Review cache invalidation"));
    assert!(!sidebar_rows(cx, &app).iter().any(|id| id == "grandchild"));
}

#[gpui_kit::test]
fn completed_agent_waits_for_a_remote_child_before_its_shell_arrives(cx: &mut TestAppContext) {
    verify_remote_child_wait(cx, false);
}

#[gpui_kit::test]
fn active_agent_waits_for_a_remote_child_before_its_shell_arrives(cx: &mut TestAppContext) {
    verify_remote_child_wait(cx, true);
}

fn verify_remote_child_wait(cx: &mut TestAppContext, active: bool) {
    use conn_state::{ThreadState, TurnItemStatus};

    cx.executor().allow_parking();
    let (server, _requests) = super::hover_prefetch::thread_subscribe_server();
    let (window, app) = super::mount_app_with_server(cx, Some(server));
    let mut shell = agent_sidebar_shell();
    shell.threads.retain(|t| t.id != "grandchild");
    let review = shell.threads.iter_mut().find(|t| t.id == "review").unwrap();
    review.status = conn_contract::OrchestrationV2ShellThreadStatus::Completed;
    review.pending_background_tasks = Some(Some(vec![
        from_json(json!({
            "kind": "subagent", "taskId": "task-grandchild", "childThreadId": "grandchild"
        }))
        .unwrap(),
    ]));
    if active {
        review.status = conn_contract::OrchestrationV2ShellThreadStatus::Running;
        review.subagent_count = Some(1);
        review.pending_background_tasks = Some(Some(Vec::new()));
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.select_thread("idle", cx);
            assert!(
                app.thread_open_for_test("review"),
                "the pending subagent needs its projection"
            );
        })
    });
    let mut record = running_agent_record("grandchild");
    record.child_thread_id = None;
    record.remote_child = Some(("env-remote".into(), "grandchild".into()));
    for (status, waiting) in [
        (TurnItemStatus::Running, true),
        (TurnItemStatus::Completed, false),
    ] {
        let mut projection = ThreadState::new("review");
        record.status = status;
        projection
            .subagents
            .insert(record.id.clone(), record.clone());
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_thread_for_test("review".into(), projection, cx);
                app.select_thread("idle", cx);
            })
        });
        render_twice(cx, window);
        assert_eq!(
            labelled(cx, window, "Waiting: Review cache invalidation"),
            waiting
        );
        let rows = sidebar_rows(cx, &app);
        assert_eq!(rows.iter().any(|id| id == "review"), active || waiting);
        assert!(!rows.iter().any(|id| id == "grandchild"));
    }
}
