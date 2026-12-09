//! Cmd-hover and Cmd-click resolve in the connected workspace via `EditorState`'s
//! `resolve_mouse_position`-backed LSP hooks and open the returned Files tab.
use crate::navigation::{offset_to_row_utf16, prefetch_target_file, symbol_span};
use crate::{FilesEvent, FilesPanel};
use conn_client::Connection;
use conn_contract::source::{
    DefinitionQuery, DefinitionRequest, DefinitionTarget, SourceLines, SourceLocation,
    workspace_relative,
};
use gpui_kit::{
    App, Modifiers, Task, WeakEntity, Window,
    component::input::{DefinitionProvider, EditorState, HoverProvider, Rope, RopeExt},
};
use lsp_types::{LocationLink, Position, Range};
use std::rc::Rc;
use std::time::Duration;

const HOVER_DEBOUNCE: Duration = Duration::from_millis(90);

pub(super) fn configure(
    editor: &mut EditorState,
    conn: Connection,
    thread: String,
    path: String,
    cwd: Option<String>,
    panel: WeakEntity<FilesPanel>,
) {
    editor.lsp_mut().hover_provider = Some(Rc::new(PassiveHover {
        thread: thread.clone(),
        path: path.clone(),
        panel: panel.clone(),
    }));
    editor.lsp_mut().definition_provider = Some(Rc::new(Definitions {
        conn,
        thread: thread.clone(),
        path: path.clone(),
        cwd,
        panel: panel.clone(),
    }));
    editor.lsp_mut().show_document = Some(Rc::new(move |params, _, cx| {
        let Some(range) = params.selection else {
            return true;
        };
        let Some(target) = url::Url::parse(params.uri.as_str())
            .ok()
            .and_then(|uri| uri.to_file_path().ok())
        else {
            return true;
        };
        let Some(relative) = target
            .strip_prefix("/")
            .ok()
            .and_then(|s| s.to_str())
            .filter(|s| workspace_relative(s))
        else {
            return true;
        };
        let _ = panel.update(cx, |p, cx| {
            if p.is_showing(&thread, &path) {
                p.definition_handled_on_down = true;
                p.definition_press = None;
                if p.definition_file
                    .as_ref()
                    .is_none_or(|file| file.relative_path != relative)
                    && let Some(file) = p.take_prefetched_definition_file(relative)
                {
                    p.definition_file = Some(file);
                }
                p.definition_lookup = None;
                p.range_error = None;
                cx.emit(FilesEvent::Definition(SourceLocation {
                    path: relative.into(),
                    lines: Some(SourceLines {
                        start_line: range.start.line as usize + 1,
                        end_line: range.end.line as usize + 1,
                    }),
                }));
            }
        });
        true
    }));
}

struct PassiveHover {
    thread: String,
    path: String,
    panel: WeakEntity<FilesPanel>,
}

impl HoverProvider for PassiveHover {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui_kit::Result<Option<lsp_types::Hover>>> {
        let point = offset_to_row_utf16(text, offset);
        let position = window.mouse_position();
        let _ = self.panel.update(cx, |panel, cx| {
            if panel.is_showing(&self.thread, &self.path) {
                panel.last_hover_offset = Some(offset);
                panel.last_hover_position = Some(position);
                panel.php_definition_at_point(point, false, true, cx);
            }
        });
        Task::ready(Ok(None))
    }
}

struct Definitions {
    conn: Connection,
    thread: String,
    path: String,
    cwd: Option<String>,
    panel: WeakEntity<FilesPanel>,
}

impl DefinitionProvider for Definitions {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui_kit::Result<Vec<LocationLink>>> {
        // `gpui-base` probes `handle_hover_definition` during right-click mouse-up (with no
        // modifiers held) before opening the context menu; never fire a definition lookup or
        // surface errors for that probe (explicit "Go to Definition" menu clicks still run
        // `on_action_go_to_definition` later).
        let suppressed_by_right_click = self
            .panel
            .read_with(cx, |panel, _| panel.suppress_right_click_definition)
            .unwrap_or(true);
        if suppressed_by_right_click {
            return Task::ready(Ok(vec![]));
        }

        let modifiers = window.modifiers();
        let is_hover = modifiers.secondary(cx);
        let pure_secondary = modifiers == Modifiers::secondary_key(cx);
        if is_hover && !pure_secondary {
            let _ = self.panel.update(cx, |panel, _| {
                if panel.is_showing(&self.thread, &self.path) {
                    panel.cancel_hover_lookup();
                }
            });
            return Task::ready(Ok(vec![]));
        }

        let Some((row, utf16_col)) = offset_to_row_utf16(text, offset) else {
            return Task::ready(Ok(vec![]));
        };
        let line = text
            .slice_line(row as usize)
            .to_string()
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        let span = symbol_span(&line, row, utf16_col);
        let mouse_pos = window.mouse_position();

        // Snapshot `preview_generation` per lookup rather than at editor construction so
        // unchanged reloads (which bump `preview_generation` while reusing `self.editor`)
        // never permanently disable Cmd-hover.
        let Ok(Some(generation)) = self.panel.update(cx, |panel, _| {
            if !panel.is_showing(&self.thread, &self.path) {
                return None;
            }
            if is_hover {
                panel.last_hover_offset = Some(offset);
                panel.last_hover_position = Some(mouse_pos);
                if span.is_none() {
                    panel.cancel_hover_lookup();
                }
            }
            Some(panel.preview_generation)
        }) else {
            return Task::ready(Ok(vec![]));
        };

        if is_hover && span.is_none() {
            return Task::ready(Ok(vec![]));
        }

        let (column, origin_range) = match span {
            Some(span) => (span.start_utf16, Some(span.origin_range())),
            None => (utf16_col, None),
        };
        let symbol = (row, column);

        if is_hover {
            let cached = self
                .panel
                .update(cx, |panel, _| {
                    if !panel.is_showing(&self.thread, &self.path) {
                        return None;
                    }
                    panel
                        .cached_lookup(symbol)
                        .map(|res| res.as_ref().map(|(loc, _)| loc.clone()).map_err(|_| ()))
                })
                .ok()
                .flatten();
            if let Some(cached) = cached {
                return match cached {
                    Ok(location) => Task::ready(
                        link_from_location(&location, origin_range)
                            .map(|link| vec![link])
                            .or_else(|_| Ok(vec![])),
                    ),
                    Err(()) => Task::ready(Ok(vec![])),
                };
            }
        } else {
            let cached = self
                .panel
                .update(cx, |panel, _| {
                    if !panel.is_showing(&self.thread, &self.path) {
                        return None;
                    }
                    let (location, contents) = panel.take_cached_ok_lookup(symbol)?;
                    panel.definition_file = contents;
                    panel.range_error = None;
                    Some(location)
                })
                .ok()
                .flatten();
            if let Some(location) = cached {
                return Task::ready(
                    link_from_location(&location, origin_range)
                        .map(|link| vec![link])
                        .or_else(|_| Ok(vec![])),
                );
            }
        }

        let query = DefinitionRequest {
            thread_id: self.thread.clone(),
            query: DefinitionQuery {
                path: self.path.clone(),
                line: row + 1,
                column: column + 1,
                expected_line: Some(line),
            },
        };
        let conn = self.conn.clone();
        let thread = self.thread.clone();
        let path = self.path.clone();
        let cwd = self.cwd.clone();
        let panel = self.panel.clone();

        cx.spawn(async move |cx| {
            if is_hover {
                cx.background_executor().timer(HOVER_DEBOUNCE).await;
                let Ok(cached) = panel.update(cx, |panel, _| {
                    if panel.preview_generation != generation || !panel.is_showing(&thread, &path) {
                        return Some(Err(()));
                    }
                    panel
                        .cached_lookup(symbol)
                        .map(|res| res.as_ref().map(|(loc, _)| loc.clone()).map_err(|_| ()))
                }) else {
                    // Panel was dropped during the debounce window; do not send a request.
                    return Ok(vec![]);
                };
                if let Some(cached) = cached {
                    return match cached {
                        Ok(location) => Ok(link_from_location(&location, origin_range)
                            .into_iter()
                            .collect()),
                        Err(()) => Ok(vec![]),
                    };
                }
            }

            match conn.first_source_definition(query, is_hover).await {
                Ok(targets) => {
                    let Some(target) = targets.into_iter().next() else {
                        let message = "No definition found here.".to_owned();
                        let _ = panel.update(cx, |panel, cx| {
                            if is_hover {
                                panel.store_hover_result(
                                    &thread,
                                    &path,
                                    generation,
                                    symbol,
                                    Err(message),
                                );
                            } else if panel.preview_generation == generation
                                && panel.is_showing(&thread, &path)
                            {
                                panel.definition_error(message, cx);
                            }
                        });
                        return Ok(vec![]);
                    };
                    let contents = match cwd.as_deref() {
                        Some(cwd) => {
                            prefetch_target_file(
                                &conn,
                                cwd,
                                &path,
                                &target.path,
                                !is_hover,
                                &panel,
                                cx,
                            )
                            .await
                        }
                        None => None,
                    };
                    let location = SourceLocation {
                        path: target.path.clone(),
                        lines: Some(SourceLines {
                            start_line: target.lines.start_line,
                            end_line: target.lines.start_line,
                        }),
                    };
                    let _ = panel.update(cx, |panel, _| {
                        if is_hover {
                            panel.store_hover_result(
                                &thread,
                                &path,
                                generation,
                                symbol,
                                Ok((location, contents)),
                            );
                        } else if panel.preview_generation == generation
                            && panel.is_showing(&thread, &path)
                        {
                            panel.definition_file = contents;
                            panel.range_error = None;
                        }
                    });
                    Ok(vec![link(target, origin_range)?])
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = panel.update(cx, |panel, cx| {
                        if is_hover {
                            panel.store_hover_result(
                                &thread,
                                &path,
                                generation,
                                symbol,
                                Err(message),
                            );
                        } else if panel.preview_generation == generation
                            && panel.is_showing(&thread, &path)
                        {
                            panel.definition_error(message, cx);
                        }
                    });
                    Ok(vec![])
                }
            }
        })
    }
}

fn link_from_location(
    location: &SourceLocation,
    origin_selection_range: Option<Range>,
) -> gpui_kit::Result<LocationLink> {
    let lines = location.lines.unwrap_or(SourceLines {
        start_line: 1,
        end_line: 1,
    });
    link(
        DefinitionTarget {
            path: location.path.clone(),
            lines,
        },
        origin_selection_range,
    )
}

fn link(
    target: DefinitionTarget,
    origin_selection_range: Option<Range>,
) -> gpui_kit::Result<LocationLink> {
    let url = url::Url::from_file_path(std::path::Path::new("/").join(target.path))
        .map_err(|_| std::io::Error::other("Invalid workspace file path"))?;
    let start_line = u32::try_from(
        target
            .lines
            .start_line
            .checked_sub(1)
            .ok_or_else(|| std::io::Error::other("Invalid target line"))?,
    )?;
    let range = Range::new(Position::new(start_line, 0), Position::new(start_line, 0));
    Ok(LocationLink {
        origin_selection_range,
        target_uri: url.as_str().parse()?,
        target_range: range,
        target_selection_range: range,
    })
}
