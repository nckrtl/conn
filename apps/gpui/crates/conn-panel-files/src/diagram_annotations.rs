//! Annotations on a drawn Mermaid chart, as on a browser page. The Annotations button opens the
//! project's annotation queue, whose Annotate switch (or Cmd/Ctrl+Shift+A) turns annotation mode
//! on. A click on the chart then opens a comment card for the step under it. The pin is saved
//! in the project, keyed to the file (`conn-file:<path>`), and queued in the thread that owns
//! the panel. The page draws the file's pins at their chart points.

use super::*;
use conn_annotations::{
    AnnotationAction, CreateReply, PendingPinDraft, PinComposerCallbacks, QueuePopoverAnchor,
    QueuePopoverCallbacks, is_annotation_toggle_shortcut, render_pin_composer,
    render_queue_popover, toggle_annotation_dictation,
};
use conn_state::{AnnotationPinPoint, AnnotationRecord, DetectedDomElement};
use gpui_kit::{FontWeight, KeyDownEvent};
use serde_json::Value;

impl gpui_kit::EventEmitter<AnnotationAction> for FilesPanel {}

/// The drawn chart's pin state beside the shared [`conn_annotations::AnnotationUiState`].
#[derive(Debug, Default)]
pub(super) struct DiagramPin {
    /// Where the pin being made sits in the chart, as the page reported it.
    pub anchor: Option<mermaid::Anchor>,
    /// Counts the pages drawn. A save that answers after the page changed leaves the new one
    /// alone: it may show another file, or another thread's project.
    pub page: u64,
    /// The pin on its way to the server, by id. A new pin started meanwhile replaces it.
    pub saving: Option<String>,
}

/// A new page starts outside annotation mode, as a browser page does after a load. Takes the
/// fields, so the panel can call it while it reads the shown file.
pub(super) fn reset(annotations: &mut conn_annotations::AnnotationUiState, pin: &mut DiagramPin) {
    annotations.annotating = false;
    annotations.queue_open = false;
    annotations.confirming_remove = false;
    annotations.hovered_element = None;
    annotations.cancel_pin();
    pin.anchor = None;
    pin.saving = None;
    pin.page = pin.page.wrapping_add(1);
}

impl FilesPanel {
    /// The project's annotations, and whether a pin can be saved: the panel shows a thread of a
    /// known project. The drawn chart's pins follow.
    pub fn sync_annotations(
        &mut self,
        annotations: Vec<AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let was_annotating = self.annotations.annotating;
        self.annotations.sync(annotations, claimers, project_ready);
        if was_annotating && !self.annotations.annotating {
            self.diagram_pin.anchor = None;
            self.run_diagram_script(&mermaid::annotating_script(false), cx);
        }
        self.push_diagram_pins(cx);
        cx.notify();
    }

    /// The drawn chart's file, by its path from the project root, and its source, once the page
    /// has drawn it. A file opened by an absolute path outside the thread's folder (a chat link
    /// into another checkout) has no such path, so it takes no annotations: they would never
    /// meet the same file's pins.
    pub(super) fn diagram_file(&self) -> Option<(&str, &str)> {
        let PreviewState::Loaded {
            path, raw_contents, ..
        } = &self.preview
        else {
            return None;
        };
        self.mermaid.as_ref().filter(|view| view.zoom.is_some())?;
        Some((
            project_path(path, self.workspace_root.as_deref())?,
            raw_contents,
        ))
    }

    fn run_diagram_script(&self, script: &str, cx: &App) {
        if let Some(view) = &self.mermaid {
            view.surface.read(cx).run_js(script);
        }
    }

    /// Sends the page the pins on the drawn chart's file.
    pub(super) fn push_diagram_pins(&self, cx: &App) {
        let Some((path, _)) = self.diagram_file() else {
            return;
        };
        let pins = mermaid::pins(
            &self.annotations.annotations,
            &self.annotations.claimers,
            path,
            self.annotations.annotating,
        );
        self.run_diagram_script(&mermaid::pins_script(&pins), cx);
    }

    /// A newly drawn chart: the page starts outside annotation mode with this file's pins.
    pub(super) fn on_diagram_drawn(&self, cx: &App) {
        self.run_diagram_script(&mermaid::annotating_script(self.annotations.annotating), cx);
        self.push_diagram_pins(cx);
    }

    /// Turns annotation mode on or off on the drawn chart, and gives the chart the keyboard, as
    /// a browser page gets it.
    pub(super) fn toggle_diagram_annotating(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.annotations.project_ready || self.diagram_file().is_none() {
            return;
        }
        self.annotations.toggle_annotating();
        if !self.annotations.annotating {
            self.diagram_pin.anchor = None;
        }
        self.run_diagram_script(&mermaid::annotating_script(self.annotations.annotating), cx);
        // Done pins show only while annotating.
        self.push_diagram_pins(cx);
        if let Some(view) = &self.mermaid {
            view.surface
                .update(cx, |surface, cx| surface.focus(window, cx));
        }
        cx.notify();
    }

    /// A page message about annotations: a click in annotation mode, or the draft pin moving
    /// with the canvas. Returns whether the message was one of them.
    pub(super) fn on_diagram_annotation_message(
        &mut self,
        message: &Value,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if let Some(at) = mermaid::draft_position(message) {
            if let (Some(draft), Some((x, y))) = (self.annotations.pending_pin.as_mut(), at) {
                draft.local_x = x;
                draft.local_y = y;
                cx.notify();
            }
            return true;
        }
        let Some(anchor) = mermaid::Anchor::from_message(message) else {
            return false;
        };
        let location = self
            .diagram_file()
            .filter(|_| self.annotations.annotating)
            .map(|(path, source)| mermaid::location(path, source, &anchor));
        let Some(location) = location else {
            // Annotation mode ended while the click was on its way.
            self.run_diagram_script(mermaid::CLEAR_DRAFT_SCRIPT, cx);
            return true;
        };
        let (width, height) = self.diagram_bounds.get().map_or((0.0, 0.0), |bounds| {
            (f32::from(bounds.size.width), f32::from(bounds.size.height))
        });
        let percent = |at: f32, size: f32| {
            if size > 0.0 {
                (f64::from(at) / f64::from(size) * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            }
        };
        let draft = PendingPinDraft {
            point: AnnotationPinPoint {
                x_pct: percent(anchor.pane_x, width),
                y_pct: percent(anchor.pane_y, height),
                viewport_w: f64::from(width),
                viewport_h: f64::from(height),
            },
            local_x: anchor.pane_x,
            local_y: anchor.pane_y,
            detected: Some(DetectedDomElement {
                element: anchor.element(),
                element_path: Some(location),
                ..DetectedDomElement::default()
            }),
        };
        // The previous pin goes, with any dictation still on its way to it.
        self.annotations.cancel_pin();
        self.annotations.begin_pin(draft, window, cx);
        self.diagram_pin.anchor = Some(anchor);
        self.diagram_pin.saving = None;
        cx.notify();
        true
    }

    /// Saves the pin being made. It stays open until the server answers: a refusal keeps it,
    /// and its comment, with the error.
    pub(super) fn submit_diagram_annotation(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotations.saving {
            return;
        }
        let comment = self
            .annotations
            .comment_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let Some(anchor) = self
            .diagram_pin
            .anchor
            .clone()
            .filter(|_| !comment.is_empty())
        else {
            return;
        };
        let id = self.annotations.next_annotation_id();
        let (Some((path, source)), Some(view)) = (self.diagram_file(), self.mermaid.as_ref())
        else {
            return;
        };
        let capture = mermaid::capture(id.clone(), comment, path, &view.chart, source, &anchor);
        self.annotations.saving = true;
        self.annotations.save_error = None;
        self.diagram_pin.saving = Some(id.clone());
        let page = self.diagram_pin.page;
        let panel = cx.entity().downgrade();
        let reply = CreateReply::new(move |result, cx| {
            let _ = panel.update(cx, |panel, cx| {
                // Only this page's pin of this save closes; a newer pin keeps its card. A
                // thread switch drops the chart before the next one counts as a new page.
                let same_page = panel.diagram_pin.page == page && panel.diagram_file().is_some();
                let open = same_page && panel.diagram_pin.saving.as_deref() == Some(id.as_str());
                if open {
                    panel.diagram_pin.saving = None;
                    panel.annotations.saving = false;
                }
                match result {
                    Ok(record) => {
                        if open {
                            panel.annotations.cancel_pin();
                            panel.diagram_pin.anchor = None;
                            panel.run_diagram_script(mermaid::CLEAR_DRAFT_SCRIPT, cx);
                        }
                        // On the same page the pin shows at once; the project's list brings
                        // it too.
                        if same_page
                            && !panel
                                .annotations
                                .annotations
                                .iter()
                                .any(|r| r.id == record.id)
                        {
                            panel.annotations.annotations.push(record);
                            panel.push_diagram_pins(cx);
                        }
                    }
                    Err(error) if open => panel.annotations.save_error = Some(error),
                    Err(_) => {}
                }
                cx.notify();
            });
        });
        cx.emit(AnnotationAction::Create {
            capture,
            reply: Some(reply),
        });
        cx.notify();
    }

    fn cancel_diagram_pin(&mut self, cx: &mut Context<'_, Self>) {
        self.annotations.cancel_pin();
        self.diagram_pin.anchor = None;
        self.diagram_pin.saving = None;
        self.run_diagram_script(mermaid::CLEAR_DRAFT_SCRIPT, cx);
        cx.notify();
    }

    /// Keys over a drawn chart, before the page sees them: Cmd/Ctrl+Shift+A turns annotation
    /// mode on or off, and Escape drops the pin being made, then leaves annotation mode.
    pub(super) fn diagram_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.diagram_file().is_none() {
            return;
        }
        if is_annotation_toggle_shortcut(&event.keystroke) {
            if !event.is_held {
                self.toggle_diagram_annotating(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key == "escape"
            && !(modifiers.platform || modifiers.control || modifiers.alt || modifiers.shift)
        {
            if self.annotations.pending_pin.is_some() {
                self.cancel_diagram_pin(cx);
                cx.stop_propagation();
            } else if self.annotations.annotating {
                self.toggle_diagram_annotating(window, cx);
                cx.stop_propagation();
            }
        }
    }

    /// The Annotations button in a drawn chart's action group: it opens the queue, and shows
    /// the primary tint while annotation mode is on.
    pub(super) fn render_diagram_annotations_button(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::AnyElement {
        let waiting = self.annotations.counts().waiting;
        let label = if waiting > 0 {
            format!("Annotations ({waiting} waiting)")
        } else {
            "Annotations".to_owned()
        };
        let annotating = self.annotations.annotating;
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let color = if annotating {
            to_hsla(self.tokens.primary)
        } else if self.annotations.queue_open {
            to_hsla(self.tokens.foreground)
        } else {
            to_hsla(self.tokens.muted_foreground)
        };
        div()
            .id("files-mermaid-annotations")
            .test_support()
            .a11y_button("panel.files.mermaid-annotations", label.clone())
            .size(px(TOOLBAR_BTN_SIZE_PX))
            .rounded(px(9999.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(self.annotations.queue_open, |el| el.bg(hover_bg))
            .when(annotating, |el| {
                el.bg(conn_ui::chrome::alpha(self.tokens.primary, 0.22))
            })
            .hover(move |s| s.bg(hover_bg))
            .conn_tooltip(format!("{label} (⌘⇧A to annotate)"), &self.tokens)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.annotations.toggle_queue();
                    cx.notify();
                }),
            )
            .child(superhero_icon("superhero/comment-text.svg", 14.0, color))
            .into_any_element()
    }

    /// The project's annotation queue, below the action group, as the browser shows it.
    pub(super) fn render_diagram_annotations_popover(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.annotations.queue_open {
            return None;
        }
        let entity = cx.entity();
        let callbacks = QueuePopoverCallbacks {
            on_toggle_annotating: {
                let entity = entity.clone();
                Rc::new(move |window, cx| {
                    entity.update(cx, |this, cx| this.toggle_diagram_annotating(window, cx));
                })
            },
            on_remove_ids: {
                let entity = entity.clone();
                Rc::new(move |ids, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.annotations.confirming_remove = false;
                        cx.emit(AnnotationAction::Remove { ids });
                        cx.notify();
                    });
                })
            },
            on_change_claim: {
                let entity = entity.clone();
                Rc::new(move |id, change, _, cx| {
                    entity.update(cx, |_this, cx| {
                        cx.emit(AnnotationAction::ChangeClaim { id, change });
                        cx.notify();
                    });
                })
            },
            on_set_confirming_remove: {
                let entity = entity.clone();
                Rc::new(move |confirming, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.annotations.confirming_remove = confirming;
                        cx.notify();
                    });
                })
            },
            on_close: Rc::new(move |_, cx| {
                entity.update(cx, |this, cx| {
                    this.annotations.queue_open = false;
                    this.annotations.confirming_remove = false;
                    cx.notify();
                });
            }),
        };
        Some(render_queue_popover(
            &self.annotations,
            &self.tokens,
            QueuePopoverAnchor::BelowRight,
            callbacks,
        ))
    }

    /// Over a drawn chart: the annotation mode banner, and the comment card of the pin being
    /// made, beside its pin. A tracker keeps the pane's size for the card.
    pub(super) fn render_diagram_overlays(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Vec<gpui_kit::AnyElement> {
        if self.diagram_file().is_none() {
            return Vec::new();
        }
        let bounds = self.diagram_bounds.clone();
        let mut overlays = vec![
            canvas(move |frame, _, _| bounds.set(Some(frame)), |_, (), _, _| {})
                .absolute()
                .size_full()
                .into_any_element(),
        ];
        if self.annotations.annotating {
            overlays.push(
                div()
                    .id("files-mermaid-annotating")
                    .test_support()
                    .a11y_group("panel.files.mermaid-annotating", "Annotating diagram")
                    .absolute()
                    .top(px(TOOLBAR_PAD_PX * 2.0 + TOOLBAR_HEIGHT_PX + 4.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .rounded(px(9999.0))
                            .bg(to_hsla(self.tokens.popover))
                            .border_1()
                            .border_color(conn_ui::chrome::alpha(self.tokens.primary, 0.6))
                            .px(px(10.0))
                            .py(px(3.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(to_hsla(self.tokens.popover_foreground))
                            .child("Annotating diagram · click a step to comment"),
                    )
                    .into_any_element(),
            );
        }
        let viewport = self
            .diagram_bounds
            .get()
            .map(|b| (f32::from(b.size.width), f32::from(b.size.height)));
        let entity = cx.entity();
        let composer = render_pin_composer(
            &self.annotations,
            &self.tokens,
            viewport,
            PinComposerCallbacks {
                on_submit: {
                    let entity = entity.clone();
                    Rc::new(move |window, cx| {
                        entity.update(cx, |this, cx| this.submit_diagram_annotation(window, cx));
                    })
                },
                on_cancel: {
                    let entity = entity.clone();
                    Rc::new(move |_, cx| {
                        entity.update(cx, |this, cx| this.cancel_diagram_pin(cx));
                    })
                },
                on_toggle_dictation: Rc::new(move |window, cx| {
                    entity.update(cx, |panel, cx| {
                        toggle_annotation_dictation(panel, window, cx, |this: &mut FilesPanel| {
                            &mut this.annotations
                        });
                    });
                }),
            },
        );
        overlays.extend(composer);
        overlays
    }
}

/// `path` from the project root: as the Files tree gives it, or an absolute path inside the
/// thread's folder `root`. `None` for an absolute path anywhere else, and for a `~` path (a
/// chat link), whose home folder only the thread's server knows.
fn project_path<'a>(path: &'a str, root: Option<&str>) -> Option<&'a str> {
    if path.starts_with('~') {
        return None;
    }
    if !path.starts_with('/') {
        return Some(path.trim_start_matches("./")).filter(|path| !path.is_empty());
    }
    let root = root?.trim_end_matches('/');
    path.strip_prefix(root)?
        .strip_prefix('/')
        .filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use super::project_path;

    #[test]
    fn a_file_is_named_by_its_path_from_the_project_root() {
        let root = Some("/work/conn/");
        assert_eq!(project_path("docs/a.mmd", root), Some("docs/a.mmd"));
        assert_eq!(project_path("./docs/a.mmd", None), Some("docs/a.mmd"));
        assert_eq!(
            project_path("/work/conn/docs/a.mmd", root),
            Some("docs/a.mmd")
        );
        // Another checkout, a sibling folder that shares the prefix, or no folder: no path.
        assert_eq!(project_path("/work/conn-feature/docs/a.mmd", root), None);
        assert_eq!(project_path("/elsewhere/docs/a.mmd", root), None);
        assert_eq!(project_path("/work/conn/docs/a.mmd", None), None);
        assert_eq!(project_path("/work/conn/", root), None);
        assert_eq!(project_path("~/conn/docs/a.mmd", root), None);
    }
}
