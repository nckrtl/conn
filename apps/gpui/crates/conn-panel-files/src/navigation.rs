//! Speculative lookups belong to the displayed file. Only a click may open a tab.
use super::{FilesEvent, FilesPanel, PreviewState};
use conn_client::Connection;
use conn_contract::{
    ProjectReadFileInput, ProjectReadFileResult,
    rpc::projects::read_file,
    source::{DefinitionQuery, DefinitionRequest, SourceLines, SourceLocation},
};
use gpui_kit::component::input::{Rope, RopeExt as _};
use gpui_kit::{AsyncApp, Context, Modifiers, Task, WeakEntity, Window};
use lsp_types::{Position, Range};
use std::time::{Duration, Instant};

pub(super) type Destination = Result<(SourceLocation, Option<ProjectReadFileResult>), String>;

const LOOKUP_CACHE_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SymbolSpan {
    pub(super) row: u32,
    pub(super) start_utf16: u32,
    pub(super) start_char: u32,
    pub(super) end_char: u32,
}

impl SymbolSpan {
    /// Range formatted for `gpui-base`'s `RopeExt::position_to_offset` (0-based line and char index).
    pub(super) fn origin_range(self) -> Range {
        Range::new(
            Position::new(self.row, self.start_char),
            Position::new(self.row, self.end_char),
        )
    }
}

pub(super) struct Lookup {
    symbol: (u32, u32),
    clicked: bool,
    started: bool,
    ready: Option<(Instant, Destination)>,
    _task: Task<()>,
}

#[cfg(feature = "automation")]
impl Lookup {
    pub(super) fn has_target(&self) -> bool {
        matches!(&self.ready, Some((_, Ok((_, Some(_))))))
    }
}

impl FilesPanel {
    pub(super) fn cancel_hover_lookup(&mut self) {
        if self
            .definition_lookup
            .as_ref()
            .is_some_and(|entry| !entry.clicked)
        {
            self.definition_lookup = None;
        }
    }

    pub fn cancel_hover(&mut self, cx: &mut Context<'_, Self>) {
        self.cancel_hover_lookup();
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.clear_hover_state(cx));
        }
    }

    pub(super) fn clear_hover_cursor(&mut self, cx: &mut Context<'_, Self>) {
        self.last_hover_offset = None;
        self.last_hover_position = None;
        self.cancel_hover(cx);
    }

    /// Responds to modifier transitions while the Files preview is visible.
    /// Releasing `⌘` immediately clears any underline/pointer cursor left on the editor.
    pub fn php_modifiers_changed(
        &mut self,
        modifiers: Modifiers,
        window: &Window,
        cx: &mut Context<'_, Self>,
    ) {
        if modifiers == Modifiers::secondary_key(cx) {
            let pointer_still_on_symbol = self
                .last_hover_position
                .is_some_and(|pos| (window.mouse_position() - pos).magnitude() <= 2.0);
            if pointer_still_on_symbol && let Some(offset) = self.last_hover_offset {
                self.php_definition_at_offset(offset, false, false, cx);
            }
        } else {
            self.cancel_hover(cx);
        }
    }

    pub(super) fn cached_lookup(&self, symbol: (u32, u32)) -> Option<&Destination> {
        let entry = self.definition_lookup.as_ref()?;
        if entry.symbol != symbol {
            return None;
        }
        let (at, result) = entry.ready.as_ref()?;
        (at.elapsed() < LOOKUP_CACHE_TTL).then_some(result)
    }

    pub(super) fn take_cached_ok_lookup(
        &mut self,
        symbol: (u32, u32),
    ) -> Option<(SourceLocation, Option<ProjectReadFileResult>)> {
        let fresh_ok = self.definition_lookup.as_ref().is_some_and(|entry| {
            entry.symbol == symbol
                && matches!(
                    &entry.ready,
                    Some((at, Ok(_))) if at.elapsed() < LOOKUP_CACHE_TTL
                )
        });
        if !fresh_ok {
            return None;
        }
        let entry = self.definition_lookup.take()?;
        let (_, Ok(dest)) = entry.ready? else {
            return None;
        };
        Some(dest)
    }

    pub(super) fn store_hover_result(
        &mut self,
        thread: &str,
        path: &str,
        generation: u64,
        symbol: (u32, u32),
        destination: Destination,
    ) {
        if self.preview_generation != generation || !self.is_showing(thread, path) {
            return;
        }
        if self
            .definition_lookup
            .as_ref()
            .is_some_and(|entry| entry.clicked)
        {
            return;
        }
        self.definition_lookup = Some(Lookup {
            symbol,
            clicked: false,
            started: true,
            ready: Some((Instant::now(), destination)),
            _task: Task::ready(()),
        });
    }

    pub(super) fn take_prefetched_definition_file(
        &mut self,
        target_path: &str,
    ) -> Option<ProjectReadFileResult> {
        let entry = self.definition_lookup.as_mut()?;
        let (_, Ok((location, contents))) = entry.ready.as_mut()? else {
            return None;
        };
        (location.path == target_path)
            .then(|| contents.take())
            .flatten()
    }

    /// Resolves or prefetches the PHP definition at an `EditorState` byte offset
    /// (call only outside an active `EditorState` update).
    pub(super) fn php_definition_at_offset(
        &mut self,
        offset: usize,
        click: bool,
        passive: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(editor) = &self.editor else {
            return;
        };
        let point = offset_to_row_utf16(editor.read(cx).text(), offset);
        self.php_definition_at_point(point, click, passive, cx);
    }

    /// Resolves or prefetches the PHP definition at an already-resolved `(row, utf16_col)`
    /// without borrowing `self.editor` (safe to call from inside `EditorState` LSP callbacks).
    pub(super) fn php_definition_at_point(
        &mut self,
        point: Option<(u32, u32)>,
        click: bool,
        passive: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let (
            PreviewState::Loaded {
                path,
                raw_contents,
                truncated,
            },
            Some(_editor),
            Some(conn),
            Some(thread),
            Some(cwd),
        ) = (
            &self.preview,
            &self.editor,
            self.connection.clone(),
            self.thread.clone(),
            self.workspace_root.clone(),
        )
        else {
            return;
        };
        if *truncated || !path.ends_with(".php") {
            return;
        }
        let Some(((row, utf16_col), line)) = point
            .and_then(|(row, col)| Some(((row, col), raw_contents.lines().nth(row as usize)?)))
        else {
            if !click {
                self.cancel_hover_lookup();
            }
            return;
        };
        let column = match symbol_span(line, row, utf16_col) {
            Some(span) => span.start_utf16,
            None if click => utf16_col,
            None => {
                self.cancel_hover_lookup();
                return;
            }
        };
        if passive && !is_method_call(line, column) {
            self.cancel_hover_lookup();
            return;
        }
        let symbol = (row, column);
        if let Some(entry) = &mut self.definition_lookup {
            if !click && entry.clicked {
                return;
            }
            if entry.symbol == symbol
                && entry
                    .ready
                    .as_ref()
                    .is_none_or(|(at, _)| at.elapsed() < LOOKUP_CACHE_TTL)
            {
                if !click {
                    return;
                }
                if let Some((_, result)) = entry.ready.take() {
                    if result.is_ok() {
                        self.definition_lookup = None;
                        self.open_definition(result, cx);
                        return;
                    }
                } else if entry.started {
                    entry.clicked = true;
                    return;
                }
            }
        }
        let query = DefinitionRequest {
            thread_id: thread.clone(),
            query: DefinitionQuery {
                path: path.clone(),
                line: row + 1,
                column: column + 1,
                expected_line: Some(line.to_owned()),
            },
        };
        let path = path.clone();
        let generation = self.preview_generation;
        let task = cx.spawn(async move |this, cx| {
            if !click {
                // Passive hover is invoked via `EditorState`'s `HoverProvider`, which already
                // debounces for 150 ms; add 30 ms here to keep the 180 ms dwell target.
                let delay = Duration::from_millis(if passive { 30 } else { 90 });
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |panel, _| {
                    if let Some(entry) = &mut panel.definition_lookup {
                        entry.started = true;
                    }
                });
            }
            let destination = async {
                let mut targets = conn.first_source_definition(query.clone(), !click).await;
                if !click
                    && !targets.as_ref().is_ok_and(|targets| !targets.is_empty())
                    && this
                        .update(cx, |panel, _| {
                            panel
                                .definition_lookup
                                .as_ref()
                                .is_some_and(|entry| entry.clicked)
                        })
                        .unwrap_or(false)
                {
                    targets = conn.first_source_definition(query, false).await;
                }
                let target = targets
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .next()
                    .ok_or_else(|| "No definition found here.".to_owned())?;
                let target_path = target.path;
                let contents =
                    prefetch_target_file(&conn, &cwd, &path, &target_path, click, &this, cx).await;
                Ok((
                    SourceLocation {
                        path: target_path,
                        lines: Some(SourceLines {
                            start_line: target.lines.start_line,
                            end_line: target.lines.start_line,
                        }),
                    },
                    contents,
                ))
            }
            .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.preview_generation != generation || !panel.is_showing(&thread, &path) {
                    return;
                }
                if let Some(entry) = &mut panel.definition_lookup {
                    if entry.clicked {
                        panel.definition_lookup = None;
                        panel.open_definition(destination, cx);
                    } else {
                        entry.ready = Some((Instant::now(), destination));
                    }
                }
            });
        });
        self.definition_lookup = Some(Lookup {
            symbol,
            clicked: click,
            started: click,
            ready: None,
            _task: task,
        });
    }

    fn open_definition(&mut self, destination: Destination, cx: &mut Context<'_, Self>) {
        match destination {
            Ok((location, contents)) => {
                self.definition_file = contents;
                self.range_error = None;
                cx.emit(FilesEvent::Definition(location));
            }
            Err(error) => self.definition_error(error, cx),
        }
    }
}

pub(super) async fn prefetch_target_file(
    conn: &Connection,
    cwd: &str,
    current_path: &str,
    target_path: &str,
    skip_if_recent: bool,
    panel: &WeakEntity<FilesPanel>,
    cx: &mut AsyncApp,
) -> Option<ProjectReadFileResult> {
    if target_path == current_path {
        return None;
    }
    let cached = skip_if_recent
        && panel
            .update(cx, |panel, _| {
                panel
                    .recent_text
                    .iter()
                    .any(|file| file.path() == Some(target_path))
            })
            .unwrap_or(false);
    if cached {
        return None;
    }
    conn.call::<read_file::Payload, read_file::Success>(
        "projects.readFile",
        &ProjectReadFileInput {
            cwd: cwd.to_owned(),
            relative_path: target_path.to_owned(),
            allow_missing: None,
        },
    )
    .await
    .ok()
}

pub(super) fn offset_to_row_utf16(text: &Rope, offset: usize) -> Option<(u32, u32)> {
    let clamped = offset.min(text.len());
    let point = text.offset_to_point(clamped);
    let column = text.slice_line(point.row).byte_to_utf16_idx(point.column);
    Some((u32::try_from(point.row).ok()?, u32::try_from(column).ok()?))
}

fn is_identifier_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric() || !ch.is_ascii()
}

// Key a hover by the identifier, so moving between letters shares the same request.
pub(super) fn symbol_span(line: &str, row: u32, column: u32) -> Option<SymbolSpan> {
    let mut unit = 0u32;
    let mut char_idx = 0u32;
    let mut active: Option<(u32, u32)> = None;
    for ch in line.chars() {
        let len_utf16 = ch.len_utf16() as u32;
        if is_identifier_char(ch) {
            active.get_or_insert((unit, char_idx));
        } else {
            if let Some((start_utf16, start_char)) = active.take()
                && column < unit
            {
                return Some(SymbolSpan {
                    row,
                    start_utf16,
                    start_char,
                    end_char: char_idx,
                });
            }
            if column < unit + len_utf16 {
                return None;
            }
        }
        unit += len_utf16;
        char_idx += 1;
    }
    let (start_utf16, start_char) = active?;
    (column < unit).then_some(SymbolSpan {
        row,
        start_utf16,
        start_char,
        end_char: char_idx,
    })
}

// Plain pointer hover is speculative only on PHP member calls. Phpactor resolves the receiver.
pub(super) fn is_method_call(line: &str, column: u32) -> bool {
    let mut units = 0;
    let Some((byte, _)) = line.char_indices().find(|(_, ch)| {
        let start = units;
        units += ch.len_utf16() as u32;
        start == column
    }) else {
        return false;
    };
    let prefix = line[..byte].trim_end();
    (prefix.ends_with("->") || prefix.ends_with("::"))
        && line[byte..]
            .trim_start_matches(is_identifier_char)
            .trim_start()
            .starts_with('(')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_shares_identifiers_in_utf16_columns() {
        let line = "/*🦀*/ Cläss::run";
        let class_span = symbol_span(line, 0, 7).unwrap();
        assert_eq!(
            class_span,
            SymbolSpan {
                row: 0,
                start_utf16: 7,
                start_char: 6,
                end_char: 11,
            }
        );
        assert_eq!(symbol_span(line, 0, 11), Some(class_span));
        assert_eq!(symbol_span(line, 0, 12), None);
        assert_eq!(
            symbol_span(line, 0, 16),
            Some(SymbolSpan {
                row: 0,
                start_utf16: 14,
                start_char: 13,
                end_char: 16,
            })
        );
        assert!(is_method_call("/*🦀*/ Cläss::run()", 14));
        assert!(is_method_call("    ?->columns ([", 7));
        assert!(!is_method_call("    ->columns;", 6));
        assert!(!is_method_call("function columns()", 9));
    }
}
