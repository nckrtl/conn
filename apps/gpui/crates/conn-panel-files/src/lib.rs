//! Files right-panel surfaces, as Conn's `FileBrowserPanel` and `FilePreviewPanel`: the Files
//! tab is one full-width Pierre-themed lazy tree (`projects.listEntries`) under a soft search
//! field and `ToolbarGroup`; a file opens as its own tab showing a selectable syntax-highlighted
//! read-only preview (`projects.readFile`) under a breadcrumb subheader.

#![forbid(unsafe_code)]

mod definition;
mod diagram_annotations;
pub mod editor_settings;
mod file_kind;
pub mod file_path;
mod mermaid;
mod navigation;
mod navigator;
mod tree;
mod view_prefs;

use conn_panel_browser::isolated_surface::{IsolatedSurface, SurfaceEvent};
use conn_ui::a11y::ConnA11yExt as _;
use std::cell::Cell;
use std::fmt;
use std::rc::Rc;

use conn_client::Connection;
use conn_contract::rpc::projects::{list_entries, read_file, search_entries};
use conn_contract::{
    ProjectEntryKind, ProjectListEntriesInput, ProjectReadFileInput, ProjectSearchEntriesInput,
};
use conn_theme::Tokens;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Animation, AnimationExt as _, App, ClipboardItem, Context, Entity, InteractiveElement,
    IntoElement, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, SharedString,
    Styled, Subscription, Task, Transformation, Window, anchored, canvas, deferred, div,
    percentage, px,
};
use gpui_kit::{Image, ImageFormat, ImageSource, ObjectFit, RenderImage, img};
use std::sync::Arc;

use self::file_kind::PreviewKind;
use self::file_path::Crumb;
use self::tree::FileTreeState;
use conn_contract::source::{SourceLines, SourceSelection};
use conn_ui::chrome::{ConnTooltipExt as _, FloatingSurfaceExt as _};
use conn_ui::color::to_hsla;
use conn_ui::file_icons;
use conn_ui::icons::superhero_icon;
use gpui_kit::component::input::{
    Editor, EditorState, RangeDecoration, RangeDecorationStyle, RopeExt as _,
};

/// Space above the first source line in the preview.
const PREVIEW_TOP_PAD_PX: f32 = 12.0;
/// What the preview says when a linked file is not on the thread's machine.
const FILE_NOT_FOUND: &str = "This file does not exist.";
/// The tree's status lines while it has no folder to list (see `unavailable_status`).
const NO_THREAD: &str = "Open a thread to browse its files.";
const NO_FOLDER_YET: &str = "Waiting for this thread's folder\u{2026}";
const CONNECTING: &str = "Connecting to this thread's server\u{2026}";
/// Width of the fade at a breadcrumb trail edge that has more crumbs beyond it.
const CRUMB_FADE_PX: f32 = 14.0;
const TREE_ROW_HEIGHT_PX: f32 = 28.0;
const TREE_LABEL_GAP_PX: f32 = 5.0;
/// Corner radius of the Files tree hover and selection highlight.
const TREE_ROW_RADIUS_PX: f32 = 5.0;
/// Standard panel UI text size (`text-ui`: 13px / 20px).
const UI_TEXT_PX: f32 = 13.0;
const UI_LINE_HEIGHT_PX: f32 = 20.0;
const FILE_TEXT_INSET_PX: f32 = 12.0;
const CRUMB_PAD_PX: f32 = 2.0;
/// Breadcrumb text size.
const BREADCRUMB_TEXT_PX: f32 = 13.0;
/// Shared search and path toolbar padding.
const TOOLBAR_PAD_PX: f32 = 8.0;
const TOOLBAR_HEIGHT_PX: f32 = 32.0;
const TOOLBAR_INNER_PAD_PX: f32 = 3.0;
const TOOLBAR_BTN_SIZE_PX: f32 = 25.0;
/// Space between floating control groups.
const CONTROL_GROUP_GAP_PX: f32 = 6.0;
/// Space between the words and badges of a chart's title.
const TITLE_GAP_PX: f32 = 8.0;
/// Space before the word "Flow" in a chart's title.
const TITLE_PAD_PX: f32 = 12.0;
/// The narrowest title worth showing; a narrower pane drops it.
const TITLE_MIN_PX: f32 = 72.0;
/// A floating pill's left and right borders. A canvas that measures a pill spans only the
/// space inside them.
const PILL_BORDERS_PX: f32 = 2.0;
/// Inset of the breadcrumb trail on the panel, which has no path pill around it.
const PATH_INSET_PX: f32 = 4.0;
/// Left padding of a tree status line: where a top-level row's name starts
/// (indent 8 + 16px icon slot + 5px gap).
const TREE_STATUS_INDENT_PX: f32 = 8.0 + 16.0 + TREE_LABEL_GAP_PX;

#[derive(Clone, Debug)]
enum PreviewState {
    Empty,
    Loading(String),
    Loaded {
        path: String,
        raw_contents: String,
        truncated: bool,
    },
    Error {
        path: String,
        message: String,
    },
    /// An image the server sent as bytes, decoded by the panel. The panel frees its pixels and
    /// window texture when the preview changes or the panel closes.
    Image {
        path: String,
        image: Arc<RenderImage>,
    },
    /// A file the Browser panel shows (a PDF): nothing is read here.
    Document {
        path: String,
    },
}

impl PreviewState {
    fn path(&self) -> Option<&str> {
        match self {
            Self::Empty => None,
            Self::Loading(path)
            | Self::Loaded { path, .. }
            | Self::Error { path, .. }
            | Self::Image { path, .. }
            | Self::Document { path } => Some(path),
        }
    }

    fn has_content(&self) -> bool {
        matches!(
            self,
            Self::Loaded { .. } | Self::Image { .. } | Self::Document { .. }
        )
    }
}

/// What the Files surfaces ask of the right panel.
#[derive(Clone, Debug)]
pub enum FilesEvent {
    DisplayedFileChanged,
    /// A file row was clicked: open the file as its own tab.
    OpenFile(String),
    /// A folder crumb was clicked: show the Files tree with that folder expanded and selected.
    RevealFolder,
    /// "Add to chat": put this mention at the end of the composer's draft.
    AddToChat(String),
    /// The Browser panel should show this URL (an HTML or PDF file's signed address).
    OpenInBrowser(String),
    Attach(SourceSelection),
    Definition(conn_contract::source::SourceLocation),
}

impl gpui_kit::EventEmitter<FilesEvent> for FilesPanel {}

/// A breadcrumb's folder menu: what the folder holds, one level at a time.
#[derive(Clone, Debug)]
struct CrumbMenu {
    /// The crumb's own folder: the menu cannot go back above it.
    root: String,
    /// The folder now listed.
    directory: String,
    position: Point<Pixels>,
    load: MenuLoad,
}

/// A file or folder's context menu (`showEntryContextMenu`), and the preview's `Open in` menu.
#[derive(Clone, Debug)]
struct RowMenu {
    path: String,
    position: Point<Pixels>,
}

/// The chip that follows the pointer while a row is dragged toward the composer.
struct MentionDragPreview {
    label: String,
    fg: gpui_kit::Hsla,
    bg: gpui_kit::Hsla,
}

impl Render for MentionDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .py(px(3.0))
            .rounded(px(6.0))
            .bg(self.bg)
            .text_color(self.fg)
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .child(self.label.clone())
    }
}

/// What a row of that menu does.
#[derive(Clone, Copy, Debug)]
enum RowAction {
    Open,
    Reveal,
    CopyRelativePath,
    CopyFullPath,
    CopyMention,
    AddToChat,
}

/// A rendered Mermaid chart: its page, and what the panel draws over it.
struct MermaidView {
    surface: Entity<IsolatedSurface>,
    chart: mermaid::Chart,
    /// The zoom level the page last reported. `None` until the page draws the chart, so the
    /// title and zoom control stay hidden while it loads and when it cannot draw the chart.
    zoom: Option<u16>,
    fit: Rc<ChromeFit>,
    _events: Subscription,
}

/// What the floating row over a chart drops when the pane is too narrow for all of it: the
/// title's review status, then the word "Flow", then the title, then the zoom group. The
/// action group always stays whole. The space left beside the title, measured after each
/// layout, decides; the next frame shows the result.
struct ChromeFit {
    /// How many parts are dropped, 0 to 4.
    dropped: Cell<usize>,
    /// The room each part needs to come back, in the order they go.
    room: [Cell<Pixels>; 4],
    /// The title's width in the last layout.
    title_width: Cell<Pixels>,
}

impl Default for ChromeFit {
    fn default() -> Self {
        Self {
            dropped: Cell::new(0),
            room: [
                Cell::default(),
                Cell::default(),
                Cell::new(px(TITLE_MIN_PX + CONTROL_GROUP_GAP_PX)),
                Cell::default(),
            ],
            title_width: Cell::default(),
        }
    }
}

impl ChromeFit {
    /// Takes the space left beside the title. Returns whether the row should change.
    fn measure(&self, spare: Pixels) -> bool {
        let dropped = self.dropped.get();
        let crowded = spare < px(0.5);
        let next = match dropped {
            // The kind is cut short: drop the status, then "Flow".
            0 | 1 if crowded => dropped + 1,
            // The kind is too short to read: drop the title.
            2 if crowded && self.title_width.get() < px(TITLE_MIN_PX) => 3,
            // The groups still overflow: drop the zoom group.
            3 if crowded => 4,
            // A part comes back with a pixel to spare, so the row never flips back.
            1.. if spare >= self.room[dropped - 1].get() + px(1.0) => dropped - 1,
            _ => dropped,
        };
        self.dropped.replace(next) != next
    }

    /// Draws nothing; passes its parent's width inside any border to `record` after each
    /// layout.
    fn note(self: &Rc<Self>, record: impl Fn(&Self, Pixels) + 'static) -> impl IntoElement {
        let fit = self.clone();
        canvas(
            move |bounds, _, _| record(&fit, bounds.size.width),
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
    }
}

#[derive(Clone, Debug)]
enum MenuLoad {
    Loading,
    Ready(Vec<conn_contract::ProjectEntry>),
    Failed,
}

/// Draws a Markdown file's rendered preview from `(element id, source, tokens)`. `conn-app`
/// passes the chat's Markdown renderer, so this crate does not depend on the chat.
pub type MarkdownRenderer = Rc<dyn Fn(&str, &str, &Tokens) -> gpui_kit::AnyElement>;

/// Files explorer and read-only source preview panel.
pub struct FilesPanel {
    /// True while this entity draws a file tab (the preview), false for the Files tree.
    showing_preview: bool,
    tokens: Tokens,
    /// Renders Markdown previews; without one a Markdown file shows its source.
    markdown: Option<MarkdownRenderer>,
    mermaid: Option<MermaidView>,
    /// Annotations on a drawn chart: the project's list, the mode and the pin being made.
    annotations: conn_annotations::AnnotationUiState,
    /// The pin being made on a drawn chart, and the save on its way.
    diagram_pin: diagram_annotations::DiagramPin,
    /// The drawn chart's pane, for the comment card.
    diagram_bounds: Rc<Cell<Option<gpui_kit::Bounds<Pixels>>>>,
    connection: Option<Connection>,
    workspace_root: Option<String>,
    thread: Option<String>,
    tree: FileTreeState,
    tree_error: Option<String>,
    preview: PreviewState,
    recent_text: std::collections::VecDeque<PreviewState>,
    pending_path: Option<String>,
    loading_hint: bool,
    /// Preview modes and word wrap are saved to `prefs_path`.
    prefs: view_prefs::ViewPrefs,
    prefs_path: Option<std::path::PathBuf>,
    /// The Copy button shows a check for a moment after it copies (`useCopyToClipboard`).
    copied: bool,
    _copied_reset: Option<Task<()>>,
    editor: Option<Entity<EditorState>>,
    definition_press: Option<Point<Pixels>>,
    definition_handled_on_down: bool,
    suppress_right_click_definition: bool,
    last_hover_offset: Option<usize>,
    last_hover_position: Option<Point<Pixels>>,
    last_editor_scroll: Point<Pixels>,
    definition_lookup: Option<navigation::Lookup>,
    php_preparation: Option<Task<()>>,
    definition_file: Option<conn_contract::ProjectReadFileResult>,
    editor_subscription: Option<Subscription>,
    highlight: Option<gpui_kit::component::input::RangeDecorationCollection>,
    reveal: Option<PendingReveal>,
    range_error: Option<String>,
    search_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
    context_generation: u64,
    preview_generation: u64,
    crumb_menu: Option<CrumbMenu>,
    menu_generation: u64,
    /// The thread whose workspace the files belong to: the server signs file addresses per thread.
    row_menu: Option<RowMenu>,
    /// The breadcrumb trail's sideways scroll, and the path it was last scrolled to the end for.
    crumb_scroll: gpui_kit::ScrollHandle,
    crumbs_scrolled_for: std::cell::RefCell<Option<String>>,
    /// The preview's scroll, so an opened line can be brought to the middle.
    preview_scroll: gpui_kit::ScrollHandle,
    /// A line to reveal once the file has loaded, and the line now flashing.
    pending_reveal: Option<usize>,
    revealed_line: Option<usize>,
    _reveal_flash: Option<Task<()>>,
    /// Only the newest search request may replace the visible results.
    search_generation: u64,
    search_pending: bool,
    search_error: Option<String>,
    thread_id: Option<String>,
    /// The open file shows its rendered view (Markdown, diagram or table) instead of its source.
    render_preview: bool,
}

struct PendingReveal {
    lines: SourceLines,
    excerpt: Option<String>,
    done: tokio::sync::oneshot::Sender<Result<(), String>>,
}

impl fmt::Debug for FilesPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilesPanel")
            .field("workspace_root", &self.workspace_root)
            .field("selected_path", &self.tree.selected())
            .finish_non_exhaustive()
    }
}

impl FilesPanel {
    pub fn new(
        tokens: Tokens,
        connection: Option<Connection>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search files"));
        let sub = cx.subscribe(&search_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                this.tree.set_query(query);
                this.schedule_search(cx);
                cx.notify();
            }
        });
        let prefs_path = view_prefs::ViewPrefs::path();
        // A closed panel frees the image it showed.
        cx.on_release(|this: &mut Self, cx| {
            let preview = std::mem::replace(&mut this.preview, PreviewState::Empty);
            release_preview_image(preview, cx);
        })
        .detach();
        Self {
            showing_preview: false,
            prefs: view_prefs::ViewPrefs::load(prefs_path.as_deref()),
            prefs_path,
            tokens,
            markdown: None,
            mermaid: None,
            annotations: conn_annotations::AnnotationUiState::new(
                conn_annotations::AnnotationSubject::Diagram,
                window,
                cx,
                |this: &mut Self, window, cx| this.submit_diagram_annotation(window, cx),
            ),
            diagram_pin: diagram_annotations::DiagramPin::default(),
            diagram_bounds: Rc::default(),
            connection,
            workspace_root: None,
            thread: None,
            tree: FileTreeState::default(),
            tree_error: None,
            preview: PreviewState::Empty,
            recent_text: Default::default(),
            pending_path: None,
            loading_hint: false,
            copied: false,
            _copied_reset: None,
            editor: None,
            definition_press: None,
            definition_handled_on_down: false,
            suppress_right_click_definition: false,
            last_hover_offset: None,
            last_hover_position: None,
            last_editor_scroll: Point::default(),
            definition_lookup: None,
            php_preparation: None,
            definition_file: None,
            highlight: None,
            editor_subscription: None,
            reveal: None,
            range_error: None,
            search_input,
            _subscriptions: vec![sub],
            context_generation: 0,
            preview_generation: 0,
            crumb_menu: None,
            menu_generation: 0,
            row_menu: None,
            crumb_scroll: gpui_kit::ScrollHandle::new(),
            crumbs_scrolled_for: std::cell::RefCell::new(None),
            preview_scroll: gpui_kit::ScrollHandle::new(),
            pending_reveal: None,
            revealed_line: None,
            _reveal_flash: None,
            search_generation: 0,
            search_pending: false,
            search_error: None,
            thread_id: None,
            render_preview: false,
        }
    }

    /// Sets the thread whose files are shown (file addresses are signed per thread).
    pub fn set_signing_thread(&mut self, thread_id: Option<String>) {
        self.thread_id = thread_id;
    }

    /// Lists `workspace_root` over `connection` from now on. The two always change together: a
    /// folder is a path on one server, so a load with the new connection and the old folder (or
    /// the reverse) would ask a server for another server's path.
    ///
    /// The same connection and folder change nothing: the tree and an open file stay. Anything
    /// else drops what was shown and asked for, and lists the folder once when both are known.
    /// A thread on another machine can show before that machine's connection is up; the folder
    /// is listed when the connection arrives.
    pub fn set_source(
        &mut self,
        connection: Option<Connection>,
        workspace_root: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let same_connection = match (&self.connection, &connection) {
            (Some(current), Some(next)) => current.same_connection(next),
            (None, None) => true,
            _ => false,
        };
        if same_connection && self.workspace_root == workspace_root {
            return;
        }
        self.connection = connection;
        self.workspace_root = workspace_root;
        // An answer to a question asked of the old server or folder must not land here.
        self.context_generation = self.context_generation.wrapping_add(1);
        self.search_generation = self.search_generation.wrapping_add(1);
        self.menu_generation = self.menu_generation.wrapping_add(1);
        self.crumb_menu = None;
        self.search_pending = false;
        self.search_error = None;
        self.tree.clear();
        self.tree_error = None;
        self.reset_preview(cx);
        self.load_directory(String::new(), cx);
        // The filter the user typed still applies to the new folder.
        if !self.tree.query().trim().is_empty() {
            self.schedule_search(cx);
        }
        cx.notify();
    }

    /// Test helper: the error the preview shows, with its path.
    #[doc(hidden)]
    pub fn preview_error_for_test(&self) -> Option<(String, String)> {
        match &self.preview {
            PreviewState::Error { path, message } => Some((path.clone(), message.clone())),
            _ => None,
        }
    }

    /// Test helper: the folder the tree lists, the paths of its rows, and the line it shows
    /// while it has no folder to list.
    #[doc(hidden)]
    pub fn tree_for_test(&self) -> (Option<&str>, Vec<String>, Option<&'static str>) {
        let rows = self.tree.visible_rows();
        (
            self.workspace_root.as_deref(),
            rows.into_iter().map(|row| row.path).collect(),
            self.unavailable_status(),
        )
    }

    /// Test helper: shows `directories` (each folder's entries) under `root`, with the
    /// `expanded` folders open and `selected` chosen.
    #[doc(hidden)]
    pub fn set_tree_for_test(
        &mut self,
        root: &str,
        directories: Vec<(&str, Vec<conn_contract::ProjectEntry>)>,
        expanded: &[&str],
        selected: Option<&str>,
    ) {
        self.workspace_root = Some(root.into());
        for (directory, entries) in directories {
            self.tree.set_directory_entries(directory, entries);
        }
        for directory in expanded {
            self.tree.expand(directory);
        }
        self.tree.select(selected.map(str::to_owned));
    }

    /// Test helper: shows `path` loaded with `contents`, its breadcrumb menu open at `position`
    /// listing `entries` of the root folder.
    #[doc(hidden)]
    pub fn show_crumb_menu_for_test(
        &mut self,
        path: &str,
        contents: &str,
        entries: Vec<conn_contract::ProjectEntry>,
        position: Point<Pixels>,
    ) {
        self.showing_preview = true;
        self.preview = PreviewState::Loaded {
            path: path.into(),
            raw_contents: contents.into(),
            truncated: false,
        };
        self.crumb_menu = Some(CrumbMenu {
            root: String::new(),
            directory: String::new(),
            position,
            load: MenuLoad::Ready(entries),
        });
    }

    pub fn set_thread(&mut self, thread: Option<String>, cx: &mut Context<'_, Self>) {
        self.thread = thread;
        self.reset_preview(cx);
    }

    pub fn is_showing(&self, thread: &str, path: &str) -> bool {
        self.showing_preview
            && self.thread.as_deref() == Some(thread)
            && matches!(&self.preview,PreviewState::Loaded{path:current,..} if current==path)
    }

    pub fn definition_error(&mut self, message: String, cx: &mut Context<'_, Self>) {
        self.range_error = Some(message);
        cx.notify();
    }

    pub fn reset_preview(&mut self, cx: &mut Context<'_, Self>) {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let previous = std::mem::replace(&mut self.preview, PreviewState::Empty);
        release_preview_image(previous, cx);
        self.mermaid = None;
        self.recent_text.clear();
        self.pending_path = None;
        self.editor = None;
        self.definition_file = None;
        self.php_preparation = None;
        self.definition_lookup = None;
        self.definition_press = None;
        self.definition_handled_on_down = false;
        self.suppress_right_click_definition = false;
        self.last_hover_offset = None;
        self.last_hover_position = None;
        self.last_editor_scroll = Point::default();
        self.editor_subscription = None;
        self.highlight = None;
        self.reveal = None;
        self.range_error = None;
        cx.notify();
    }

    pub fn cancel_reveal(&mut self) {
        self.reveal = None;
        self.definition_lookup = None;
        self.definition_press = None;
        self.definition_handled_on_down = false;
        self.suppress_right_click_definition = false;
        self.last_hover_offset = None;
        self.last_hover_position = None;
        self.definition_file = None;
    }

    /// Sets how Markdown previews are drawn.
    pub fn set_markdown_renderer(&mut self, renderer: MarkdownRenderer) {
        self.markdown = Some(renderer);
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        if self.tokens != tokens {
            self.mermaid = None;
        }
        self.tokens = tokens;
        cx.notify();
    }

    /// Searches the workspace for the query on the server after a short pause
    /// (`useProjectPathSearch`: 120 ms debounce, 256 characters, 200 matches).
    fn schedule_search(&mut self, cx: &mut Context<'_, Self>) {
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        let query: String = self.tree.query().trim().chars().take(256).collect();
        self.search_error = None;
        if query.is_empty() {
            self.tree.clear_search();
            self.search_pending = false;
            return;
        }
        let (Some(conn), Some(cwd)) = (self.connection.clone(), self.workspace_root.clone()) else {
            self.search_pending = false;
            return;
        };
        self.search_pending = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(120))
                .await;
            let current = this
                .update(cx, |panel, _| panel.search_generation == generation)
                .unwrap_or(false);
            if !current {
                return;
            }
            let payload = ProjectSearchEntriesInput {
                cwd,
                query,
                limit: 200,
                kind: None,
                image_only: None,
            };
            let res = conn
                .call::<search_entries::Payload, search_entries::Success>(
                    "projects.searchEntries",
                    &payload,
                )
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.search_generation != generation {
                    return;
                }
                panel.search_pending = false;
                match res {
                    Ok(result) => {
                        panel.tree.set_search_results(&result.entries);
                    }
                    Err(err) => {
                        panel.tree.clear_search();
                        panel.search_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Shows the Copy button's check for 1.2 seconds (`useCopyToClipboard`'s `timeout`).
    fn show_copied(&mut self, cx: &mut Context<'_, Self>) {
        self.copied = true;
        self._copied_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1_200))
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.copied = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Why the tree has nothing to list yet, if so. Files shows on every thread, so the only
    /// reasons are no thread, a thread whose folder the server has not named yet, and a folder
    /// whose server is not connected yet.
    fn unavailable_status(&self) -> Option<&'static str> {
        if self.workspace_root.is_none() {
            return Some(if self.thread.is_some() {
                NO_FOLDER_YET
            } else {
                NO_THREAD
            });
        }
        // A listed folder, a load under way and a load that failed each say more.
        let waiting = self.connection.is_none()
            && !self.tree.has_loaded("")
            && !self.tree.is_root_loading()
            && self.tree_error.is_none();
        waiting.then_some(CONNECTING)
    }

    /// The project's name for the root crumb: the workspace folder's name.
    fn project_name(&self) -> String {
        self.workspace_root
            .as_deref()
            .and_then(|root| root.trim_end_matches('/').rsplit('/').next())
            .filter(|name| !name.is_empty())
            .unwrap_or("Project")
            .to_owned()
    }

    /// Shows the Files tree with `folder` expanded and selected (a folder crumb was clicked).
    pub fn reveal_folder(&mut self, folder: String, cx: &mut Context<'_, Self>) {
        self.crumb_menu = None;
        for directory in self.tree.reveal_folder(&folder) {
            self.load_directory(directory, cx);
        }
        cx.emit(FilesEvent::RevealFolder);
        cx.notify();
    }

    /// Opens the folder menu of the crumb whose folder is `root`, at `position`.
    fn open_crumb_menu(
        &mut self,
        root: String,
        position: Point<Pixels>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.crumb_menu.as_ref().is_some_and(|m| m.root == root) {
            self.crumb_menu = None;
            cx.notify();
            return;
        }
        self.crumb_menu = Some(CrumbMenu {
            root: root.clone(),
            directory: root.clone(),
            position,
            load: MenuLoad::Loading,
        });
        self.load_crumb_menu(root, cx);
    }

    /// Lists `directory` in the open crumb menu (`projects.listEntries`).
    fn load_crumb_menu(&mut self, directory: String, cx: &mut Context<'_, Self>) {
        let (Some(conn), Some(cwd)) = (self.connection.clone(), self.workspace_root.clone()) else {
            if let Some(menu) = &mut self.crumb_menu {
                menu.load = MenuLoad::Failed;
            }
            cx.notify();
            return;
        };
        if let Some(menu) = &mut self.crumb_menu {
            menu.directory = directory.clone();
            menu.load = MenuLoad::Loading;
        }
        self.menu_generation = self.menu_generation.wrapping_add(1);
        let generation = self.menu_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let payload = ProjectListEntriesInput {
                cwd,
                directory_path: Some(directory.clone()),
            };
            let res = conn
                .call::<list_entries::Payload, list_entries::Success>(
                    "projects.listEntries",
                    &payload,
                )
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.menu_generation != generation {
                    return;
                }
                if let Some(menu) = &mut panel.crumb_menu {
                    menu.load = match res {
                        Ok(result) => MenuLoad::Ready(result.entries),
                        Err(_) => MenuLoad::Failed,
                    };
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_files(&mut self, cx: &mut Context<'_, Self>) {
        if self.workspace_root.is_none() {
            return;
        }
        let expanded = self.tree.expanded_directories();
        if !self.tree.query().trim().is_empty() {
            self.schedule_search(cx);
        }
        self.load_directory(String::new(), cx);
        for dir in expanded {
            self.load_directory(dir, cx);
        }
        if let PreviewState::Loaded { path, .. } = &self.preview {
            let path = path.clone();
            self.open_file(path, cx);
        }
    }

    fn toggle_expand_all(&mut self, cx: &mut Context<'_, Self>) {
        if self.tree.all_directories_expanded() {
            self.tree.collapse_all_directories();
            cx.notify();
        } else {
            let to_load = self.tree.expand_all_directories();
            for dir in to_load {
                self.load_directory(dir, cx);
            }
            cx.notify();
        }
    }

    fn load_directory(&mut self, directory: String, cx: &mut Context<'_, Self>) {
        let (Some(conn), Some(cwd)) = (self.connection.clone(), self.workspace_root.clone()) else {
            return;
        };
        let generation = self.context_generation;
        self.tree.mark_loading(&directory);
        if directory.is_empty() {
            self.tree_error = None;
        }
        cx.notify();

        let dir_for_req = directory.clone();
        cx.spawn(async move |this, cx| {
            let payload = ProjectListEntriesInput {
                cwd,
                directory_path: Some(dir_for_req),
            };
            let res = conn
                .call::<list_entries::Payload, list_entries::Success>(
                    "projects.listEntries",
                    &payload,
                )
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.context_generation != generation {
                    return;
                }
                match res {
                    Ok(result) => {
                        panel.tree.set_directory_entries(&directory, result.entries);
                        if directory.is_empty() {
                            panel.tree_error = None;
                        }
                    }
                    Err(err) => {
                        panel.tree.clear_loading(&directory);
                        if directory.is_empty() {
                            panel.tree_error = Some(err.to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Draws the Files tree.
    pub fn show_tree(&mut self, cx: &mut Context<'_, Self>) {
        self.showing_preview = false;
        self.mermaid = None;
        self.definition_press = None;
        self.definition_handled_on_down = false;
        self.suppress_right_click_definition = false;
        self.clear_hover_cursor(cx);
        self.definition_lookup = None;
        cx.notify();
    }

    /// Draws the file tab for `path`, which may end in `:line` or `:line:column`: the line is
    /// scrolled to the middle and flashes (`revealLine`).
    pub fn show_preview_at(&mut self, path: String, cx: &mut Context<'_, Self>) {
        let (file, line) = file_path::split_line_suffix(&path);
        let (file, line) = (file.to_owned(), line);
        self.pending_reveal = line;
        let already_loaded =
            matches!(&self.preview, PreviewState::Loaded { path, .. } if *path == file);
        self.show_preview(file, cx);
        if already_loaded {
            self.apply_pending_reveal(cx);
        }
    }

    /// Reveals `line` of the open file, now or when it has loaded (a chat link to `a.rs:42`).
    pub fn reveal_line(&mut self, line: usize, cx: &mut Context<'_, Self>) {
        self.pending_reveal = Some(line);
        self.apply_pending_reveal(cx);
    }

    /// Scrolls the pending line to the middle of the preview and flashes it for a moment.
    fn apply_pending_reveal(&mut self, cx: &mut Context<'_, Self>) {
        if self.held_file().is_some() {
            return;
        }
        let PreviewState::Loaded { raw_contents, .. } = &self.preview else {
            return;
        };
        let line_count = raw_contents.lines().count().max(1);
        let Some(line) = self.pending_reveal.take() else {
            return;
        };
        let line = line.clamp(1, line_count);
        let viewport = f32::from(self.preview_scroll.bounds().size.height);
        let top = PREVIEW_TOP_PAD_PX + (line - 1) as f32 * UI_LINE_HEIGHT_PX;
        let offset = (top - (viewport - UI_LINE_HEIGHT_PX) / 2.0).max(0.0);
        self.preview_scroll
            .set_offset(gpui_kit::point(px(0.0), px(-offset)));
        self.revealed_line = Some(line);
        self._reveal_flash = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(1_600))
                .await;
            let _ = this.update(cx, |panel, cx| {
                panel.revealed_line = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Draws the file tab for `path`, loading it unless it is already shown.
    pub fn show_preview(&mut self, path: String, cx: &mut Context<'_, Self>) {
        let was_visible = self.showing_preview;
        self.showing_preview = true;
        let needs_read =
            self.pending_path.as_deref().or_else(|| self.preview.path()) != Some(path.as_str());
        if !was_visible && self.preview.path() != Some(&path) && self.preview.has_content() {
            self.present(PreviewState::Loading(path.clone()), cx);
            self.loading_hint = true;
        }
        if needs_read {
            self.open_file(path, cx);
        } else {
            cx.notify();
        }
    }

    pub fn held_file(&self) -> Option<&str> {
        let requested = self.pending_path.as_deref()?;
        self.preview
            .path()
            .filter(|shown| self.preview.has_content() && *shown != requested)
    }

    #[cfg(feature = "automation")]
    pub fn spike_files_state(&self, window: &Window, cx: &App) -> serde_json::Value {
        use gpui_kit::Focusable as _;
        let path = match &self.preview {
            PreviewState::Loaded { path, .. } => Some(path),
            _ => None,
        };
        let ready = self.editor.is_some();
        let focused = self
            .editor
            .as_ref()
            .is_some_and(|e| e.read(cx).focus_handle(cx).is_focused(window));
        let hover_ready = self
            .definition_lookup
            .as_ref()
            .is_some_and(navigation::Lookup::has_target);
        serde_json::json!({"path":path,"ready":ready,"focused":focused,"selected":self.selected_source(cx),"thread":self.thread,"pendingPath":self.pending_path,"previewPath":self.preview.path(),"hoverReady":hover_ready})
    }
    fn has_selection(&self, cx: &App) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| !editor.read(cx).selected_range().is_empty())
    }

    pub fn selected_source(&self, cx: &App) -> Option<SourceSelection> {
        let PreviewState::Loaded { path, .. } = &self.preview else {
            return None;
        };
        let editor = self.editor.as_ref()?.read(cx);
        let range = editor.selected_range();
        if range.is_empty() {
            return None;
        }
        let text = editor.value();
        Some(SourceSelection {
            path: path.clone(),
            lines: SourceLines::from_selection(&text, range.clone())?,
            text: text.get(range)?.to_owned(),
        })
    }

    pub fn reveal_lines(
        &mut self,
        path: String,
        lines: SourceLines,
        excerpt: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        let (done, receiver) = tokio::sync::oneshot::channel();
        let reading = self.pending_path.as_deref() == Some(&path);
        let displayed =
            matches!(&self.preview, PreviewState::Loaded {path: current, ..} if current == &path);
        if !reading && (self.pending_path.is_some() || excerpt.is_some() || !displayed) {
            self.open_file(path, cx);
        }
        if let PreviewState::Error { message, .. } = &self.preview {
            let _ = done.send(Err(message.clone()));
        } else {
            self.reveal = Some(PendingReveal {
                lines,
                excerpt,
                done,
            });
        }
        receiver
    }

    fn remember_text(&mut self, preview: PreviewState) {
        if let PreviewState::Loaded {
            path, raw_contents, ..
        } = &preview
            && raw_contents.len() <= 512 * 1024
        {
            self.recent_text.retain(
                |p| !matches!(p, PreviewState::Loaded { path: other, .. } if other == path),
            );
            self.recent_text.push_front(preview);
            self.recent_text.truncate(8);
        }
    }

    pub fn release_closed_file(&mut self, path: &str, cx: &mut Context<'_, Self>) {
        if self.held_file() == Some(path)
            && let Some(pending) = self.pending_path.clone()
        {
            self.present(PreviewState::Loading(pending), cx);
            self.loading_hint = true;
        }
    }

    /// Re-reads the saved view choices; without a settings file the in-memory ones stay.
    fn reload_prefs(&mut self) {
        if let Some(path) = &self.prefs_path {
            self.prefs = view_prefs::ViewPrefs::load(Some(path));
        }
    }

    fn present(&mut self, next: PreviewState, cx: &mut Context<'_, Self>) {
        let switched = self.preview.path() != next.path();
        let unchanged = matches!((&self.preview, &next),
            (PreviewState::Loaded {raw_contents: a, truncated: ta, ..}, PreviewState::Loaded {raw_contents: b, truncated: tb, ..})
            if !switched && a == b && ta == tb);
        if !unchanged {
            self.mermaid = None;
            self.editor = None;
            self.editor_subscription = None;
            self.definition_lookup = None;
            self.definition_press = None;
            self.definition_handled_on_down = false;
            self.suppress_right_click_definition = false;
            self.last_hover_offset = None;
            self.last_hover_position = None;
            self.last_editor_scroll = Point::default();
            if let Some(highlight) = self.highlight.take() {
                highlight.dispose(cx);
            }
            self.revealed_line = None;
            self._reveal_flash = None;
        }
        if switched {
            self.recent_text.retain(|entry| entry.path() != next.path());
            // Another Files panel may have changed the saved choices since this one read them.
            self.reload_prefs();
            self.render_preview = next.path().is_some_and(|path| {
                let kind = file_kind::preview_kind(path);
                match kind {
                    PreviewKind::Markdown => self.prefs.markdown_preview,
                    PreviewKind::Mermaid => self.prefs.mermaid_preview,
                    _ => kind.rendered_by_default(),
                }
            });
            self.crumb_menu = None;
        }
        let previous = std::mem::replace(&mut self.preview, next);
        if switched {
            cx.emit(FilesEvent::DisplayedFileChanged);
        }
        if let PreviewState::Image { .. } = previous {
            release_preview_image(previous, cx);
        } else if switched {
            self.remember_text(previous);
        }
        cx.notify();
    }

    fn open_file(&mut self, path: String, cx: &mut Context<'_, Self>) {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        let generation = self.preview_generation;
        self.pending_path = None;
        self.definition_lookup = None;
        self.definition_press = None;
        self.definition_handled_on_down = false;
        self.suppress_right_click_definition = false;
        self.last_hover_offset = None;
        self.last_hover_position = None;
        self.reveal = None;
        self.range_error = None;
        // A file outside the workspace (a link to `/abs/file` or `~/file`) has no row in the
        // workspace tree, so only its preview opens.
        let host_path = path.starts_with('/') || path.starts_with("~/");
        if !host_path && let Some(parent) = std::path::Path::new(&path).parent() {
            for dir in parent
                .ancestors()
                .filter_map(|p| p.to_str())
                .filter(|p| !p.is_empty())
            {
                if self.tree.expand(dir) {
                    self.load_directory(dir.to_owned(), cx);
                }
            }
        }
        self.tree.select((!host_path).then(|| path.clone()));
        let (Some(conn), Some(cwd)) = (self.connection.clone(), self.workspace_root.clone()) else {
            self.present(
                PreviewState::Error {
                    path,
                    message: "Not connected to server.".into(),
                },
                cx,
            );
            return;
        };
        if self.php_preparation.is_none()
            && path.ends_with(".php")
            && !path.ends_with(".blade.php")
            && let Some(thread) = self.thread.clone()
        {
            let conn = conn.clone();
            let doc = conn_contract::source::PreparePhpNavigation {
                thread_id: thread,
                path: path.clone(),
            };
            self.php_preparation = Some(cx.spawn(async move |this, cx| {
                if conn.prepare_php_navigation(doc).await.is_err() {
                    let _ = this.update(cx, |panel, _| panel.php_preparation = None);
                }
            }));
        }
        let kind = file_kind::preview_kind(&path);
        if kind == PreviewKind::Pdf {
            self.present(PreviewState::Document { path }, cx);
            return;
        }
        if let Some(file) = self.definition_file.take()
            && file.relative_path == path
        {
            self.present(
                PreviewState::Loaded {
                    path,
                    raw_contents: file.contents,
                    truncated: file.truncated,
                },
                cx,
            );
            self.apply_pending_reveal(cx);
            return;
        }
        self.pending_path = Some(path.clone());
        if let Some(index) = self
            .recent_text
            .iter()
            .position(|p| p.path() == Some(&path))
            && let Some(cached) = self.recent_text.remove(index)
        {
            self.present(cached, cx);
        } else if !self.preview.has_content() {
            self.present(PreviewState::Loading(path.clone()), cx);
            self.loading_hint = false;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                let _ = this.update(cx, |panel, cx| {
                    if panel.preview_generation == generation
                        && matches!(panel.preview, PreviewState::Loading(_))
                    {
                        panel.loading_hint = true;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        if let PreviewKind::Image(mime) = kind {
            self.load_image(conn, path, mime, generation, cx);
            return;
        }
        let rel_path = path.clone();
        cx.spawn(async move |this, cx| {
            let payload = ProjectReadFileInput {
                cwd,
                relative_path: rel_path,
                allow_missing: None,
            };
            let res = conn
                .call::<read_file::Payload, read_file::Success>("projects.readFile", &payload)
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.preview_generation != generation {
                    return;
                }
                panel.pending_path = None;
                match res {
                    Ok(result) if result.exists == Some(false) => {
                        if let Some(reveal) = panel.reveal.take() {
                            let _ = reveal.done.send(Err(FILE_NOT_FOUND.to_owned()));
                        }
                        panel.present(
                            PreviewState::Error {
                                path,
                                message: FILE_NOT_FOUND.to_owned(),
                            },
                            cx,
                        );
                    }
                    Ok(result) => {
                        panel.present(
                            PreviewState::Loaded {
                                path,
                                raw_contents: result.contents,
                                truncated: result.truncated,
                            },
                            cx,
                        );
                        panel.apply_pending_reveal(cx);
                    }
                    Err(err) => {
                        if let Some(reveal) = panel.reveal.take() {
                            let _ = reveal.done.send(Err(err.to_string()));
                        }
                        panel.present(
                            PreviewState::Error {
                                path,
                                message: err.to_string(),
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Downloads an image through a signed asset address and shows it (`PreviewImage`).
    fn load_image(
        &mut self,
        conn: Connection,
        path: String,
        mime: &'static str,
        generation: u64,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(thread_id) = self.thread_id.clone() else {
            self.pending_path = None;
            self.present(
                PreviewState::Error {
                    path,
                    message: "Open a thread to preview images.".to_owned(),
                },
                cx,
            );
            return;
        };
        let svg_renderer = cx.svg_renderer();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let res = conn.fetch_workspace_file_bytes(&thread_id, &path).await;
            // GPUI's own decoder, off the UI thread, so GIFs still animate and SVGs draw as before.
            let decoded = match res {
                Ok(bytes) => match image_format(mime) {
                    Some(format) => executor
                        .spawn(async move { decode_preview_image(format, bytes, svg_renderer) })
                        .await
                        .ok_or_else(|| "This image could not be decoded.".to_owned()),
                    None => Err("This image type cannot be shown.".to_owned()),
                },
                Err(err) => Err(err.to_string()),
            };
            let _ = this.update(cx, |panel, cx| {
                if panel.preview_generation != generation {
                    if let Ok(image) = decoded {
                        release_preview_image(PreviewState::Image { path, image }, cx);
                    }
                    return;
                }
                panel.pending_path = None;
                let preview = match decoded {
                    Ok(image) => PreviewState::Image { path, image },
                    Err(message) => PreviewState::Error { path, message },
                };
                panel.present(preview, cx);
            });
        })
        .detach();
    }

    /// Asks the Browser panel to show the open file (`openFileInPreview`): the server signs an
    /// address for it, and Chromium renders the page or the PDF.
    fn open_in_browser(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(conn), Some(thread_id)) = (self.connection.clone(), self.thread_id.clone())
        else {
            return;
        };
        let path = match &self.preview {
            PreviewState::Loaded { path, .. } | PreviewState::Document { path } => path.clone(),
            _ => return,
        };
        cx.spawn(async move |this, cx| {
            if let Ok(url) = conn.workspace_file_url(&thread_id, &path).await {
                let _ = this.update(cx, |_, cx| {
                    cx.emit(FilesEvent::OpenInBrowser(url.to_string()));
                });
            }
        })
        .detach();
    }

    /// A round preview toolbar button; a pressed toggle brightens its glyph.
    fn toolbar_button(
        &self,
        id: &'static str,
        ax_id: &'static str,
        label: &str,
        icon: &'static str,
        pressed: bool,
        on_press: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        self.untitled_toolbar_button(id, ax_id, label, icon, pressed, on_press)
            .conn_tooltip(label.to_owned(), &self.tokens)
    }

    /// [`Self::toolbar_button`] without its tooltip, for a button whose tooltip says more than
    /// its label.
    fn untitled_toolbar_button(
        &self,
        id: &'static str,
        ax_id: &'static str,
        label: &str,
        icon: &'static str,
        pressed: bool,
        on_press: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let color = if pressed {
            to_hsla(self.tokens.foreground)
        } else {
            to_hsla(self.tokens.muted_foreground)
        };
        div()
            .id(id)
            .a11y_button(ax_id, label.to_owned())
            .size(px(TOOLBAR_BTN_SIZE_PX))
            .rounded(px(9999.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, on_press)
            .child(superhero_icon(icon, 14.0, color))
    }

    /// The explorer's search toolbar. `beside_file` is the narrow column next to an open file,
    /// whose toolbar has no divider under it.
    fn render_tree_toolbar(
        &self,
        beside_file: bool,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let field_bg = to_hsla(self.tokens.shell_field);
        let control_bg = to_hsla(self.tokens.shell_control);
        let control_border = to_hsla(self.tokens.shell_divider_header);
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let muted = to_hsla(self.tokens.muted_foreground);

        // `RefreshIcon refreshing={isPending}`: the refresh glyph spins while files load.
        let refreshing = self.tree.is_loading() || self.search_pending;
        let refresh_icon = superhero_icon("superhero/refresh.svg", 14.0, muted);
        let refresh_icon = if refreshing {
            refresh_icon
                .with_animation(
                    "files-refresh-spin",
                    Animation::new(std::time::Duration::from_secs(1)).repeat(),
                    |icon, delta| {
                        icon.with_transformation(Transformation::rotate(percentage(delta)))
                    },
                )
                .into_any_element()
        } else {
            refresh_icon.into_any_element()
        };
        let all_expanded = self.tree.all_directories_expanded();
        let has_dirs = self.tree.has_directories();
        let expand_icon = if all_expanded {
            "superhero/chevrons-down-up.svg"
        } else {
            "superhero/chevrons-up-down.svg"
        };

        // Explorer toolbar sits directly over the 256px tree column so the soft search field
        // starts 8px from the panel edge and its search icon aligns at 16px with the tree icons.
        let mut explorer_actions = h_flex()
            .flex_shrink_0()
            .h(px(TOOLBAR_HEIGHT_PX))
            .px(px(TOOLBAR_INNER_PAD_PX))
            .gap(px(2.0))
            .items_center()
            .rounded(px(9999.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border)
            .child(
                div()
                    .id("files-refresh-btn")
                    .a11y_button("panel.files.refresh", "Refresh workspace files")
                    .size(px(TOOLBAR_BTN_SIZE_PX))
                    .rounded(px(9999.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .conn_tooltip(
                        if refreshing {
                            "Refreshing\u{2026}"
                        } else {
                            "Refresh files"
                        },
                        &self.tokens,
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.refresh_files(cx)),
                    )
                    .child(refresh_icon),
            );

        if has_dirs {
            explorer_actions = explorer_actions.child(
                div()
                    .id("files-toggle-expand-btn")
                    .a11y_button(
                        "panel.files.toggle-expand",
                        if all_expanded {
                            "Collapse all folders"
                        } else {
                            "Expand all folders"
                        },
                    )
                    .conn_tooltip(
                        if all_expanded {
                            "Collapse all folders"
                        } else {
                            "Expand all folders"
                        },
                        &self.tokens,
                    )
                    .size(px(TOOLBAR_BTN_SIZE_PX))
                    .rounded(px(9999.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| this.toggle_expand_all(cx)),
                    )
                    .child(superhero_icon(expand_icon, 14.0, muted)),
            );
        }

        conn_ui::chrome::toolbar_row(&self.tokens)
            .p(px(TOOLBAR_PAD_PX))
            .when(beside_file, |row| row.border_b_0())
            .child(
                // Soft search field (`InputGroup variant="soft"`): h-8, pill radius, --shell-field fill.
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h(px(TOOLBAR_HEIGHT_PX))
                    .rounded(px(9999.0))
                    .bg(field_bg)
                    .border_1()
                    .border_color(control_border)
                    .px(px(9.0))
                    .gap(px(TREE_LABEL_GAP_PX))
                    .items_center()
                    // `FileSearchField`: Escape clears the search and leaves the field.
                    .on_key_down(
                        cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                            if event.keystroke.key == "escape" {
                                this.search_input
                                    .update(cx, |input, cx| input.set_value("", window, cx));
                                window.blur(cx);
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .child(superhero_icon("superhero/search.svg", 14.0, muted))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.search_input)
                                .appearance(false)
                                .pl_0()
                                .text_size(px(UI_TEXT_PX)),
                        ),
                    ),
            )
            .child(explorer_actions)
    }

    fn render_preview_subheader(
        &self,
        navigator: Entity<navigator::Navigator>,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let control_border = to_hsla(self.tokens.shell_divider_header);
        let mut row = conn_ui::chrome::toolbar_row(&self.tokens).p(px(TOOLBAR_PAD_PX));
        if let Some(path) = self.preview.path() {
            // The path sits straight on the panel: no back button and no pill, a 4px inset.
            row = row
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .h(px(TOOLBAR_HEIGHT_PX))
                        .items_center()
                        .px(px(PATH_INSET_PX))
                        .child(self.render_breadcrumbs(path, fg, muted, cx)),
                )
                .children(self.render_crumb_menu(path, cx))
                .children(self.render_preview_actions(cx));
        }
        if self.workspace_root.is_some() {
            let open = navigator.read(cx).open;
            let label = if open {
                "Hide file explorer"
            } else {
                "Show file explorer"
            };
            row = row.child(
                conn_ui::chrome::icon_button(
                    "files-toggle-navigator",
                    "superhero/file-tree.svg",
                    &self.tokens,
                    false,
                    cx.listener(move |_, _, _, cx| {
                        navigator.update(cx, |state, _| state.toggle());
                        cx.notify();
                    }),
                )
                .a11y_button("panel.files.toggle-navigator", label)
                .test_support()
                .aria_expanded(open)
                .tab_index(0)
                .conn_tooltip(label, &self.tokens)
                .size(px(TOOLBAR_HEIGHT_PX))
                .flex_shrink_0()
                .border_1()
                .border_color(control_border)
                .bg(to_hsla(self.tokens.shell_control)),
            );
        }
        row
    }

    fn render_preview_actions(&self, cx: &mut Context<'_, Self>) -> Option<impl IntoElement> {
        let path = self.preview.path()?;
        let control_bg = to_hsla(self.tokens.shell_card).blend(to_hsla(self.tokens.shell_control));
        let control_border = to_hsla(self.tokens.shell_divider_header);
        let kind = file_kind::preview_kind(path);
        let loaded = matches!(self.preview, PreviewState::Loaded { .. });
        let document = matches!(self.preview, PreviewState::Document { .. });
        let mut group = h_flex()
            .flex_shrink_0()
            .h(px(TOOLBAR_HEIGHT_PX))
            .px(px(TOOLBAR_INNER_PAD_PX))
            .gap(px(2.0))
            .items_center()
            .rounded(px(9999.0))
            .bg(control_bg)
            .border_1()
            .border_color(control_border);
        let mut buttons = 0;
        if kind.opens_in_browser() && (loaded || document) {
            group = group.child(self.toolbar_button(
                "files-preview-browser-btn",
                "panel.files.preview-browser",
                "Open file in browser",
                "superhero/globe.svg",
                false,
                cx.listener(|this, _, _, cx| this.open_in_browser(cx)),
            ));
            buttons += 1;
        }
        if self.has_selection(cx) {
            group = group.child(self.toolbar_button(
                "files-preview-attach-btn",
                "panel.files.attach",
                "Add selection",
                "superhero/attach.svg",
                false,
                cx.listener(|panel, _, _, cx| {
                    if let Some(source) = panel.selected_source(cx) {
                        cx.emit(FilesEvent::Attach(source));
                    }
                }),
            ));
            buttons += 1;
        }
        (buttons > 0).then_some(group)
    }

    /// The file tree. `beside_file` is the explorer column next to an open file: no top padding,
    /// since its toolbar has no divider.
    fn render_tree_column(
        &self,
        beside_file: bool,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let muted = to_hsla(self.tokens.muted_foreground);
        let fg = to_hsla(self.tokens.foreground);
        // Pierre tree theme (`pierre-tree-theme.ts`):
        // --trees-hover-bg-override: var(--shell-highlight)
        // --trees-selected-bg-override: color-mix(in srgb, var(--foreground) 11%, transparent)
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let selected_bg = to_hsla(self.tokens.foreground.with_alpha(0.11));

        let mut col = v_flex()
            .id("files-tree-scroll")
            .test_support()
            .a11y_group("panel.files.tree", "File tree")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .px(px(8.0))
            .pb(px(8.0))
            .pt(px(if beside_file { 0.0 } else { 8.0 }));

        // Status lines sit where a top-level row's name sits.
        if let Some(status) = self.unavailable_status() {
            return col.child(tree_status(status, muted));
        }
        if self.tree.is_root_loading() && !self.tree.has_loaded("") {
            return col.child(tree_status("Loading files\u{2026}", muted));
        }
        if let Some(err) = self.tree_error.as_ref().or(self.search_error.as_ref()) {
            // Click to retry.
            return col.child(
                tree_status_row()
                    .id("files-tree-error")
                    .test_support()
                    .a11y_button("panel.files.retry", "Retry loading files")
                    .cursor_pointer()
                    .text_color(to_hsla(self.tokens.destructive_foreground))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_files(cx)))
                    .child(format!("{err} Click to retry.")),
            );
        }

        let rows = self.tree.visible_rows();
        if rows.is_empty() {
            return col.child(if self.tree.query().trim().is_empty() {
                tree_status("This folder is empty.", muted).into_any_element()
            } else if self.search_pending {
                tree_status("Loading files\u{2026}", muted).into_any_element()
            } else {
                tree_status("No matching files.", muted).into_any_element()
            });
        }
        let selected = self.tree.selected();
        for row in rows {
            let is_dir = row.kind == ProjectEntryKind::Directory;
            let is_selected = selected == Some(row.path.as_str());
            let indent_px = 8.0 + (row.depth as f32) * 19.0;
            let row_path = row.path.clone();
            let text_color = if row.ignored && !is_selected {
                muted
            } else {
                fg
            };
            // A solid Pierre folder (closed or open) fills the icon slot; there is no arrow.
            let icon = if is_dir {
                file_icons::folder_icon(row.expanded, self.tokens.appearance)
            } else {
                file_icons::file_icon(&row.name, self.tokens.appearance)
            };

            let item = h_flex()
                .id(SharedString::from(format!("tree-row-{}", row.path)))
                .test_support()
                .a11y_button(format!("panel.files.row.{}", row.path), row.name.clone())
                .h(px(TREE_ROW_HEIGHT_PX))
                .flex_shrink_0()
                .pl(px(indent_px))
                .pr(px(8.0))
                .gap(px(TREE_LABEL_GAP_PX))
                .items_center()
                .rounded(px(TREE_ROW_RADIUS_PX))
                .cursor_pointer()
                .when(is_selected, |el| el.bg(selected_bg))
                .when(!is_selected, |el| el.hover(move |s| s.bg(hover_bg)))
                .on_drag(
                    file_path::FileMentionDrag {
                        path: row_path.clone(),
                    },
                    {
                        let (fg, bg) = (
                            to_hsla(self.tokens.foreground),
                            to_hsla(self.tokens.shell_highlight),
                        );
                        move |drag, _, _, cx| {
                            let label = drag
                                .path
                                .rsplit('/')
                                .next()
                                .unwrap_or(&drag.path)
                                .to_owned();
                            cx.new(|_| MentionDragPreview { label, fg, bg })
                        }
                    },
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener({
                        let path = row_path.clone();
                        move |this, event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.row_menu = Some(RowMenu {
                                path: path.clone(),
                                position: event.position,
                            });
                            cx.notify();
                        }
                    }),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            if this.tree.toggle_directory(&row_path) {
                                this.load_directory(row_path.clone(), cx);
                            } else {
                                cx.notify();
                            }
                        } else {
                            this.tree.select(Some(row_path.clone()));
                            cx.emit(FilesEvent::OpenFile(row_path.clone()));
                            cx.notify();
                        }
                    }),
                )
                .child(
                    div()
                        .w(px(16.0))
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .child(file_icons::icon_img(icon.asset, 16.0)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .line_height(px(UI_LINE_HEIGHT_PX))
                        .text_color(text_color)
                        .child(row.name),
                );
            col = col.child(item);
        }

        col
    }

    /// A floating pill of round icon buttons, like the Terminal's action group.
    fn control_group(&self, id: &'static str) -> gpui_kit::Stateful<gpui_kit::Div> {
        h_flex()
            .id(id)
            .flex_none()
            .h(px(TOOLBAR_HEIGHT_PX))
            .px(px(TOOLBAR_INNER_PAD_PX))
            .gap(px(2.0))
            .items_center()
            .rounded(px(9999.0))
            .bg(to_hsla(self.tokens.shell_control))
            .border_1()
            .border_color(to_hsla(self.tokens.shell_divider_header))
    }

    /// The file's floating controls, over the editor's top edge like the Terminal's action
    /// group (`absolute right-2 top-2`): they take no row, so line 1 starts at the same height
    /// as in any file. The action group sits in the top-right corner with round icon-only
    /// buttons: the rendered view (Markdown preview, table), word wrap, copy, and an ellipsis
    /// with the other file actions. A drawn Mermaid chart adds its title in the top-left corner
    /// and its zoom group beside the action group.
    fn render_file_controls(&self, cx: &mut Context<'_, Self>) -> Option<impl IntoElement> {
        let loaded = matches!(self.preview, PreviewState::Loaded { .. });
        let document = matches!(self.preview, PreviewState::Document { .. });
        let path = self.preview.path().filter(|_| loaded || document)?;
        let kind = file_kind::preview_kind(path);
        let rendered = kind.has_rendered_view() && self.render_preview;
        let diagram = self
            .mermaid
            .as_ref()
            .filter(|_| rendered && kind == PreviewKind::Mermaid)
            .filter(|view| view.zoom.is_some());
        let mut group = self.control_group("files-file-controls");
        // A file without a path from the project root takes no annotations.
        if diagram.is_some() && self.diagram_file().is_some() {
            group = group
                .relative()
                .child(self.render_diagram_annotations_button(cx))
                .children(self.render_diagram_annotations_popover(cx));
        }
        if loaded {
            let switch = match kind {
                PreviewKind::Markdown if !self.render_preview => {
                    Some(("superhero/show.svg", "Preview Markdown"))
                }
                PreviewKind::Mermaid if !self.render_preview => {
                    Some(("superhero/show.svg", "Preview Mermaid"))
                }
                PreviewKind::Delimited { .. } if !self.render_preview => {
                    Some(("superhero/table.svg", "Show table"))
                }
                kind if kind.has_rendered_view() => Some(("superhero/code.svg", "Show source")),
                _ => None,
            };
            if let Some((icon, label)) = switch {
                group = group.child(
                    self.toolbar_button(
                        "files.preview-render",
                        "panel.files.preview-render",
                        label,
                        icon,
                        self.render_preview,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.render_preview = !this.render_preview;
                            let preference = match kind {
                                PreviewKind::Markdown => Some(&mut this.prefs.markdown_preview),
                                PreviewKind::Mermaid => {
                                    this.mermaid = None;
                                    Some(&mut this.prefs.mermaid_preview)
                                }
                                _ => None,
                            };
                            if let Some(preference) = preference {
                                *preference = this.render_preview;
                                this.prefs.save(this.prefs_path.as_deref());
                            }
                            cx.notify();
                        }),
                    )
                    .test_support(),
                );
            }
            if !rendered {
                group = group.child(
                    self.toolbar_button(
                        "files-preview-wrap-btn",
                        "panel.files.preview-wrap",
                        if self.prefs.word_wrap {
                            "Disable word wrap"
                        } else {
                            "Enable word wrap"
                        },
                        "superhero/wrap-lines.svg",
                        self.prefs.word_wrap,
                        cx.listener(|this, _, window, cx| {
                            cx.stop_propagation();
                            this.set_word_wrap(!this.prefs.word_wrap, window, cx);
                        }),
                    )
                    .test_support(),
                );
            }
            group = group.child(
                self.toolbar_button(
                    "files-preview-copy-btn",
                    "panel.files.preview-copy",
                    if self.copied {
                        "Copied"
                    } else {
                        "Copy contents"
                    },
                    if self.copied {
                        "superhero/check.svg"
                    } else {
                        "superhero/copy.svg"
                    },
                    self.copied,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let PreviewState::Loaded { raw_contents, .. } = &this.preview {
                            cx.write_to_clipboard(ClipboardItem::new_string(raw_contents.clone()));
                            this.show_copied(cx);
                        }
                    }),
                )
                .test_support(),
            );
        }
        let menu_path = path.to_owned();
        group = group.child(
            self.toolbar_button(
                "files-preview-more-btn",
                "panel.files.preview-more",
                "More actions",
                "superhero/more-horizontal.svg",
                self.row_menu.is_some(),
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.row_menu = Some(RowMenu {
                        path: menu_path.clone(),
                        position: event.position,
                    });
                    cx.notify();
                }),
            )
            .test_support(),
        );
        Some(
            h_flex()
                .absolute()
                .top(px(TOOLBAR_PAD_PX))
                .left(px(TOOLBAR_PAD_PX))
                .right(px(TOOLBAR_PAD_PX))
                .gap(px(CONTROL_GROUP_GAP_PX))
                .items_center()
                .children(
                    diagram
                        .filter(|view| view.fit.dropped.get() < 3)
                        .map(|view| self.render_mermaid_title(view)),
                )
                .child(match diagram {
                    // Measures the space left beside the title.
                    Some(view) => {
                        let (fit, panel) = (view.fit.clone(), cx.entity().downgrade());
                        let measure = move |bounds: gpui_kit::Bounds<Pixels>,
                                            _: &mut Window,
                                            cx: &mut App| {
                            if fit.measure(bounds.size.width) {
                                let _ = panel.update(cx, |_, cx| cx.notify());
                            }
                        };
                        canvas(measure, |_, (), _, _| {})
                            .flex_1()
                            .into_any_element()
                    }
                    None => div().flex_1().into_any_element(),
                })
                .children(
                    diagram
                        .filter(|view| view.fit.dropped.get() < 4)
                        .and_then(|view| Some(self.render_mermaid_zoom(&view.fit, view.zoom?, cx))),
                )
                // Over a chart, clicks between the buttons stay off it too.
                .child(
                    group
                        .when(diagram.is_some(), |group| group.block_mouse_except_scroll())
                        .test_support(),
                ),
        )
    }

    /// The chart's title in the top-left corner, as Orbit's own header shows it: "Flow", the
    /// chart's kind and its review status. It gives way to the controls in a narrow pane.
    fn render_mermaid_title(&self, view: &MermaidView) -> impl IntoElement {
        let chart = &view.chart;
        let fit = &view.fit;
        let dropped = fit.dropped.get();
        let muted = to_hsla(self.tokens.muted_foreground);
        let badge = |text: SharedString, color: gpui_kit::Hsla| {
            div()
                .h(px(TOOLBAR_BTN_SIZE_PX))
                .px(px(8.0))
                .rounded(px(9999.0))
                .bg(color.opacity(0.12))
                .text_color(color)
                .text_size(px(12.0))
                .line_height(px(TOOLBAR_BTN_SIZE_PX))
                .truncate()
                .child(text)
        };
        let label = match chart.status {
            Some(status) => format!("Flow {}, {status}", chart.kind),
            None => format!("Flow {}", chart.kind),
        };
        h_flex()
            .id("files-mermaid-title")
            .test_support()
            // A narrow pane can shorten the title, so its tooltip names the chart in full.
            .conn_tooltip(format!("{label}. Click a step for details · ↑ ↓ move"), &self.tokens)
            .a11y_group("panel.files.mermaid-title", label)
            // Hover and clicks stay off the chart under it; scrolling still pans the chart.
            .block_mouse_except_scroll()
            .min_w_0()
            .overflow_hidden()
            .h(px(TOOLBAR_HEIGHT_PX))
            .pl(px(if dropped < 2 {
                TITLE_PAD_PX
            } else {
                TOOLBAR_INNER_PAD_PX
            }))
            .pr(px(TOOLBAR_INNER_PAD_PX))
            .gap(px(TITLE_GAP_PX))
            .items_center()
            .rounded(px(9999.0))
            .bg(to_hsla(self.tokens.shell_control))
            .border_1()
            .border_color(to_hsla(self.tokens.shell_divider_header))
            .relative()
            .child(fit.note(|fit, width| fit.title_width.set(width + px(PILL_BORDERS_PX))))
            .when(dropped < 2, |title| {
                title.child(
                    div()
                        .flex_none()
                        .relative()
                        .text_size(px(UI_TEXT_PX))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(to_hsla(self.tokens.foreground))
                        .child("Flow")
                        .child(fit.note(|fit, width| {
                            // Its gap, and the title's wider padding before it.
                            let extra = TITLE_GAP_PX + TITLE_PAD_PX - TOOLBAR_INNER_PAD_PX;
                            fit.room[1].set(width + px(extra));
                        })),
                )
            })
            .child(
                badge(chart.kind.clone().into(), muted)
                    .min_w_0()
                    .font_family(SharedString::from(conn_ui::theme::MONO_FONT)),
            )
            .children(chart.status.filter(|_| dropped == 0).map(|status| {
                let color = if status == "reviewed" {
                    self.tokens.success
                } else {
                    self.tokens.warning
                };
                badge(status.into(), to_hsla(color))
                    .id("files-mermaid-status")
                    .flex_none()
                    .relative()
                    .child(fit.note(|fit, width| fit.room[0].set(width + px(TITLE_GAP_PX))))
                    .test_support()
            }))
    }

    /// The chart's zoom group, beside the action group: zoom out, the level the page reports,
    /// zoom in and fit.
    fn render_mermaid_zoom(
        &self,
        fit: &Rc<ChromeFit>,
        zoom: u16,
        cx: &Context<'_, Self>,
    ) -> impl IntoElement {
        let button = |id, ax_id, label, tooltip, icon, command| {
            self.untitled_toolbar_button(
                id,
                ax_id,
                label,
                icon,
                false,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.mermaid_command(command, window, cx);
                }),
            )
            .conn_tooltip(tooltip, &self.tokens)
            .test_support()
        };
        self.control_group("files-mermaid-zoom")
            .a11y_group("panel.files.mermaid-zoom", "Diagram zoom")
            .block_mouse_except_scroll()
            .relative()
            .child(fit.note(|fit, width| {
                fit.room[3].set(width + px(PILL_BORDERS_PX + CONTROL_GROUP_GAP_PX))
            }))
            .child(button(
                "files-mermaid-zoom-out",
                "panel.files.mermaid-zoom-out",
                "Zoom out",
                "Zoom out (⌘−)",
                "superhero/remove.svg",
                mermaid::Command::ZoomOut,
            ))
            .child(
                div()
                    .id("files-mermaid-zoom-level")
                    .test_support()
                    .a11y(
                        gpui_kit::Role::Status,
                        "panel.files.mermaid-zoom-level",
                        format!("Zoom {zoom}%"),
                    )
                    .min_w(px(40.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(to_hsla(self.tokens.muted_foreground))
                    .child(format!("{zoom}%")),
            )
            .child(button(
                "files-mermaid-zoom-in",
                "panel.files.mermaid-zoom-in",
                "Zoom in",
                "Zoom in (⌘+)",
                "superhero/add.svg",
                mermaid::Command::ZoomIn,
            ))
            .child(button(
                "files-mermaid-fit",
                "panel.files.mermaid-fit",
                "Fit diagram",
                "Fit diagram (⌘0)",
                "superhero/fit-scan.svg",
                mermaid::Command::Fit,
            ))
            .test_support()
    }

    /// Keeps the zoom group in step with the page: pinch, scroll, keys and the group's own
    /// buttons all report the new level.
    fn on_mermaid_event(
        &mut self,
        event: &SurfaceEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let (SurfaceEvent::Message(message), Some(view)) = (event, self.mermaid.as_mut()) else {
            return;
        };
        if let Some(zoom) = mermaid::zoom_percent(message) {
            if view.zoom != Some(zoom) {
                let drawn = view.zoom.is_none();
                view.zoom = Some(zoom);
                if drawn {
                    self.on_diagram_drawn(cx);
                }
                cx.notify();
            }
            return;
        }
        self.on_diagram_annotation_message(message, window, cx);
    }

    /// Runs a zoom command in the page and focuses it, as a click in it would, so the page's
    /// own zoom shortcuts work next.
    fn mermaid_command(&self, command: mermaid::Command, window: &mut Window, cx: &mut App) {
        if let Some(view) = &self.mermaid {
            view.surface.update(cx, |surface, cx| {
                surface.run_js(command.script());
                surface.focus(window, cx);
            });
        }
    }

    /// Turns word wrap on or off for every file, now and after a restart.
    fn set_word_wrap(&mut self, wrap: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.prefs.word_wrap = wrap;
        self.prefs.save(self.prefs_path.as_deref());
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_soft_wrap(wrap, window, cx));
        }
        cx.notify();
    }

    fn render_preview_column(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let muted = to_hsla(self.tokens.muted_foreground);
        let body = v_flex().id("files-editor-host").flex_1().min_h_0().w_full();
        let container = v_flex()
            .id("files-preview-scroll")
            .a11y_group("panel.files.preview", "File preview")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.preview_scroll);

        match &self.preview {
            PreviewState::Empty => container
                .items_center()
                .justify_center()
                .child(muted_message("Select a file to preview.", muted)),
            PreviewState::Loading(_) if !self.loading_hint => container,
            PreviewState::Loading(path) => container
                .items_center()
                .justify_center()
                .child(muted_message(&format!("Loading {path}…"), muted)),
            PreviewState::Error { path, message } => container
                .items_center()
                .justify_center()
                .px(px(16.0))
                .child(muted_message(
                    &format!("Could not read {path}: {message}"),
                    muted,
                )),
            PreviewState::Image { image, .. } => container
                .items_center()
                .justify_center()
                .p(px(12.0))
                .child(
                    img(ImageSource::Render(image.clone()))
                        .object_fit(ObjectFit::Contain)
                        .max_w_full()
                        .max_h_full(),
                ),
            PreviewState::Document { .. } => container
                .items_center()
                .justify_center()
                .px(px(16.0))
                .child(muted_message(
                    "PDFs open in the Browser panel. Use \u{201c}Open file in browser\u{201d} above.",
                    muted,
                )),
            PreviewState::Loaded {
                path,
                raw_contents,
                truncated,
            } if self.render_preview && file_kind::preview_kind(path).has_rendered_view() => {
                match file_kind::preview_kind(path) {
                    PreviewKind::Mermaid if *truncated => container.p_4().child(muted_message(
                        "The file is too large to preview as a complete diagram.", muted,
                    )),
                    PreviewKind::Mermaid => {
                        if self.mermaid.is_none() {
                            diagram_annotations::reset(&mut self.annotations, &mut self.diagram_pin);
                        }
                        let view = self.mermaid.get_or_insert_with(|| {
                            let chart = mermaid::Chart::read(path, raw_contents);
                            let surface = cx.new(|cx| {
                                IsolatedSurface::new(
                                    |prefix| mermaid::page(&chart, raw_contents, &self.tokens, prefix),
                                    "panel.files.mermaid", "Mermaid diagram", self.tokens.clone(), window, cx,
                                ).with_pinch_zoom()
                            });
                            let events = cx.subscribe_in(&surface, window, |this, _, event: &SurfaceEvent, window, cx| {
                                this.on_mermaid_event(event, window, cx);
                            });
                            MermaidView {
                                surface,
                                chart,
                                zoom: None,
                                fit: Rc::default(),
                                _events: events,
                            }
                        });
                        body.child(view.surface.clone())
                    }
                    PreviewKind::Delimited { delimiter } => self.render_table(
                        container,
                        &file_kind::parse_delimited(raw_contents, delimiter, file_kind::MAX_TABLE_ROWS),
                        cx,
                    ),
                    _ => container.px(px(16.0)).py(px(12.0)).child(match &self.markdown {
                        Some(render) => render(&format!("file-preview-{path}"), raw_contents, &self.tokens),
                        None => div().child(raw_contents.clone()).into_any_element(),
                    }),
                }
            }
            PreviewState::Loaded {
                path,
                raw_contents,
                truncated,
            } => {
                let prefs = crate::editor_settings::current(cx);
                let family = crate::editor_settings::family(cx);
                let font_id = cx.text_system().resolve_font(&gpui_kit::font(family.clone()));
                let size = px(prefs.font_size);
                let is_php_navigable = path.ends_with(".php") && !*truncated;
                let editor = self.editor.get_or_insert_with(|| {
                    let language = (raw_contents.len() <= 512 * 1024)
                        .then(|| std::path::Path::new(path).extension()?.to_str())
                        .flatten()
                        .unwrap_or("text");
                    let panel = cx.entity().downgrade();
                    let editor = cx.new(|cx| {
                        let mut editor = EditorState::new(window, cx)
                            .language(language.to_owned())
                            .default_value(raw_contents.clone())
                            .soft_wrap(self.prefs.word_wrap)
                            .line_number(true);
                        if is_php_navigable
                            && let (Some(conn), Some(thread)) = (&self.connection, &self.thread)
                        {
                            definition::configure(
                                &mut editor,
                                conn.clone(),
                                thread.clone(),
                                path.clone(),
                                self.workspace_root.clone(),
                                panel,
                            );
                        }
                        editor
                    });
                    self.last_editor_scroll = editor.read(cx).scroll_offset();
                    self.editor_subscription = Some(cx.observe(&editor, |panel, editor, cx| {
                        let scroll = editor.read(cx).scroll_offset();
                        if scroll != panel.last_editor_scroll {
                            panel.last_editor_scroll = scroll;
                            panel.clear_hover_cursor(cx);
                        }
                        cx.notify();
                    }));
                    editor
                });
                let mut body = body;
                if self.reveal.is_some() && editor.read(cx).line_height().is_none() {
                    let panel = cx.entity().downgrade();
                    window.on_next_frame(move |_, cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                } else if self.pending_path.is_none() && let Some(reveal) = self.reveal.take() {
                    let text = editor.read(cx).value();
                    let range = reveal.lines.bytes(&text).filter(|r| {
                        reveal.excerpt.as_ref().is_none_or(|excerpt| {
                            text.get(r.clone()).is_some_and(|actual| {
                                actual == excerpt
                                    || actual.replace("\r\n", "\n") == excerpt.replace("\r\n", "\n")
                            })
                        })
                    });
                    if let Some(range) = range {
                        if let Some(old) = self.highlight.take() {
                            old.dispose(cx);
                        }
                        self.highlight = Some(editor.update(cx, |e, cx| {
                            let row = e
                                .display_map()
                                .buffer_line_to_display_row(reveal.lines.start_line - 1);
                            let mut offset = e.scroll_offset();
                            if let Some(height) = e.line_height() {
                                offset.y = -height * row.saturating_sub(2) as f32;
                                e.set_scroll_offset(offset, cx);
                            }
                            e.create_range_decorations_collection(
                                vec![
                                    RangeDecoration::new(range)
                                        .with_style(RangeDecorationStyle::Fill),
                                ],
                                cx,
                            )
                        }));
                        let _ = reveal.done.send(Ok(()));
                    } else {
                        let message =
                            "The requested lines are missing or their contents have changed.";
                        self.range_error = Some(message.into());
                        let _ = reveal.done.send(Err(message.into()));
                    }
                }
                if let Some(error) = &self.range_error {
                    body = body.child(muted_message(error, muted));
                }
                if *truncated {
                    body = body.child(muted_message("File preview was truncated.", muted));
                }
                // Kit pads its gutter to three digits and starts it six pixels inside the input.
                let digits = editor.read(cx).text().lines_len().max(1).ilog10() + 1;
                let space = cx.text_system().advance(font_id, size, ' ').map(|s| s.width).unwrap_or_default();
                let gutter_pad = px(6.0) + space * 3u32.saturating_sub(digits) as f32;
                let editor_wrap = div()
                    .id("files-php-editor-wrap")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        Editor::new(editor)
                            .font_family(family)
                            .text_size(px(prefs.font_size))
                            .line_height(gpui_kit::relative(prefs.line_height))
                            .appearance(false)
                            .bordered(false)
                            .readonly(true)
                            .size_full(),
                    );
                let editor_wrap = if is_php_navigable {
                    editor_wrap
                        .on_hover(cx.listener(|panel, hovered: &bool, _, cx| {
                            if !*hovered {
                                panel.clear_hover_cursor(cx);
                            }
                        }))
                        .on_mouse_move(cx.listener(
                            |panel, event: &gpui_kit::MouseMoveEvent, _, cx| {
                                if event.pressed_button.is_none()
                                    && !event.modifiers.secondary(cx)
                                {
                                    if event.modifiers != gpui_kit::Modifiers::default() {
                                        panel.cancel_hover_lookup();
                                    }
                                    if panel.last_hover_position.is_some_and(|last| {
                                        (event.position - last).magnitude() > 2.0
                                    }) {
                                        panel.last_hover_offset = None;
                                    }
                                }
                            },
                        ))
                        .on_mouse_exit(cx.listener(|panel, _, _, cx| {
                            panel.clear_hover_cursor(cx);
                        }))
                        .capture_any_mouse_down(cx.listener(
                            |panel, event: &MouseDownEvent, _, cx| {
                                panel.suppress_right_click_definition = false;
                                let is_cmd_click = event.button == MouseButton::Left
                                    && event.modifiers == gpui_kit::Modifiers::secondary_key(cx)
                                    && event.click_count == 1;
                                panel.definition_handled_on_down = false;
                                panel.definition_press = is_cmd_click.then_some(event.position);
                                // Align gpui-base's hover-definition click with single pure
                                // Cmd-click so Cmd-double-click or Cmd+Shift-click falls through
                                // to normal editor selection instead of jumping.
                                if !is_cmd_click
                                    && event.modifiers.secondary(cx)
                                    && !event.modifiers.alt
                                    && let Some(editor) = &panel.editor
                                {
                                    editor.update(cx, |editor, cx| editor.clear_hover_state(cx));
                                }
                            },
                        ))
                        .capture_any_mouse_up(cx.listener(
                            |panel, event: &gpui_kit::MouseUpEvent, _, cx| {
                                panel.suppress_right_click_definition =
                                    event.button == MouseButton::Right;
                                let handled = std::mem::take(&mut panel.definition_handled_on_down);
                                if let Some(start) = panel.definition_press.take()
                                    && !handled
                                    && event.button == MouseButton::Left
                                    && event.modifiers == gpui_kit::Modifiers::secondary_key(cx)
                                    && (event.position - start).magnitude() <= 4.0
                                    && let Some(offset) =
                                        panel.editor.as_ref().map(|e| e.read(cx).cursor())
                                {
                                    panel.php_definition_at_offset(offset, true, false, cx);
                                }
                            },
                        ))
                        .on_mouse_up(
                            MouseButton::Right,
                            cx.listener(|panel, _, _, _| {
                                panel.suppress_right_click_definition = false;
                            }),
                        )
                } else {
                    editor_wrap
                };
                body.w_auto()
                    .ml(px(FILE_TEXT_INSET_PX) - gutter_pad)
                    .child(editor_wrap)
            }
        }
    }
}

impl FilesPanel {
    /// Runs a row-menu action on the workspace-relative `path`.
    fn run_row_action(&mut self, action: RowAction, path: &str, cx: &mut Context<'_, Self>) {
        self.row_menu = None;
        let root = self.workspace_root.clone().unwrap_or_default();
        let absolute = file_path::absolute_path(&root, path);
        match action {
            RowAction::Open => conn_ui::finder::open_with_default_app(&absolute),
            RowAction::Reveal => conn_ui::finder::reveal_in_finder(&absolute),
            RowAction::CopyRelativePath => {
                cx.write_to_clipboard(ClipboardItem::new_string(path.to_owned()));
            }
            RowAction::CopyFullPath => cx.write_to_clipboard(ClipboardItem::new_string(absolute)),
            RowAction::CopyMention => {
                cx.write_to_clipboard(ClipboardItem::new_string(file_path::mention(path)));
            }
            RowAction::AddToChat => cx.emit(FilesEvent::AddToChat(file_path::mention(path))),
        }
        cx.notify();
    }

    /// The context menu of a tree row, or the preview's `Open in` menu: Open with the default
    /// app and Reveal in Finder (these need the file on this Mac), then the copy actions.
    fn render_row_menu(&self, cx: &mut Context<'_, Self>) -> Option<gpui_kit::AnyElement> {
        let menu = self.row_menu.as_ref()?;
        let tokens = &self.tokens;
        let fg = to_hsla(tokens.popover_foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let hover = conn_ui::chrome::MenuHighlight::new(tokens);
        let divider = to_hsla(tokens.shell_divider);
        let local = self.workspace_root.as_deref().is_some_and(|root| {
            std::path::Path::new(&file_path::absolute_path(root, &menu.path)).exists()
        });

        let item = |id: &str,
                    label: String,
                    icon: &'static str,
                    action: RowAction,
                    cx: &mut Context<'_, Self>| {
            let path = menu.path.clone();
            let group = SharedString::from(format!("files-row-menu-{id}"));
            h_flex()
                .id(group.clone())
                .group(group.clone())
                .a11y_button(format!("panel.files.row-menu.{id}"), label.clone())
                .test_support()
                .items_center()
                .gap(px(8.0))
                .min_h(px(28.0))
                .px(px(8.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(fg)
                .hover(move |s| hover.hover_style(s))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_row_action(action, &path, cx);
                }))
                .child(
                    superhero_icon(icon, 14.0, muted)
                        .group_hover(group, move |s| s.text_color(hover.fg)),
                )
                .child(div().flex_1().min_w_0().truncate().child(label))
        };
        let separator = || div().my(px(3.0)).h(px(1.0)).bg(divider);

        let mut list = v_flex().gap(px(1.0));
        if local {
            list = list
                .child(item(
                    "open",
                    "Open".to_owned(),
                    "superhero/external-link.svg",
                    RowAction::Open,
                    cx,
                ))
                .child(item(
                    "reveal",
                    "Reveal in Finder".to_owned(),
                    "superhero/folder.svg",
                    RowAction::Reveal,
                    cx,
                ))
                .child(separator());
        }
        list = list
            .child(item(
                "copy-relative",
                "Copy relative path".to_owned(),
                "superhero/copy.svg",
                RowAction::CopyRelativePath,
                cx,
            ))
            .child(item(
                "copy-full",
                "Copy full path".to_owned(),
                "superhero/copy.svg",
                RowAction::CopyFullPath,
                cx,
            ))
            .child(item(
                "copy-mention",
                "Copy mention".to_owned(),
                "superhero/copy.svg",
                RowAction::CopyMention,
                cx,
            ))
            .child(item(
                "add-to-chat",
                "Add to chat".to_owned(),
                "superhero/comment-text.svg",
                RowAction::AddToChat,
                cx,
            ));

        let card = v_flex()
            .id("files-row-menu")
            .a11y(gpui_kit::Role::Menu, "panel.files.row-menu", "File actions")
            .w(px(220.0))
            .p(px(4.0))
            .rounded(px(12.0))
            .bg(to_hsla(tokens.popover))
            .border_1()
            .border_color(to_hsla(tokens.foreground.with_alpha(0.08)))
            .shadow(vec![conn_ui::chrome::dropdown_glass_shadow(tokens)])
            .floating_surface()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.row_menu = None;
                cx.notify();
            }))
            .child(list);
        Some(
            deferred(anchored().position(menu.position).child(card))
                .with_priority(7)
                .into_any_element(),
        )
    }
}

/// The GPUI image format for a MIME type the file preview offers.
/// The most pixels a still preview keeps: a 4K screen's worth (33 MB of BGRA). A bigger picture
/// is scaled down to fit, which the pane, at most a window wide, never shows past anyway.
/// Animated images keep their size and frames.
const MAX_PREVIEW_PIXELS: u64 = 3840 * 2160;

/// Decodes `bytes` with GPUI's own decoder, as `img(ImageSource::Image)` would, and scales a
/// still picture past [`MAX_PREVIEW_PIXELS`] down. Slow: run it off the UI thread.
fn decode_preview_image(
    format: ImageFormat,
    bytes: Vec<u8>,
    svg_renderer: gpui_kit::SvgRenderer,
) -> Option<Arc<RenderImage>> {
    let decoded = Image::from_bytes(format, bytes)
        .to_image_data(svg_renderer)
        .ok()?;
    if decoded.frame_count() != 1 {
        return Some(decoded);
    }
    let size = decoded.size(0);
    let (width, height) = (
        u32::try_from(size.width.0).ok()?,
        u32::try_from(size.height.0).ok()?,
    );
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= MAX_PREVIEW_PIXELS {
        return Some(decoded);
    }
    let scale = (MAX_PREVIEW_PIXELS as f64 / pixels as f64).sqrt();
    let fit = |side: u32| ((f64::from(side) * scale).floor() as u32).max(1);
    // Channel order does not matter to the resize, so the BGRA pixels stay BGRA.
    let frame = image::RgbaImage::from_raw(width, height, decoded.as_bytes(0)?.to_vec())?;
    let scaled = conn_image_cache::pixels::crop_resize(
        &frame,
        (0, 0, width, height),
        (fit(width), fit(height)),
    );
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(scaled)])))
}

/// Frees an image preview's window texture once it leaves the screen. Deferred, so a window
/// painting right now is back in the app and loses the texture too.
fn release_preview_image(preview: PreviewState, cx: &mut gpui_kit::App) {
    if let PreviewState::Image { image, .. } = preview {
        cx.defer(move |cx| cx.drop_image(image, None));
    }
}

fn image_format(mime: &str) -> Option<ImageFormat> {
    match mime {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::Webp),
        "image/svg+xml" => Some(ImageFormat::Svg),
        "image/bmp" => Some(ImageFormat::Bmp),
        _ => None,
    }
}

impl FilesPanel {
    /// The table preview (`DelimitedTablePreview`): a header row over the data rows, in a grid
    /// that scrolls sideways when it is wider than the panel.
    fn render_table(
        &self,
        container: gpui_kit::Stateful<gpui_kit::Div>,
        rows: &[Vec<String>],
        cx: &App,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let divider = to_hsla(self.tokens.shell_divider);
        let head_bg = to_hsla(self.tokens.shell_highlight);
        let mono = mono_font_family(cx);
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return container
                .items_center()
                .justify_center()
                .child(muted_message("This file is empty.", muted));
        }
        let cell = |text: &str, header: bool| {
            div()
                .w(px(160.0))
                .flex_shrink_0()
                .px(px(10.0))
                .py(px(4.0))
                .truncate()
                .border_r_1()
                .border_color(divider)
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .when(header, |el| el.font_weight(gpui_kit::FontWeight::MEDIUM))
                .text_color(fg)
                .child(text.to_owned())
        };
        let mut grid = v_flex().min_w_full();
        for (index, row) in rows.iter().enumerate() {
            let header = index == 0;
            let mut line = h_flex()
                .border_b_1()
                .border_color(divider)
                .when(header, |el| el.bg(head_bg))
                .when(!header, |el| el.font_family(mono.clone()));
            for column in 0..columns {
                line = line.child(cell(row.get(column).map_or("", String::as_str), header));
            }
            grid = grid.child(line);
        }
        let note = (rows.len() >= file_kind::MAX_TABLE_ROWS).then(|| {
            div()
                .px(px(10.0))
                .py(px(6.0))
                .text_size(px(STATUS_TEXT_PX))
                .line_height(px(STATUS_LINE_HEIGHT_PX))
                .text_color(muted)
                .child(format!(
                    "Showing the first {} rows.",
                    file_kind::MAX_TABLE_ROWS
                ))
        });
        container.overflow_x_scroll().child(grid).children(note)
    }
}

impl Render for FilesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let navigator = navigator::Navigator::state(window, cx);
        if self.showing_preview {
            let header = self
                .render_preview_subheader(navigator.clone(), cx)
                .into_any_element();
            let editor = v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .h_full()
                .child(
                    v_flex()
                        .id("file-preview-viewport")
                        .test_support()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden()
                        .capture_key_down(cx.listener(|this, event, window, cx| {
                            this.diagram_key_down(event, window, cx);
                        }))
                        .child(self.render_preview_column(window, cx))
                        .children(self.render_diagram_overlays(cx))
                        .children(self.render_file_controls(cx)),
                )
                .into_any_element();
            return v_flex()
                .size_full()
                .min_w_0()
                .child(header)
                .child(self.render_file_split(editor, navigator, cx))
                .children(self.render_row_menu(cx))
                .into_any_element();
        }
        v_flex()
            .size_full()
            .child(self.render_tree_toolbar(false, cx))
            .child(self.render_tree_column(false, cx))
            .children(self.render_row_menu(cx))
            .into_any_element()
    }
}

impl FilesPanel {
    /// The breadcrumb trail (`FileBreadcrumbs`): the project, each folder and the file. A folder
    /// crumb reveals that folder in the tree; the chevron after it opens its contents menu.
    fn render_breadcrumbs(
        &self,
        path: &str,
        fg: gpui_kit::Hsla,
        muted: gpui_kit::Hsla,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let active_bg = to_hsla(self.tokens.shell_highlight);
        let project = self.project_name();
        let crumbs = file_path::breadcrumbs(&project, path);
        let last = crumbs.len().saturating_sub(1);
        let mut row = h_flex()
            .id("files-breadcrumbs")
            .test_support()
            .a11y_group("panel.files.breadcrumbs", "File path")
            .w_full()
            .items_center()
            .overflow_x_scroll()
            .track_scroll(&self.crumb_scroll)
            .text_size(px(BREADCRUMB_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX));
        // A long trail scrolls, kept at its end where the file is; a new path scrolls to its end.
        if self.crumbs_scrolled_for.borrow().as_deref() != Some(path) {
            // Each folder contributes a label and a separator.
            self.crumb_scroll.scroll_to_item(last * 2);
            cx.notify();
            *self.crumbs_scrolled_for.borrow_mut() = Some(path.to_owned());
        }
        for (index, crumb) in crumbs.into_iter().enumerate() {
            let Crumb {
                label,
                path: crumb_path,
                is_file,
            } = crumb;
            let slug = format!("{index}");
            let crumb_id = format!("panel.files.crumb.{slug}");
            let item = div()
                .id(SharedString::from(format!("files-crumb-{slug}")))
                .flex_shrink_0()
                .max_w(px(160.0))
                .px(px(CRUMB_PAD_PX));
            let item = if is_file {
                item.a11y_group(crumb_id, label.clone())
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(fg)
            } else {
                let reveal_path = crumb_path.clone();
                item.a11y_button(crumb_id, label.clone())
                    .cursor_pointer()
                    .text_color(muted)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.reveal_folder(reveal_path.clone(), cx);
                    }))
            };
            row = row.child(
                item.child(
                    div()
                        .relative()
                        .top(px(-1.0))
                        .truncate()
                        .child(label.clone()),
                ),
            );
            if index < last {
                let menu_root = crumb_path;
                let open = self
                    .crumb_menu
                    .as_ref()
                    .is_some_and(|m| m.root == menu_root);
                row = row.child(
                    div()
                        .id(SharedString::from(format!("files-crumb-menu-{slug}")))
                        .a11y_button(
                            format!("panel.files.crumb-menu.{slug}"),
                            format!("Browse {label}"),
                        )
                        .flex_shrink_0()
                        .mx(px(2.0))
                        .w(px(16.0))
                        .h(px(20.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .when(open, |el| el.bg(active_bg))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.open_crumb_menu(menu_root.clone(), event.position, cx);
                            }),
                        )
                        .child(superhero_icon(
                            "superhero/chevron-right.svg",
                            12.0,
                            muted.opacity(0.6),
                        )),
                );
            }
        }
        // Fades at the edges that have more crumbs beyond them (`FileBreadcrumbs` mask).
        let offset = f32::from(self.crumb_scroll.offset().x);
        let reach = f32::from(self.crumb_scroll.max_offset().x);
        // The trail sits on the panel, so the edges fade into the card.
        let card = to_hsla(self.tokens.shell_card);
        let fade = |left: bool| {
            let (from, to) = (card, card.opacity(0.0));
            let el = div().absolute().top_0().bottom_0().w(px(CRUMB_FADE_PX));
            if left {
                el.left_0().bg(gpui_kit::linear_gradient(
                    90.0,
                    gpui_kit::linear_color_stop(from, 0.0),
                    gpui_kit::linear_color_stop(to, 1.0),
                ))
            } else {
                el.right_0().bg(gpui_kit::linear_gradient(
                    90.0,
                    gpui_kit::linear_color_stop(to, 0.0),
                    gpui_kit::linear_color_stop(from, 1.0),
                ))
            }
        };
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .child(row)
            .when(offset < -0.5, |el| el.child(fade(true)))
            .when(reach + offset > 0.5, |el| el.child(fade(false)))
    }

    /// The folder contents menu of a breadcrumb (`BreadcrumbMenuContent`): Back to the parent,
    /// then the folder's folders and files; a file opens, a folder lists its own contents.
    fn render_crumb_menu(
        &self,
        current_path: &str,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let menu = self.crumb_menu.as_ref()?;
        let tokens = &self.tokens;
        let fg = to_hsla(tokens.popover_foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let hover = conn_ui::chrome::MenuHighlight::new(tokens);
        let project = self.project_name();

        let row = |id: String, ax: String, icon: &'static str, label: String| {
            let group = SharedString::from(id);
            h_flex()
                .id(group.clone())
                .group(group.clone())
                .a11y_button(ax, label.clone())
                .items_center()
                .gap(px(8.0))
                .min_h(px(28.0))
                .px(px(8.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(fg)
                .hover(move |s| hover.hover_style(s))
                .child(if file_icons::is_file_icon_asset(icon) {
                    file_icons::icon_img(icon, 14.0).into_any_element()
                } else {
                    superhero_icon(icon, 14.0, muted)
                        .group_hover(group, move |s| s.text_color(hover.fg))
                        .into_any_element()
                })
                .child(div().flex_1().min_w_0().truncate().child(label))
        };
        let status = |text: &str| {
            div()
                .px(px(8.0))
                .py(px(6.0))
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(muted)
                .child(text.to_owned())
        };

        let mut list = v_flex().gap(px(1.0));
        let parent = file_path::breadcrumb_parent(&menu.directory).filter(|parent| {
            menu.directory != menu.root
                && (menu.root.is_empty()
                    || *parent == menu.root
                    || parent.starts_with(&format!("{}/", menu.root)))
        });
        if let Some(parent) = parent {
            let label = format!("Back to {}", file_path::path_label(&parent, &project));
            list = list.child(
                row(
                    "files-crumb-menu-back".to_owned(),
                    "panel.files.crumb-menu.back".to_owned(),
                    "superhero/arrow-left.svg",
                    label,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.load_crumb_menu(parent.clone(), cx);
                })),
            );
            list = list.child(
                div()
                    .my(px(3.0))
                    .h(px(1.0))
                    .bg(to_hsla(tokens.shell_divider)),
            );
        }

        match &menu.load {
            MenuLoad::Loading => list = list.child(status("Loading folder\u{2026}")),
            MenuLoad::Failed => {
                let directory = menu.directory.clone();
                list = list.child(
                    row(
                        "files-crumb-menu-retry".to_owned(),
                        "panel.files.crumb-menu.retry".to_owned(),
                        "superhero/refresh.svg",
                        "Retry loading folder".to_owned(),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_crumb_menu(directory.clone(), cx);
                    })),
                );
            }
            MenuLoad::Ready(entries) => {
                let children = file_path::breadcrumb_children(entries, &menu.directory);
                if children.is_empty() {
                    list = list.child(status("This folder is empty."));
                }
                for child in children {
                    let is_dir = child.kind == ProjectEntryKind::Directory;
                    let current = !is_dir && child.path == current_path;
                    let icon = if is_dir {
                        file_icons::folder_icon(false, tokens.appearance).asset
                    } else {
                        file_icons::file_icon(&child.label, tokens.appearance).asset
                    };
                    let target = child.path.clone();
                    let mut item = row(
                        format!("files-crumb-menu-{}", child.path),
                        format!("panel.files.crumb-menu.{}", child.path),
                        icon,
                        child.label.clone(),
                    )
                    .when(child.ignored, |el| el.text_color(muted))
                    .when(current, |el| el.bg(to_hsla(tokens.shell_highlight)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_dir {
                            this.load_crumb_menu(target.clone(), cx);
                        } else {
                            this.crumb_menu = None;
                            cx.emit(FilesEvent::OpenFile(target.clone()));
                            cx.notify();
                        }
                    }));
                    if is_dir {
                        item =
                            item.child(superhero_icon("superhero/chevron-right.svg", 12.0, muted));
                    }
                    list = list.child(item);
                }
            }
        }

        let card = v_flex()
            .id("files-crumb-menu")
            .a11y(
                gpui_kit::Role::Menu,
                "panel.files.crumb-menu",
                "Folder contents",
            )
            .w(px(260.0))
            .max_h(px(360.0))
            .overflow_y_scroll()
            .p(px(4.0))
            .rounded(px(12.0))
            .bg(to_hsla(tokens.popover))
            .border_1()
            .border_color(to_hsla(tokens.foreground.with_alpha(0.08)))
            .shadow(vec![conn_ui::chrome::dropdown_glass_shadow(tokens)])
            .floating_surface()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.crumb_menu = None;
                cx.notify();
            }))
            .child(list);
        Some(
            deferred(
                anchored()
                    .position(menu.position + gpui_kit::point(px(-8.0), px(14.0)))
                    .child(card),
            )
            .with_priority(7)
            .into_any_element(),
        )
    }
}

/// `text-xs` (12px / 16px), as the tree's status lines in `FileBrowserPanel`.
const STATUS_TEXT_PX: f32 = 12.0;
const STATUS_LINE_HEIGHT_PX: f32 = 16.0;

/// A tree status line: `px-3 text-xs text-muted-foreground`, `py-1` while loading and `py-4`
/// when nothing matches.
/// A tree status line's row: as tall as a tree row, its text where a top-level row's name
/// starts and the size of the rows' text. A long message wraps and grows the row.
fn tree_status_row() -> gpui_kit::Div {
    h_flex()
        .w_full()
        .flex_shrink_0()
        .min_h(px(TREE_ROW_HEIGHT_PX))
        .items_center()
        .pl(px(TREE_STATUS_INDENT_PX))
        .pr(px(8.0))
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
}

fn tree_status(text: &str, color: gpui_kit::Hsla) -> impl IntoElement {
    tree_status_row()
        .id("files-tree-status")
        .test_support()
        .text_color(color)
        .child(text.to_owned())
}

fn muted_message(text: &str, color: gpui_kit::Hsla) -> impl IntoElement {
    div()
        .px(px(12.0))
        .py(px(10.0))
        .text_size(px(UI_TEXT_PX))
        .line_height(px(UI_LINE_HEIGHT_PX))
        .text_color(color)
        .child(text.to_owned())
}

fn mono_font_family(cx: &App) -> SharedString {
    use gpui_kit::component::ActiveTheme as _;
    cx.theme().mono_font_family.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestWindowExt as _;

    #[gpui_kit::test]
    fn php_preview_opens_in_editor_and_reveals_the_requested_line(cx: &mut TestAppContext) {
        let (done, mut reply) = tokio::sync::oneshot::channel();
        let (window, files) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, window, cx);
                    files.showing_preview = true;
                    files.preview = PreviewState::Loaded {
                        path: "routes/web.php".into(),
                        raw_contents: "<?php\nclass Example {}\n".into(),
                        truncated: false,
                    };
                    files.reveal = Some(PendingReveal {
                        lines: SourceLines {
                            start_line: 2,
                            end_line: 2,
                        },
                        excerpt: Some("class Example {}".into()),
                        done,
                    });
                    files
                })
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(files.read(cx).editor.is_some());
            window.render_frame(cx);
            assert!(reply.try_recv().unwrap().is_ok());
            assert!(files.read(cx).selected_source(cx).is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn open_files_share_the_right_hand_explorer(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let (window, files) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            let (window, files) = gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, window, cx);
                    files.workspace_root = Some("/project".into());
                    files.tree.set_directory_entries(
                        "",
                        vec![conn_contract::ProjectEntry {
                            path: "second.txt".into(),
                            kind: ProjectEntryKind::File,
                            ignored: None,
                        }],
                    );
                    files.show_preview("first.txt".into(), cx);
                    files
                })
            })
            .unwrap();
            cx.subscribe(&files, |files, event: &FilesEvent, cx| {
                if let FilesEvent::OpenFile(path) = event {
                    files.update(cx, |panel, cx| panel.show_preview(path.clone(), cx));
                }
            })
            .detach();
            (window, files)
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let editor = window.find("file-preview-viewport").bounds();
            let tree = window.find("files-navigator").bounds();
            assert_eq!(editor.right(), tree.left());
            assert_eq!(editor.top(), tree.top());
            window.click("tree-row-second.txt", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            assert_eq!(files.read(cx).preview.path(), Some("second.txt"));
            let tree = window.find("files-navigator").bounds();
            let handle = window.find("files-navigator-resize").bounds().center();
            window.drag(handle, handle + gpui_kit::point(px(48.), px(0.)), cx);
            let resized = window.find("files-navigator").bounds();
            assert!(resized.size.width < tree.size.width);
            window.click("files-toggle-navigator", cx);
            assert!(window.try_find_by_label("Show file explorer").is_some());
            assert_eq!(
                window.find("file-preview-viewport").bounds().right(),
                tree.right()
            );
            window.click("files-toggle-navigator", cx);
            assert_eq!(window.find("files-navigator").bounds(), resized);
            assert_eq!(files.read(cx).preview.path(), Some("second.txt"));
            files.update(cx, |files, cx| files.show_tree(cx));
            window.render_frame(cx);
            assert_eq!(window.find("files-tree-scroll").bounds().left(), px(0.));
        })
        .unwrap();
    }

    /// Opens a Files panel in the tree view on `root`, with `setup` run on it first.
    fn tree_panel(
        cx: &mut TestAppContext,
        beside_file: bool,
        setup: impl FnOnce(&mut FilesPanel) + 'static,
    ) -> gpui_kit::AnyWindowHandle {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, window, cx);
                    files.workspace_root = Some("/project".into());
                    setup(&mut files);
                    if beside_file {
                        files.show_preview("open.txt".into(), cx);
                    }
                    files
                })
            })
            .unwrap()
            .0
        })
    }

    fn file_entry(path: &str) -> conn_contract::ProjectEntry {
        conn_contract::ProjectEntry {
            path: path.into(),
            kind: ProjectEntryKind::File,
            ignored: None,
        }
    }

    /// Every tree status line is a 28px row at the left edge of a top-level row, with the text
    /// at 29px: indent 8 + 16px slot + 5px gap.
    #[gpui_kit::test]
    fn tree_status_lines_sit_where_a_top_level_file_name_sits(cx: &mut TestAppContext) {
        assert_eq!(TREE_STATUS_INDENT_PX, 29.0);
        // A file row, for the alignment to compare against.
        let window = tree_panel(cx, false, |files| {
            files
                .tree
                .set_directory_entries("", vec![file_entry("a.txt")]);
        });
        let row = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find("tree-row-a.txt").bounds()
            })
            .unwrap();
        assert_eq!(row.size.height, px(TREE_ROW_HEIGHT_PX));

        type Setup = Box<dyn FnOnce(&mut FilesPanel)>;
        let states: Vec<(&str, &str, Setup)> = vec![
            (
                "files-tree-status",
                "loading",
                Box::new(|f| f.tree.mark_loading("")),
            ),
            (
                "files-tree-status",
                "empty",
                Box::new(|f| f.tree.set_directory_entries("", vec![])),
            ),
            (
                "files-tree-status",
                "no matches",
                Box::new(|f| {
                    f.tree.set_directory_entries("", vec![file_entry("a.txt")]);
                    f.tree.set_query("zzz".into());
                    f.tree.set_search_results(&[]);
                }),
            ),
            (
                "files-tree-error",
                "error",
                Box::new(|f| f.tree_error = Some("Could not read the folder.".into())),
            ),
            (
                "files-tree-status",
                "no thread",
                Box::new(|f| f.workspace_root = None),
            ),
            (
                "files-tree-status",
                "no folder yet",
                Box::new(|f| {
                    f.workspace_root = None;
                    f.thread = Some("thread-1".into());
                }),
            ),
            // `tree_panel` has no connection and this tree has not loaded.
            ("files-tree-status", "connecting", Box::new(|_| {})),
        ];
        for (id, name, setup) in states {
            let window = tree_panel(cx, false, setup);
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let status = window.find(id).bounds();
                assert_eq!(status.size.height, px(TREE_ROW_HEIGHT_PX), "{name}");
                assert_eq!(status.origin, row.origin, "{name}");
                assert_eq!(status.size.width, row.size.width, "{name}");
            })
            .unwrap();
        }
    }

    /// Files shows on every thread, with or without a project, so its tree never asks for a
    /// project. It says why it has nothing to list only when there is no thread, no folder for
    /// the thread yet, or no connection to the folder's server yet.
    #[gpui_kit::test]
    fn the_tree_says_what_it_waits_for_and_never_asks_for_a_project(cx: &mut TestAppContext) {
        let status = |cx: &mut TestAppContext, setup: fn(&mut FilesPanel)| {
            cx.update(|cx| {
                gpui_kit::init(cx);
                let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
                let (_, files) = gpui_kit::open_window(Default::default(), cx, |window, cx| {
                    cx.new(|cx| {
                        let mut files = FilesPanel::new(tokens, None, window, cx);
                        setup(&mut files);
                        files
                    })
                })
                .unwrap();
                files.read(cx).tree_for_test().2
            })
        };
        assert_eq!(status(cx, |_| {}), Some(NO_THREAD));
        assert_eq!(
            status(cx, |f| {
                f.workspace_root = None;
                f.thread = Some("thread-1".into());
            }),
            Some(NO_FOLDER_YET)
        );
        // A folder is known (a No project thread's scratch folder is one), but not its server.
        assert_eq!(
            status(cx, |f| f.workspace_root = Some("/home/orbit".into())),
            Some(CONNECTING)
        );
        // A listed folder shows its rows whatever the connection does next.
        assert_eq!(
            status(cx, |f| {
                f.workspace_root = Some("/home/orbit".into());
                f.tree
                    .set_directory_entries("", vec![file_entry("AGENTS.md")]);
            }),
            None
        );
        // A failed load keeps its own line and its retry.
        assert_eq!(
            status(cx, |f| {
                f.workspace_root = Some("/home/orbit".into());
                f.tree_error = Some("Could not read the folder.".into());
            }),
            None
        );
        for line in [NO_THREAD, NO_FOLDER_YET, CONNECTING] {
            assert!(!line.to_lowercase().contains("project"), "{line}");
        }
    }

    /// The same connection and folder again change nothing: the tree and the open file stay.
    /// A new folder (or connection) drops them, and with them everything asked of the old one:
    /// a search, a breadcrumb menu and a failed load cannot land on the new folder.
    #[gpui_kit::test]
    fn a_new_source_drops_what_the_old_one_showed_and_the_same_source_keeps_it(
        cx: &mut TestAppContext,
    ) {
        let files = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            let (_, files) = gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| FilesPanel::new(tokens, None, window, cx))
            })
            .unwrap();
            files
        });
        let show = |files: &mut FilesPanel| {
            files
                .tree
                .set_directory_entries("", vec![file_entry("AGENTS.md")]);
            files.preview = PreviewState::Loaded {
                path: "AGENTS.md".into(),
                raw_contents: "# Agents\n".into(),
                truncated: false,
            };
            files.crumb_menu = Some(CrumbMenu {
                root: String::new(),
                directory: String::new(),
                position: Point::default(),
                load: MenuLoad::Loading,
            });
            files.search_pending = true;
            files.search_error = Some("search failed".into());
            files.tree_error = Some("Could not read the folder.".into());
        };
        cx.update(|cx| {
            files.update(cx, |files, cx| {
                files.set_source(None, Some("/home/orbit".into()), cx);
                show(files);
                let generations = (
                    files.context_generation,
                    files.search_generation,
                    files.menu_generation,
                    files.preview_generation,
                );

                // The same source: nothing moves.
                files.set_source(None, Some("/home/orbit".into()), cx);
                assert_eq!(files.tree_for_test().1, ["AGENTS.md"]);
                assert_eq!(files.preview.path(), Some("AGENTS.md"));
                assert!(files.crumb_menu.is_some());
                assert_eq!(
                    generations,
                    (
                        files.context_generation,
                        files.search_generation,
                        files.menu_generation,
                        files.preview_generation,
                    )
                );

                // Another folder: all of it goes, and every old answer is out of date.
                files.set_source(None, Some("/Users/nick/apps/conn".into()), cx);
                assert_eq!(
                    files.tree_for_test(),
                    (Some("/Users/nick/apps/conn"), Vec::new(), Some(CONNECTING))
                );
                assert_eq!(files.preview.path(), None);
                assert!(files.crumb_menu.is_none());
                assert!(!files.search_pending);
                assert_eq!(files.search_error, None);
                assert_eq!(files.tree_error, None);
                assert_ne!(generations.0, files.context_generation);
                assert_ne!(generations.1, files.search_generation);
                assert_ne!(generations.2, files.menu_generation);
                assert_ne!(generations.3, files.preview_generation);

                // No folder at all is a new source too.
                show(files);
                files.set_source(None, None, cx);
                assert_eq!(files.tree_for_test(), (None, Vec::new(), Some(NO_THREAD)));
                assert!(files.crumb_menu.is_none());
            });
        });
    }

    /// The explorer column beside an open file has no divider under its toolbar and no padding
    /// above its tree, so its first row sits right under the toolbar. The tree view keeps both.
    #[gpui_kit::test]
    fn the_explorer_beside_a_file_has_no_toolbar_divider_and_no_tree_top_padding(
        cx: &mut TestAppContext,
    ) {
        let setup = |files: &mut FilesPanel| {
            files
                .tree
                .set_directory_entries("", vec![file_entry("a.txt")]);
        };
        let first_row_gap = |cx: &mut TestAppContext, beside_file: bool| {
            let window = tree_panel(cx, beside_file, setup);
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let scroll = window.find("files-tree-scroll").bounds();
                let row = window.find("tree-row-a.txt").bounds();
                row.top() - scroll.top()
            })
            .unwrap()
        };
        assert_eq!(first_row_gap(cx, true), px(0.));
        assert_eq!(first_row_gap(cx, false), px(TOOLBAR_PAD_PX));
    }

    /// The path sits straight on the panel: no "Back to files" button, no pill around the
    /// trail, and a 4px inset.
    #[gpui_kit::test]
    fn the_path_subheader_has_no_back_button_or_pill(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let window = tree_panel(cx, true, |files| {
            files
                .tree
                .set_directory_entries("", vec![file_entry("a.txt")]);
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Back to files").is_none());
            let crumbs = window.find("files-breadcrumbs").bounds();
            // 8px toolbar padding + the 4px inset.
            assert_eq!(crumbs.left(), px(TOOLBAR_PAD_PX + PATH_INSET_PX));
        })
        .unwrap();
    }

    /// What one panel of a screenshot shows.
    #[cfg(target_os = "macos")]
    #[derive(Clone, Copy)]
    enum Shot {
        Rows,
        Loading,
        Empty,
        NoMatches,
        Error,
        OpenFile,
    }

    #[cfg(target_os = "macos")]
    impl Shot {
        fn set_up(self, files: &mut FilesPanel) {
            files.workspace_root = Some("/Users/nckrtl/apps/conn".into());
            let entries = || {
                vec![
                    conn_contract::ProjectEntry {
                        path: "crates".into(),
                        kind: ProjectEntryKind::Directory,
                        ignored: None,
                    },
                    file_entry("Cargo.toml"),
                    file_entry("README.md"),
                ]
            };
            match self {
                Self::Rows | Self::OpenFile => files.tree.set_directory_entries("", entries()),
                Self::Loading => files.tree.mark_loading(""),
                Self::Empty => files.tree.set_directory_entries("", vec![]),
                Self::NoMatches => {
                    files.tree.set_directory_entries("", entries());
                    files.tree.set_query("zzz".into());
                    files.tree.set_search_results(&[]);
                }
                Self::Error => files.tree_error = Some("Could not read the folder.".into()),
            }
            if matches!(self, Self::OpenFile) {
                files.showing_preview = true;
                files.preview = PreviewState::Loaded {
                    path: "crates/conn-app/src/panels/README.md".into(),
                    raw_contents: "# Panels\n\nThe Files panel lives here.\n".into(),
                    truncated: false,
                };
            }
        }
    }

    /// Panels side by side on the card colour, for a screenshot.
    #[cfg(target_os = "macos")]
    struct ShotRow {
        panels: Vec<Entity<FilesPanel>>,
        bg: gpui_kit::Hsla,
    }

    #[cfg(target_os = "macos")]
    impl gpui_kit::Render for ShotRow {
        fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
            h_flex()
                .size_full()
                .bg(self.bg)
                .children(self.panels.iter().map(|panel| {
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .border_r_1()
                        .border_color(gpui_kit::black().opacity(0.25))
                        .child(panel.clone())
                }))
        }
    }

    /// Renders the Files panel offscreen in Dark Ocean and Light: the tree status lines next to
    /// a file row, and the explorer and path subheader beside an open file. It opens no window
    /// on screen and takes no focus.
    ///
    /// `CONN_FILES_SHOTS_DIR=<dir> cargo test -p conn-panel-files render_files_tweaks_screenshots -- --ignored`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "writes PNGs; set CONN_FILES_SHOTS_DIR"]
    fn render_files_tweaks_screenshots() {
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, size};
        let Some(dir) = std::env::var_os("CONN_FILES_SHOTS_DIR") else {
            return;
        };
        let dir = std::path::Path::new(&dir);
        std::fs::create_dir_all(dir).expect("an output folder");
        let mut ctx = gpui_kit::HeadlessAppContext::with_platform(
            // `current_platform(true)` needs the main thread, which libtest does not give a test.
            std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
            std::sync::Arc::new(()),
            gpui_kit::platform::current_headless_renderer,
        );
        let scenes: [(&str, f32, f32, &[Shot]); 3] = [
            (
                "status",
                1500.0,
                120.0,
                &[
                    Shot::Rows,
                    Shot::Loading,
                    Shot::Empty,
                    Shot::NoMatches,
                    Shot::Error,
                ],
            ),
            ("explorer", 760.0, 360.0, &[Shot::OpenFile]),
            ("breadcrumb", 420.0, 140.0, &[Shot::OpenFile]),
        ];
        for (theme_id, theme_label) in [("dark-ocean", "dark"), ("t3-code-light", "light")] {
            for (name, width, height, shots) in scenes {
                let theme = conn_theme::theme_by_id(theme_id).expect("a built-in theme");
                let tokens = Tokens::derive(&theme);
                let (window, _root) = ctx.update(|cx| {
                    gpui_kit::init(cx);
                    conn_ui::theme::apply_kit_theme(&tokens, cx);
                    gpui_kit::open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                                Point::default(),
                                size(px(width), px(height)),
                            ))),
                            focus: false,
                            show: false,
                            ..Default::default()
                        },
                        cx,
                        |window, cx| {
                            let panels = shots
                                .iter()
                                .map(|shot| {
                                    cx.new(|cx| {
                                        let mut files =
                                            FilesPanel::new(tokens.clone(), None, window, cx);
                                        shot.set_up(&mut files);
                                        files
                                    })
                                })
                                .collect();
                            let bg = to_hsla(tokens.shell_card);
                            cx.new(|_| ShotRow { panels, bg })
                        },
                    )
                    .expect("a window")
                });
                for _ in 0..4 {
                    ctx.update_window(window, |_, w, c| w.render_frame(c))
                        .expect("a frame");
                    ctx.run_until_parked();
                }
                let image = ctx.capture_screenshot(window).expect("a screenshot");
                image
                    .save(dir.join(format!("{name}-{theme_label}.png")))
                    .expect("a saved PNG");
            }
        }
    }

    fn open_panel(
        cx: &mut TestAppContext,
        path: &str,
        contents: &str,
    ) -> (gpui_kit::AnyWindowHandle, Entity<FilesPanel>) {
        open_panel_with(cx, path, contents, Default::default())
    }

    fn open_panel_with(
        cx: &mut TestAppContext,
        path: &str,
        contents: &str,
        options: gpui_kit::WindowOptions,
    ) -> (gpui_kit::AnyWindowHandle, Entity<FilesPanel>) {
        let (path, contents) = (path.to_owned(), contents.to_owned());
        cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, window, cx);
                    files.showing_preview = true;
                    files.preview = PreviewState::Loaded {
                        path,
                        raw_contents: contents,
                        truncated: false,
                    };
                    files
                })
            })
            .unwrap()
        })
    }

    /// Where the source editor, and so line 1, starts.
    fn editor_top(files: &Entity<FilesPanel>, cx: &gpui_kit::App) -> gpui_kit::Pixels {
        let editor = files.read(cx).editor.clone().expect("a source editor");
        editor.read(cx).input_bounds().top()
    }

    fn loaded(path: &str, contents: &str) -> PreviewState {
        PreviewState::Loaded {
            path: path.into(),
            raw_contents: contents.into(),
            truncated: false,
        }
    }

    #[gpui_kit::test]
    fn markdown_view_switch_stays_available_while_scrolling(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let (window, files) = open_panel(
            cx,
            "AGENTS.md",
            &"# Build instructions\n\nRun **tests** before shipping.\n\n".repeat(80),
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Preview Markdown").is_some());
            window.click("files.preview-render", cx);
            assert!(window.try_find_by_label("Show source").is_some());
            let group = window.find("files-file-controls").bounds();
            let document = window.find("file-preview-viewport").bounds();
            // Floats inside the editor's top-right corner (`right-2 top-2`), like the Terminal.
            assert!(group.top() >= document.top());
            assert_eq!(group.right(), document.right() - px(TOOLBAR_PAD_PX));
            window.scroll(
                "file-preview-viewport",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(px(0.), px(-250.))),
                cx,
            );
            assert!(files.read(cx).preview_scroll.offset().y < px(0.));
            assert_eq!(window.find("files-file-controls").bounds(), group);
            window.click("files.preview-render", cx);
            assert!(window.try_find_by_label("Preview Markdown").is_some());
            assert!(!files.read(cx).render_preview);
            assert!(files.read(cx).editor.is_some());
        })
        .unwrap();
    }

    /// The controls float over the editor's top-right corner as round icon-only buttons: they
    /// take no row, so line 1 starts at the same height as in any other file.
    #[gpui_kit::test]
    fn file_controls_float_without_shifting_the_editor(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let (md_window, md_files) = open_panel(cx, "AGENTS.md", "@AGENTS.md\n\n");
        let (md_editor, md_viewport, group) = cx
            .update_window(md_window, |_, window, cx| {
                window.render_frame(cx);
                let group = window.find("files-file-controls").bounds();
                let viewport = window.find("file-preview-viewport").bounds();
                for label in [
                    "Preview Markdown",
                    "Enable word wrap",
                    "Copy contents",
                    "More actions",
                ] {
                    let button = window.find_by_label(label).bounds();
                    assert_eq!(button.size.width, button.size.height, "{label} is round");
                    // Inside the file, in the floating group: not in the panel's top toolbar.
                    assert!(
                        group.contains(&button.origin) && button.top() >= viewport.top(),
                        "{label}"
                    );
                }
                // The old text pill, the "Open in" button and its chevron are gone.
                for label in ["Open in Cursor", "More ways to open"] {
                    assert!(window.try_find_by_label(label).is_none(), "{label}");
                }
                (
                    editor_top(&md_files, cx),
                    window.find("file-preview-viewport").bounds(),
                    window.find("files-file-controls").bounds(),
                )
            })
            .unwrap();
        // Floats 8px from the editor's top and right edges and takes no row.
        assert_eq!(group.top(), md_viewport.top() + px(8.0));
        assert_eq!(group.right(), md_viewport.right() - px(8.0));

        let (rs_window, rs_files) = open_panel(cx, "main.rs", "fn main() {}\n");
        let (rs_editor, rs_viewport) = cx
            .update_window(rs_window, |_, window, cx| {
                window.render_frame(cx);
                // The eye shows on Markdown only; the rest of the group is on every file.
                assert!(window.try_find_by_label("Preview Markdown").is_none());
                for label in ["Enable word wrap", "Copy contents", "More actions"] {
                    assert!(window.try_find_by_label(label).is_some(), "{label}");
                }
                (
                    editor_top(&rs_files, cx),
                    window.find("file-preview-viewport").bounds(),
                )
            })
            .unwrap();
        // Line 1 sits at the same offset from the editor's top in Markdown and Rust files.
        assert_eq!(md_editor - md_viewport.top(), rs_editor - rs_viewport.top());

        // Clicking still toggles the preview.
        cx.update_window(md_window, |_, window, cx| {
            assert!(!md_files.read(cx).render_preview);
            window.click("files.preview-render", cx);
            assert!(md_files.read(cx).render_preview);
            assert!(window.try_find_by_label("Show source").is_some());
            window.click("files.preview-render", cx);
            assert!(!md_files.read(cx).render_preview);
            assert!(window.try_find_by_label("Preview Markdown").is_some());
        })
        .unwrap();
    }

    /// A drawn chart takes annotations as a browser page does: the Annotations button opens the
    /// queue, its Annotate switch or Cmd+Shift+A turns the mode on, a click the page reports
    /// opens the comment card for the step under it, and Enter saves a pin keyed to the file.
    #[gpui_kit::test]
    fn a_drawn_chart_takes_annotations_like_a_page(cx: &mut TestAppContext) {
        use conn_annotations::AnnotationAction;
        use std::cell::RefCell;
        let path = "docs/flows/tool/sync.mmd";
        let source = "sequenceDiagram\n%% kind: tool.sync\n%% command: tool:sync\n\
                      participant A as CLI\nparticipant B as Gateway\nA->>B: Sync the tool\n\
                      B-->>A: 200 OK";
        let report = |cx: &mut TestAppContext, files: &Entity<FilesPanel>, message| {
            cx.update(|cx| {
                let view = files.read(cx).mermaid.as_ref().expect("a drawn chart");
                view.surface
                    .clone()
                    .update(cx, |_, cx| cx.emit(SurfaceEvent::Message(message)));
            });
        };
        let (window, files) = open_panel(cx, path, source);
        let actions = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let actions = actions.clone();
            cx.subscribe(&files, move |_, action: &AnnotationAction, _| {
                actions.borrow_mut().push(action.clone());
            })
            .detach();
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files.preview-render", cx);
            window.render_frame(cx);
            assert!(
                window.try_find("files-mermaid-annotations").is_none(),
                "not drawn yet"
            );
        })
        .unwrap();
        report(cx, &files, serde_json::json!({"zoom": 88}));
        let focus_chart = |window: &mut Window, cx: &mut App| {
            let surface = files
                .read(cx)
                .mermaid
                .as_ref()
                .expect("a chart")
                .surface
                .clone();
            surface.update(cx, |surface, cx| surface.focus(window, cx));
        };
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // Without a thread's project nothing can be saved, so the mode stays off.
            focus_chart(window, cx);
            window.press("cmd-shift-a", cx);
            assert!(!files.read(cx).annotations.annotating, "no project yet");
            files.update(cx, |files, cx| {
                files.sync_annotations(Vec::new(), Default::default(), true, cx)
            });
            window.click("files-mermaid-annotations", cx);
            assert!(
                files.read(cx).annotations.queue_open,
                "the button opens the queue"
            );
            window.render_frame(cx);
            window.click("annotations-annotate-row", cx);
            assert!(
                files.read(cx).annotations.annotating,
                "the switch turns the mode on"
            );
            window.render_frame(cx);
            assert!(
                window.try_find("files-mermaid-annotating").is_some(),
                "the banner shows"
            );
        })
        .unwrap();

        report(
            cx,
            &files,
            serde_json::json!({"annotate": {"x": 300, "y": 120, "sx": 140, "sy": 260,
                "step": {"index": 1, "label": "200 OK"}, "lane": {"title": "Gateway"}}}),
        );
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let card = window.find("annotation-pin-composer").bounds();
            let viewport = window.find("file-preview-viewport").bounds();
            assert!(
                card.left() > viewport.left() + px(140.0),
                "the card sits beside the pin"
            );
            let detected = files.read(cx).annotations.pending_pin.as_ref();
            let detected = detected
                .and_then(|pin| pin.detected.clone())
                .expect("a step");
            assert_eq!(detected.element, "Step 2 · 200 OK");
            assert_eq!(
                detected.element_path.as_deref(),
                Some("docs/flows/tool/sync.mmd:7")
            );
            window.input("Name the tool", cx);
            window.press("enter", cx);
        })
        .unwrap();
        let (capture, reply) = match actions.borrow_mut().pop() {
            Some(AnnotationAction::Create { capture, reply }) => (capture, reply.expect("a reply")),
            other => panic!("expected a pin, got {other:?}"),
        };
        assert_eq!(capture.comment, "Name the tool");
        assert_eq!(
            capture.url.as_deref(),
            Some("conn-file:docs/flows/tool/sync.mmd")
        );
        assert_eq!(capture.element.as_deref(), Some("Step 2 · 200 OK"));
        assert_eq!(
            capture.element_path.as_deref(),
            Some("docs/flows/tool/sync.mmd:7")
        );
        assert!(capture.id.starts_with("diagram-ann-"), "{}", capture.id);
        let metadata = capture.metadata.clone().expect("metadata");
        assert_eq!(metadata["connDiagram"]["command"], "tool:sync");
        assert_eq!(metadata["connDiagram"]["step"]["source"], "B-->>A: 200 OK");

        // The server saved it: the card closes and the pin joins the file's pins.
        let saved: conn_state::AnnotationRecord = serde_json::from_value(serde_json::json!({
            "id": capture.id, "comment": capture.comment, "url": capture.url,
            "metadata": capture.metadata, "projectId": "p", "number": 1, "revision": 1,
            "status": "todo", "hasScreenshot": false, "createdAt": "2026-12-11T12:00:00Z",
        }))
        .expect("a record");
        // Another click starts the next pin before the server answers: the answer must not
        // close that pin's card.
        report(
            cx,
            &files,
            serde_json::json!({"annotate": {"x": 10, "y": 20, "sx": 60, "sy": 300}}),
        );
        cx.update(|cx| reply.send(Ok(saved), cx));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("annotation-pin-composer").is_some(),
                "the next pin keeps its card"
            );
            let files_ref = files.read(cx);
            assert!(!files_ref.annotations.saving, "the next pin is not saving");
            let (path, _) = files_ref.diagram_file().expect("a drawn chart");
            let pins = mermaid::pins(
                &files_ref.annotations.annotations,
                &files_ref.annotations.claimers,
                path,
                true,
            );
            assert_eq!(pins.as_array().map(Vec::len), Some(1), "{pins}");
            // Escape drops the next pin, then leaves the mode, and the page is told;
            // Cmd+Shift+A turns it on again.
            focus_chart(window, cx);
            window.press("escape", cx);
            assert!(
                files.read(cx).annotations.pending_pin.is_none(),
                "escape drops the pin"
            );
            assert!(files.read(cx).annotations.annotating, "the mode stays");
            window.press("escape", cx);
            assert!(
                !files.read(cx).annotations.annotating,
                "escape ends the mode"
            );
            window.press("cmd-shift-a", cx);
            assert!(
                files.read(cx).annotations.annotating,
                "the shortcut turns it on"
            );
            // Showing the source leaves the chart, and with it annotation mode.
            window.click("files.preview-render", cx);
            window.render_frame(cx);
            window.click("files.preview-render", cx);
            window.render_frame(cx);
            assert!(
                !files.read(cx).annotations.annotating,
                "a new page starts outside the mode"
            );
        })
        .unwrap();
        // A click reported outside annotation mode opens nothing.
        report(cx, &files, serde_json::json!({"zoom": 90}));
        report(
            cx,
            &files,
            serde_json::json!({"annotate": {"x": 1, "y": 2, "sx": 3, "sy": 4}}),
        );
        cx.update(|cx| {
            assert!(
                files.read(cx).annotations.pending_pin.is_none(),
                "mode is off"
            )
        });
    }

    #[gpui_kit::test]
    fn mermaid_mode_follows_other_diagrams_and_leaves_markdown_alone(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let source = "sequenceDiagram\nparticipant A\nA->>A: hello";
        let (window, files) = open_panel(cx, "first.MMD", source);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Preview Mermaid").is_some());
            window.click("files.preview-render", cx);
            assert!(files.read(cx).mermaid.is_some());
            files.update(cx, |files, cx| {
                files.present(loaded("readme.md", "# hello"), cx)
            });
            window.render_frame(cx);
            assert!(files.read(cx).mermaid.is_none());
            assert!(window.try_find_by_label("Preview Markdown").is_some());
            files.update(cx, |files, cx| {
                files.present(loaded("next.MERMAID", source), cx)
            });
            window.render_frame(cx);
            assert!(window.try_find_by_label("Show source").is_some());
            window.click("files.preview-render", cx);
            assert!(files.read(cx).mermaid.is_none());
            assert!(window.try_find_by_label("Preview Mermaid").is_some());
        })
        .unwrap();
    }

    /// A drawn chart gets its title in the top-left corner and a zoom group beside the action
    /// group, all in one row and one style. The zoom level follows the page; a narrow pane
    /// shortens the title, not the controls; code mode shows neither.
    #[gpui_kit::test]
    fn mermaid_title_and_zoom_float_with_the_file_controls(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let source =
            "sequenceDiagram\n%% kind: tool.sync\n%% status: draft\nparticipant A\nA->>A: hi";
        // What the page reports. Its events reach the panel once the update that sent them ends.
        let report = |cx: &mut TestAppContext, files: &Entity<FilesPanel>, message| {
            cx.update(|cx| {
                let view = files.read(cx).mermaid.as_ref().expect("a drawn chart");
                view.surface
                    .clone()
                    .update(cx, |_, cx| cx.emit(SurfaceEvent::Message(message)));
            });
        };
        let (window, files) = open_panel(cx, "docs/flows/tool/sync.mmd", source);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("files.preview-render", cx);
            window.render_frame(cx);
            // Nothing shows before the page has drawn the chart.
            assert!(window.try_find("files-mermaid-zoom").is_none());
            assert!(window.try_find("files-mermaid-title").is_none());
        })
        .unwrap();

        report(cx, &files, serde_json::json!({"zoom": 88}));
        let (wide_title, wide_zoom) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let viewport = window.find("file-preview-viewport").bounds();
                let title = window.find("files-mermaid-title").bounds();
                let zoom = window.find("files-mermaid-zoom").bounds();
                let actions = window.find("files-file-controls").bounds();
                assert_eq!(actions.top(), viewport.top() + px(TOOLBAR_PAD_PX));
                assert_eq!(actions.right(), viewport.right() - px(TOOLBAR_PAD_PX));
                assert_eq!(title.left(), viewport.left() + px(TOOLBAR_PAD_PX));
                assert_eq!(zoom.right(), actions.left() - px(CONTROL_GROUP_GAP_PX));
                for group in [title, zoom] {
                    assert_eq!(group.top(), actions.top());
                    assert_eq!(group.size.height, actions.size.height);
                }
                let more = window.find_by_label("More actions").bounds();
                for label in ["Zoom out", "Zoom in", "Fit diagram"] {
                    let button = window.find_by_label(label).bounds();
                    assert_eq!(button.size, more.size, "{label}");
                    assert!(zoom.contains(&button.origin), "{label}");
                    assert_eq!(button.center().y, more.center().y, "{label}");
                }
                assert!(window.try_find_by_label("Flow tool.sync, draft").is_some());
                assert!(window.try_find("files-mermaid-status").is_some());
                assert!(window.try_find_by_label("Zoom 88%").is_some());
                (title.size.width, zoom.size.width)
            })
            .unwrap();

        // Pinch, scroll and keys zoom in the page; it reports each new level. Junk is ignored.
        report(cx, &files, serde_json::json!({"zoom": 120}));
        report(cx, &files, serde_json::json!({"zoom": "lots"}));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find_by_label("Zoom 120%").is_some());
            // A zoom button leaves the preview and the file menu as they are.
            window.click("files-mermaid-fit", cx);
            assert!(files.read(cx).render_preview);
            assert!(files.read(cx).row_menu.is_none());
            window.click("files.preview-render", cx);
            window.render_frame(cx);
            assert!(window.try_find("files-mermaid-zoom").is_none());
            assert!(window.try_find("files-mermaid-title").is_none());
            assert!(window.try_find_by_label("Preview Mermaid").is_some());
        })
        .unwrap();

        // A narrow pane drops parts of the title, then the title, then the zoom group. The
        // action group always stays whole and in place.
        let narrow = |cx: &mut TestAppContext, width: f32| {
            let (window, files) = open_panel_with(
                cx,
                "docs/flows/tool/sync.mmd",
                source,
                gpui_kit::WindowOptions {
                    window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                        gpui_kit::Point::default(),
                        gpui_kit::size(px(width), px(400.0)),
                    ))),
                    ..Default::default()
                },
            );
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.click("files.preview-render", cx);
            })
            .unwrap();
            report(cx, &files, serde_json::json!({"zoom": 30}));
            window
        };
        let window = narrow(cx, 360.0);
        cx.update_window(window, |_, window, cx| {
            // Each frame measures the room; the row settles within a few.
            for _ in 0..4 {
                window.render_frame(cx);
            }
            let viewport = window.find("file-preview-viewport").bounds();
            let title = window.find("files-mermaid-title").bounds();
            let zoom = window.find("files-mermaid-zoom").bounds();
            let actions = window.find("files-file-controls").bounds();
            // The review status goes first, so the kind keeps its room.
            assert!(window.try_find("files-mermaid-status").is_none());
            assert!(window.try_find_by_label("Flow tool.sync, draft").is_some());
            assert_eq!(actions.right(), viewport.right() - px(TOOLBAR_PAD_PX));
            assert_eq!(zoom.right(), actions.left() - px(CONTROL_GROUP_GAP_PX));
            assert_eq!(zoom.size.width, wide_zoom);
            assert_eq!(title.left(), viewport.left() + px(TOOLBAR_PAD_PX));
            assert!(title.right() <= zoom.left() - px(CONTROL_GROUP_GAP_PX));
            assert!(title.size.width < wide_title);
            assert!(title.size.width >= px(TITLE_MIN_PX));
        })
        .unwrap();

        // Beside the open file explorer the preview can be narrower than both groups.
        let window = narrow(cx, 200.0);
        cx.update_window(window, |_, window, cx| {
            for _ in 0..6 {
                window.render_frame(cx);
            }
            let viewport = window.find("file-preview-viewport").bounds();
            let actions = window.find("files-file-controls").bounds();
            assert!(window.try_find("files-mermaid-title").is_none());
            assert!(window.try_find("files-mermaid-zoom").is_none());
            assert_eq!(actions.right(), viewport.right() - px(TOOLBAR_PAD_PX));
            assert!(actions.left() >= viewport.left() + px(TOOLBAR_PAD_PX));
            assert!(window.find_by_label("More actions").bounds().right() <= viewport.right());
        })
        .unwrap();
    }

    /// The row settles at every width: no part comes back on one frame and goes the next.
    #[gpui_kit::test]
    fn mermaid_chrome_settles_at_every_narrow_width(cx: &mut TestAppContext) {
        let source =
            "sequenceDiagram\n%% kind: tool.sync\n%% status: draft\nparticipant A\nA->>A: hi";
        for width in 200..=520 {
            let (window, files) = open_panel_with(
                cx,
                "docs/flows/tool/sync.mmd",
                source,
                gpui_kit::WindowOptions {
                    window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds::new(
                        gpui_kit::Point::default(),
                        gpui_kit::size(px(width as f32), px(300.0)),
                    ))),
                    ..Default::default()
                },
            );
            cx.update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.click("files.preview-render", cx);
            })
            .unwrap();
            cx.update(|cx| {
                let view = files.read(cx).mermaid.as_ref().expect("a drawn chart");
                view.surface.clone().update(cx, |_, cx| {
                    cx.emit(SurfaceEvent::Message(serde_json::json!({"zoom": 30})));
                });
            });
            cx.update_window(window, |_, window, cx| {
                let dropped = |cx: &App| files.read(cx).mermaid.as_ref().unwrap().fit.dropped.get();
                for _ in 0..6 {
                    window.render_frame(cx);
                }
                let settled = dropped(cx);
                for _ in 0..3 {
                    window.render_frame(cx);
                    assert_eq!(dropped(cx), settled, "the row flips at {width}px");
                }
                window.remove_window();
            })
            .unwrap();
        }
    }

    /// A narrow row drops the status, then "Flow", then a title too short to read, then the
    /// zoom group, and takes each back only with room for it, so it never flips between frames.
    #[test]
    fn mermaid_chrome_drops_parts_in_order_and_takes_them_back_with_room() {
        let fit = ChromeFit::default();
        fit.room[0].set(px(58.0));
        fit.room[1].set(px(50.0));
        fit.room[3].set(px(135.0));
        fit.title_width.set(px(120.0));
        assert!(!fit.measure(px(20.0)), "room left: everything stays");
        assert!(
            fit.measure(px(0.0)),
            "the kind is cut short: the status goes"
        );
        assert!(fit.measure(px(0.0)), "still short: \"Flow\" goes");
        assert!(!fit.measure(px(0.0)), "a readable kind stays");
        fit.title_width.set(px(TITLE_MIN_PX - 1.0));
        assert!(fit.measure(px(0.0)), "too short to read: the title goes");
        assert!(
            fit.measure(px(0.0)),
            "the groups overflow: the zoom group goes"
        );
        assert!(!fit.measure(px(0.0)), "the action group always stays");
        assert_eq!(fit.dropped.get(), 4);
        assert!(
            !fit.measure(px(135.0)),
            "the zoom group needs a pixel to spare"
        );
        assert!(fit.measure(px(136.0)));
        assert!(
            !fit.measure(px(TITLE_MIN_PX)),
            "the title needs its readable width"
        );
        assert!(fit.measure(px(TITLE_MIN_PX + CONTROL_GROUP_GAP_PX + 1.0)));
        fit.title_width.set(px(TITLE_MIN_PX + 1.0));
        // Showing it leaves 1px, so the next frame keeps it.
        assert!(!fit.measure(px(1.0)));
        assert!(fit.measure(px(51.0)), "room for \"Flow\"");
        assert!(fit.measure(px(60.0)), "room for the status");
        assert_eq!(fit.dropped.get(), 0);
    }

    /// Word wrap and Markdown preview belong to the user, not to a file: they carry over to
    /// the next file and, saved to disk, to the next run.
    #[gpui_kit::test]
    fn markdown_preview_and_word_wrap_are_global_and_saved(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let saved =
            std::env::temp_dir().join(format!("conn-files-view-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&saved);
        let (window, files) = open_panel(cx, "a.md", "# A\n");
        cx.update_window(window, |_, window, cx| {
            files.update(cx, |files, _| files.prefs_path = Some(saved.clone()));
            window.render_frame(cx);
            assert!(!files.read(cx).render_preview);
            window.click("files.preview-render", cx);
            assert!(files.read(cx).render_preview);

            // Another Markdown file opens in preview; a Rust file has no preview to carry.
            files.update(cx, |files, cx| files.present(loaded("b.md", "# B\n"), cx));
            assert!(files.read(cx).render_preview);
            files.update(cx, |files, cx| {
                files.present(loaded("main.rs", "fn main() {}\n"), cx)
            });
            window.render_frame(cx);
            assert!(window.try_find_by_label("Preview Markdown").is_none());
            files.update(cx, |files, cx| files.present(loaded("c.md", "# C\n"), cx));
            window.render_frame(cx);
            assert!(files.read(cx).render_preview);
            assert!(window.try_find_by_label("Show source").is_some());

            // Word wrap applies to every file the same way.
            files.update(cx, |files, cx| {
                files.present(loaded("main.rs", "fn main() {}\n"), cx)
            });
            window.render_frame(cx);
            assert!(!files.read(cx).prefs.word_wrap);
            window.click("files-preview-wrap-btn", cx);
            assert!(files.read(cx).prefs.word_wrap);
            files.update(cx, |files, cx| {
                files.present(loaded("lib.rs", "pub fn f() {}\n"), cx)
            });
            window.render_frame(cx);
            assert!(files.read(cx).prefs.word_wrap);
            assert!(window.try_find_by_label("Disable word wrap").is_some());
        })
        .unwrap();

        // A fresh panel (the next run) reads both choices back.
        let (window, restarted) = open_panel(cx, "d.md", "# D\n");
        cx.update_window(window, |_, _, cx| {
            restarted.update(cx, |files, cx| {
                files.prefs_path = Some(saved.clone());
                files.reload_prefs();
                assert!(files.prefs.word_wrap && files.prefs.markdown_preview);
                files.present(loaded("e.md", "# E\n"), cx);
                assert!(files.render_preview);
            });
        })
        .unwrap();
        let _ = std::fs::remove_file(&saved);
    }

    /// "More actions" opens the file actions; no external editor is among them.
    #[gpui_kit::test]
    fn more_actions_menu_has_no_external_editors(cx: &mut TestAppContext) {
        use gpui_kit::test::TestQueryExt as _;
        let root = std::env::temp_dir().join(format!("conn-files-menu-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.md"), "# Notes\n").unwrap();
        let (window, files) = open_panel(cx, "notes.md", "# Notes\n");
        cx.update_window(window, |_, window, cx| {
            files.update(cx, |files, _| {
                files.workspace_root = Some(root.to_string_lossy().into_owned());
            });
            window.render_frame(cx);
            window.click("files-preview-more-btn", cx);
            window.render_frame(cx);
            for label in [
                "Open",
                "Reveal in Finder",
                "Copy relative path",
                "Copy full path",
                "Copy mention",
                "Add to chat",
            ] {
                assert!(window.try_find_by_label(label).is_some(), "{label}");
            }
            for editor in ["Cursor", "VS Code", "Zed"] {
                for verb in ["Open with", "Open in"] {
                    let label = format!("{verb} {editor}");
                    assert!(window.try_find_by_label(&label).is_none(), "{label}");
                }
            }
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[gpui_kit::test]
    fn walkthrough_highlight_preserves_selection_and_rejects_stale_lines(cx: &mut TestAppContext) {
        let (window, files) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, window, cx);
                    files.showing_preview = true;
                    files.preview = PreviewState::Loaded {
                        path: "docs/first.txt".into(),
                        raw_contents: "first\nsecond\nthird".into(),
                        truncated: false,
                    };
                    files
                })
            })
            .unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert!(files.read(cx).selected_source(cx).is_none());
            let editor = files.read(cx).editor.clone().unwrap();
            editor.update(cx, |e, cx| e.set_selected_range(6..12, cx));
            for (excerpt, matches) in [("third", true), ("changed", false)] {
                let (done, mut reply) = tokio::sync::oneshot::channel();
                files.update(cx, |p, cx| {
                    p.reveal = Some(PendingReveal {
                        lines: SourceLines {
                            start_line: 3,
                            end_line: 3,
                        },
                        excerpt: Some(excerpt.into()),
                        done,
                    });
                    cx.notify();
                });
                window.render_frame(cx);
                assert_eq!(reply.try_recv().unwrap().is_ok(), matches);
                assert_eq!(files.read(cx).selected_source(cx).unwrap().text, "second");
            }
            assert_eq!(
                files.read(cx).highlight.as_ref().unwrap().get_ranges(cx),
                vec![13..18]
            );
            // A second link into the open file moves the tint instead of adding one.
            let previous = files.read(cx).highlight.clone().unwrap();
            let (done, mut reply) = tokio::sync::oneshot::channel();
            files.update(cx, |p, cx| {
                p.reveal = Some(PendingReveal {
                    lines: SourceLines {
                        start_line: 1,
                        end_line: 2,
                    },
                    excerpt: None,
                    done,
                });
                cx.notify();
            });
            window.render_frame(cx);
            assert!(reply.try_recv().unwrap().is_ok());
            assert!(previous.get_ranges(cx).is_empty());
            assert_eq!(
                files.read(cx).highlight.as_ref().unwrap().get_ranges(cx),
                vec![0..12]
            );
            let (done, mut reply) = tokio::sync::oneshot::channel();
            files.update(cx, |p, cx| {
                p.pending_path = Some("docs/other.txt".into());
                p.reveal = Some(PendingReveal {
                    lines: SourceLines {
                        start_line: 2,
                        end_line: 2,
                    },
                    excerpt: Some("new definition".into()),
                    done,
                });
                cx.notify();
            });
            window.render_frame(cx);
            assert!(matches!(
                reply.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ));
            assert_eq!(files.read(cx).held_file(), Some("docs/first.txt"));
            assert_eq!(
                files.read(cx).selected_source(cx).unwrap().path,
                "docs/first.txt"
            );
            files.update(cx, |p, cx| {
                let path = p.pending_path.take().unwrap();
                p.present(
                    PreviewState::Loaded {
                        path,
                        raw_contents: "first\nnew definition".into(),
                        truncated: false,
                    },
                    cx,
                );
            });
            window.render_frame(cx);
            let destination = files.read(cx).editor.as_ref().unwrap().read(cx);
            assert!(destination.line_height().is_some());
            window.render_frame(cx);
            assert!(reply.try_recv().unwrap().is_ok());
            files.update(cx, |p, cx| p.reset_preview(cx));
            assert!(files.read(cx).selected_source(cx).is_none());
        })
        .unwrap();
    }
}

#[cfg(test)]
mod php_navigation_tests {
    use super::*;
    use conn_client::{Connection, Credential, ServerConfig};
    use conn_contract::source::{DefinitionRequest, DefinitionTarget, SourceLines, SourceLocation};
    use gpui_kit::{Modifiers, TestAppContext, VisualTestContext, point, px};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    type RecordedRequest = (String, DefinitionRequest);
    type MockResponder =
        Arc<dyn Fn(&str, &DefinitionRequest) -> (&'static str, String) + Send + Sync>;

    struct MockDefinitionServer {
        conn: Connection,
        _events: tokio::sync::mpsc::Receiver<conn_client::ClientEvent>,
        requests: mpsc::Receiver<RecordedRequest>,
        _rt: tokio::runtime::Runtime,
    }

    impl MockDefinitionServer {
        fn start(responder: MockResponder) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let addr = listener.local_addr().expect("mock addr");
            let (tx, rx) = mpsc::channel::<RecordedRequest>();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let tx = tx.clone();
                    let responder = Arc::clone(&responder);
                    std::thread::spawn(move || {
                        let _ = handle_http_connection(stream, &tx, &responder);
                    });
                }
            });
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            let base_url = url::Url::parse(&format!("http://{addr}/")).expect("base url");
            let (conn, events) = Connection::start(
                ServerConfig {
                    http_base_url: base_url,
                    credential: Credential::Bearer("test-token".to_owned()),
                },
                rt.handle(),
            );
            // This mock only serves HTTP `/api/files/definition`; close the WS driver so
            // speculative `projects.readFile` RPCs fail fast instead of waiting on WS reconnect.
            conn.close();
            Self {
                conn,
                _events: events,
                requests: rx,
                _rt: rt,
            }
        }

        fn recv_request(&self, cx: &mut VisualTestContext) -> RecordedRequest {
            for _ in 0..200 {
                cx.run_until_parked();
                if let Ok(req) = self.requests.try_recv() {
                    return req;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for definition request");
        }

        fn assert_no_request(&self, cx: &mut VisualTestContext) {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(30));
            cx.run_until_parked();
            if let Ok(unexpected) = self.requests.try_recv() {
                panic!("unexpected definition request: {unexpected:?}");
            }
        }
    }

    impl Drop for MockDefinitionServer {
        fn drop(&mut self) {
            self.conn.close();
        }
    }

    fn handle_http_connection(
        mut stream: std::net::TcpStream,
        tx: &mpsc::Sender<RecordedRequest>,
        responder: &MockResponder,
    ) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]);
        let mut lines = header_text.lines();
        let request_line = lines.next().unwrap_or_default();
        let target = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        let content_length = lines
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body_bytes = &buf[header_end..buf.len().min(header_end + content_length)];
        let (status, response_body) = if target.starts_with("/api/files/definition") {
            let parsed: DefinitionRequest =
                serde_json::from_slice(body_bytes).expect("parse DefinitionRequest");
            let response = responder(&target, &parsed);
            let _ = tx.send((target, parsed));
            response
        } else {
            ("404 Not Found", "{}".to_owned())
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        stream.write_all(reply.as_bytes())?;
        stream.flush()
    }

    fn mount_php_panel(
        cx: &mut TestAppContext,
        conn: Connection,
        raw_contents: String,
    ) -> (
        VisualTestContext,
        Entity<FilesPanel>,
        Arc<Mutex<Vec<SourceLocation>>>,
    ) {
        let events = Arc::new(Mutex::new(Vec::<SourceLocation>::new()));
        let events_sub = Arc::clone(&events);
        let (window, files) = cx.update(|cx| {
            gpui_kit::init(cx);
            let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
            let (window, files) = gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut files = FilesPanel::new(tokens, None, window, cx);
                    files.connection = Some(conn);
                    files.thread = Some("thread-1".into());
                    files.workspace_root = Some("/workspace".into());
                    files.showing_preview = true;
                    files.preview = PreviewState::Loaded {
                        path: "app/Http/OrderController.php".into(),
                        raw_contents,
                        truncated: false,
                    };
                    files
                })
            })
            .expect("open window");
            cx.subscribe(&files, move |_, event: &FilesEvent, _| {
                if let FilesEvent::Definition(location) = event {
                    events_sub.lock().expect("lock").push(location.clone());
                }
            })
            .detach();
            (window, files)
        });
        let mut visual = VisualTestContext::from_window(window, cx);
        visual.update(|window, cx| window.draw(cx).clear(cx));
        (visual, files, events)
    }

    fn wait_until(visual: &mut VisualTestContext, check: impl Fn(&mut VisualTestContext) -> bool) {
        for _ in 0..200 {
            visual.run_until_parked();
            if check(visual) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("condition did not become true within timeout");
    }

    #[gpui_kit::test]
    fn php_multiline_cmd_hover_click_and_passive_method_prefetch(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let source = concat!(
            "<?php\n",
            "use App\\Models\\Invoice;\n",
            "class OrderController {\n",
            "    public function show(Invoice $invoice) {\n",
            "        return $invoice->total();\n",
            "    }\n",
            "}\n",
        )
        .to_owned();
        let invoice_offset = source.find("Invoice $invoice").expect("Invoice offset");
        let total_offset = source.find("total()").expect("total offset");
        let whitespace_offset = source.find("    public").expect("indent offset");

        let server = MockDefinitionServer::start(Arc::new(|_target, req| {
            let target = match req.query.line {
                4 => DefinitionTarget {
                    path: "app/Models/Invoice.php".into(),
                    lines: SourceLines {
                        start_line: 12,
                        end_line: 12,
                    },
                },
                5 => DefinitionTarget {
                    path: "app/Models/Invoice.php".into(),
                    lines: SourceLines {
                        start_line: 34,
                        end_line: 34,
                    },
                },
                other => panic!("unexpected line {other}: {req:?}"),
            };
            (
                "200 OK",
                serde_json::to_string(&vec![target]).expect("json"),
            )
        }));

        let (mut visual, files, emitted) = mount_php_panel(cx, server.conn.clone(), source);
        let editor = files.read_with(&visual, |panel, _| {
            panel.editor.clone().expect("editor created")
        });

        let (ws_bounds, invoice_first, invoice_mid, total_bounds) =
            editor.read_with(&visual, |ed, _| {
                (
                    ed.range_to_bounds(&(whitespace_offset..whitespace_offset + 2))
                        .expect("whitespace bounds"),
                    ed.range_to_bounds(&(invoice_offset..invoice_offset + 1))
                        .expect("Invoice first char bounds"),
                    ed.range_to_bounds(&(invoice_offset + 3..invoice_offset + 4))
                        .expect("Invoice mid char bounds"),
                    ed.range_to_bounds(&(total_offset..total_offset + 5))
                        .expect("total bounds"),
                )
            });

        // 1. Cmd-hovering whitespace on line 4 sends zero requests.
        visual.simulate_mouse_move(ws_bounds.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(200));
        server.assert_no_request(&mut visual);

        // 2. Cmd-hovering `Invoice` on line 4 (past line 1 + with line-number gutter)
        //    fires one debounced `mode=hover` lookup at exact line 4, column 26.
        visual.simulate_mouse_move(invoice_first.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, req) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        assert_eq!(req.query.line, 4);
        assert_eq!(req.query.column, 26);

        wait_until(&mut visual, |v| {
            files.read_with(v, |p, _| p.definition_lookup.is_some())
        });

        // 3. Moving across another character of the same identifier sends zero extra requests.
        visual.simulate_mouse_move(invoice_mid.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(150));
        server.assert_no_request(&mut visual);

        // 4. Cmd-clicking the hovered identifier opens it exactly once with no range_error.
        visual.simulate_click(invoice_mid.center(), Modifiers::command());
        visual.run_until_parked();
        let definitions = emitted.lock().expect("lock").clone();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].path, "app/Models/Invoice.php");
        assert_eq!(
            definitions[0].lines,
            Some(SourceLines {
                start_line: 12,
                end_line: 12,
            })
        );
        files.read_with(&visual, |panel, _| {
            assert!(panel.range_error.is_none());
        });

        // 5. Plain hover (no Cmd) on a non-method-call sends zero requests.
        visual.simulate_mouse_move(invoice_first.center(), None, Modifiers::default());
        visual.executor().advance_clock(Duration::from_millis(300));
        server.assert_no_request(&mut visual);

        // 6. Plain hover (no Cmd) on `$invoice->total()` triggers passive `mode=hover` prefetch.
        visual.simulate_mouse_move(total_bounds.center(), None, Modifiers::default());
        visual.executor().advance_clock(Duration::from_millis(160));
        visual.run_until_parked();
        visual.executor().advance_clock(Duration::from_millis(60));
        let (target, req) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        assert_eq!(req.query.line, 5);
        assert_eq!(req.query.column, 26);
    }

    #[gpui_kit::test]
    fn php_scrolled_immediate_cmd_click_hover_errors_and_modifier_release(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let mut source = String::from("<?php\n");
        for i in 2..=44 {
            source.push_str(&format!("// padding line {i}\n"));
        }
        let target_line = "        return $repo->findOrder();\n";
        let find_offset = source.len() + target_line.find("findOrder").expect("findOrder");
        source.push_str(target_line);
        let error_line = "        return MissingClass::make();\n";
        let missing_offset = source.len() + error_line.find("MissingClass").expect("MissingClass");
        source.push_str(error_line);
        for i in 47..=70 {
            source.push_str(&format!("// trailing line {i}\n"));
        }

        let server = MockDefinitionServer::start(Arc::new(|_target, req| {
            if req.query.line == 45 {
                let target = DefinitionTarget {
                    path: "app/Repositories/OrderRepository.php".into(),
                    lines: SourceLines {
                        start_line: 88,
                        end_line: 88,
                    },
                };
                (
                    "200 OK",
                    serde_json::to_string(&vec![target]).expect("json"),
                )
            } else {
                (
                    "500 Internal Server Error",
                    r#"{"error":"lsp failed"}"#.to_owned(),
                )
            }
        }));

        let (mut visual, files, emitted) = mount_php_panel(cx, server.conn.clone(), source);
        let editor = files.read_with(&visual, |panel, _| {
            panel.editor.clone().expect("editor created")
        });

        // Scroll far down past the first viewport so lines 45-46 are visible.
        editor.update(&mut visual, |ed, cx| {
            let height = ed.line_height().expect("line height after draw");
            ed.set_scroll_offset(point(px(0.0), -height * 40.0), cx);
        });
        visual.update(|window, cx| window.draw(cx).clear(cx));

        let (find_bounds, missing_first, missing_mid) = editor.read_with(&visual, |ed, _| {
            (
                ed.range_to_bounds(&(find_offset..find_offset + 9))
                    .expect("scrolled findOrder bounds"),
                ed.range_to_bounds(&(missing_offset..missing_offset + 1))
                    .expect("scrolled MissingClass first char"),
                ed.range_to_bounds(&(missing_offset + 5..missing_offset + 6))
                    .expect("scrolled MissingClass mid char"),
            )
        });

        // 1. Immediate Cmd-click on scrolled line 45 (no prior hover) sends `mode=first`
        //    at exact line 45, column 23 and emits `FilesEvent::Definition`.
        visual.simulate_click(find_bounds.center(), Modifiers::command());
        let (target, req) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=first");
        assert_eq!(req.query.line, 45);
        assert_eq!(req.query.column, 23);

        wait_until(&mut visual, |_| !emitted.lock().expect("lock").is_empty());
        let definitions = emitted.lock().expect("lock").clone();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].path, "app/Repositories/OrderRepository.php");
        assert_eq!(
            definitions[0].lines,
            Some(SourceLines {
                start_line: 88,
                end_line: 88,
            })
        );

        // 2. Cmd-hovering a symbol whose server lookup errors does NOT leave a sticky
        //    `range_error` banner and caches the miss so moving within the identifier
        //    sends zero additional requests.
        visual.simulate_mouse_move(missing_first.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, req) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        assert_eq!(req.query.line, 46);
        assert_eq!(req.query.column, 16);

        wait_until(&mut visual, |v| {
            files.read_with(v, |p, _| p.definition_lookup.is_some())
        });
        files.read_with(&visual, |panel, _| {
            assert!(
                panel.range_error.is_none(),
                "hover errors must not show a sticky range_error banner"
            );
        });
        visual.simulate_mouse_move(missing_mid.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(150));
        server.assert_no_request(&mut visual);

        // 3. Releasing Cmd clears both `definition_lookup` and `EditorState` hover state.
        visual.simulate_mouse_move(find_bounds.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, _) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        wait_until(&mut visual, |v| {
            files.read_with(v, |p, _| p.definition_lookup.is_some())
        });

        files.update_in(&mut visual, |panel, window, cx| {
            panel.php_modifiers_changed(Modifiers::default(), window, cx);
        });
        visual.run_until_parked();
        files.read_with(&visual, |panel, _| {
            assert!(panel.definition_lookup.is_none());
        });
        // Plain click after releasing Cmd must not jump to a definition.
        visual.simulate_click(find_bounds.center(), Modifiers::default());
        visual.run_until_parked();
        assert_eq!(emitted.lock().expect("lock").len(), 1);

        // 4. Right-clicking on an erroring symbol or resolving symbol (to open the context menu)
        //    must send zero definition requests and never write a sticky `range_error`.
        for pos in [missing_first.center(), find_bounds.center()] {
            visual.simulate_mouse_down(pos, MouseButton::Right, Modifiers::default());
            visual.simulate_mouse_up(pos, MouseButton::Right, Modifiers::default());
            visual.executor().advance_clock(Duration::from_millis(150));
            server.assert_no_request(&mut visual);
            files.read_with(&visual, |panel, _| {
                assert!(panel.range_error.is_none());
                assert!(!panel.suppress_right_click_definition);
            });
        }

        // 5. Cmd+Shift hover sends zero requests; Cmd+Shift click on an actively Cmd-hovered
        //    symbol clears hover state and does NOT jump.
        let cmd_shift = Modifiers {
            shift: true,
            ..Modifiers::command()
        };
        visual.simulate_mouse_move(find_bounds.center(), None, cmd_shift);
        visual.executor().advance_clock(Duration::from_millis(150));
        server.assert_no_request(&mut visual);

        visual.simulate_mouse_move(find_bounds.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, _) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        wait_until(&mut visual, |v| {
            files.read_with(v, |p, _| p.definition_lookup.is_some())
        });
        visual.simulate_click(find_bounds.center(), cmd_shift);
        visual.run_until_parked();
        assert_eq!(
            emitted.lock().expect("lock").len(),
            1,
            "Cmd+Shift click must not jump to definition"
        );

        // 6. A pure single Cmd-click on the same symbol jumps cleanly while reusing the 5s cache
        //    (zero extra HTTP requests).
        visual.simulate_click(find_bounds.center(), Modifiers::command());
        visual.run_until_parked();
        server.assert_no_request(&mut visual);
        assert_eq!(emitted.lock().expect("lock").len(), 2);

        // 7. Cmd-double-click (`click_count == 2`) must not jump to a definition.
        visual.simulate_mouse_move(find_bounds.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, _) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        wait_until(&mut visual, |v| {
            files.read_with(v, |p, _| p.definition_lookup.is_some())
        });
        visual.update(|window, cx| {
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: find_bounds.center(),
                    modifiers: Modifiers::command(),
                    click_count: 2,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui_kit::PlatformInput::MouseUp(gpui_kit::MouseUpEvent {
                    button: MouseButton::Left,
                    position: find_bounds.center(),
                    modifiers: Modifiers::command(),
                    click_count: 2,
                }),
                cx,
            );
        });
        visual.run_until_parked();
        assert_eq!(
            emitted.lock().expect("lock").len(),
            2,
            "Cmd-double-click must not jump to definition"
        );

        // 8. Moving the pointer out of the editor pane clears `last_hover_offset` and
        //    `last_hover_position` so pressing Cmd in another pane sends zero requests.
        visual.simulate_mouse_move(point(px(2.0), px(2.0)), None, Modifiers::default());
        visual.run_until_parked();
        files.read_with(&visual, |panel, _| {
            assert!(panel.last_hover_offset.is_none());
            assert!(panel.last_hover_position.is_none());
        });
        files.update_in(&mut visual, |panel, window, cx| {
            panel.php_modifiers_changed(Modifiers::secondary_key(cx), window, cx);
        });
        visual.executor().advance_clock(Duration::from_millis(150));
        server.assert_no_request(&mut visual);

        // 8b. Scrolling the editor under a stationary pointer clears hover state via
        //     `editor_subscription` observing `scroll_offset()` changes (even though
        //     `EditorState` stops wheel propagation) so pressing Cmd after scrolling sends zero
        //     stale requests.
        visual.simulate_mouse_move(find_bounds.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, _) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        wait_until(&mut visual, |v| {
            files.read_with(v, |p, _| p.last_hover_offset.is_some())
        });
        visual.update(|window, cx| {
            window.dispatch_event(
                gpui_kit::PlatformInput::Scroll(gpui_kit::ScrollEvent {
                    position: find_bounds.center(),
                    delta: gpui_kit::ScrollDelta::Lines(point(0.0, -3.0)),
                    modifiers: Modifiers::default(),
                    touch_phase: gpui_kit::TouchPhase::Moved,
                    source: gpui_kit::ScrollSource::default(),
                }),
                cx,
            );
        });
        visual.run_until_parked();
        files.read_with(&visual, |panel, _| {
            assert!(
                panel.last_hover_offset.is_none(),
                "scrolling must clear last_hover_offset"
            );
            assert!(
                panel.last_hover_position.is_none(),
                "scrolling must clear last_hover_position"
            );
            assert!(
                panel.definition_lookup.is_none(),
                "scrolling must cancel hover definition lookup"
            );
        });
        files.update_in(&mut visual, |panel, window, cx| {
            panel.php_modifiers_changed(Modifiers::secondary_key(cx), window, cx);
        });
        visual.executor().advance_clock(Duration::from_millis(150));
        server.assert_no_request(&mut visual);
        // Restore scroll offset so step 9's `find_bounds` sits back on line 45.
        editor.update(&mut visual, |ed, cx| {
            let height = ed.line_height().expect("line height");
            ed.set_scroll_offset(point(px(0.0), -height * 40.0), cx);
        });
        visual.update(|window, cx| window.draw(cx).clear(cx));

        // 9. Reloading an unchanged PHP file bumps `preview_generation` while reusing
        //    `self.editor`; Cmd-hover must continue resolving afterwards.
        let reloaded_source = files.read_with(&visual, |panel, _| match &panel.preview {
            PreviewState::Loaded { raw_contents, .. } => raw_contents.clone(),
            _ => panic!("expected loaded preview"),
        });
        let editor_before = files.read_with(&visual, |panel, _| {
            panel.editor.as_ref().expect("editor").entity_id()
        });
        files.update(&mut visual, |panel, cx| {
            panel.preview_generation = panel.preview_generation.wrapping_add(1);
            panel.definition_lookup = None;
            panel.present(
                PreviewState::Loaded {
                    path: "app/Http/OrderController.php".into(),
                    raw_contents: reloaded_source,
                    truncated: false,
                },
                cx,
            );
        });
        visual.run_until_parked();
        let editor_after = files.read_with(&visual, |panel, _| {
            panel.editor.as_ref().expect("editor").entity_id()
        });
        assert_eq!(
            editor_before, editor_after,
            "unchanged reload must reuse self.editor"
        );
        visual.simulate_mouse_move(find_bounds.center(), None, Modifiers::command());
        visual.executor().advance_clock(Duration::from_millis(120));
        let (target, req) = server.recv_request(&mut visual);
        assert_eq!(target, "/api/files/definition?mode=hover");
        assert_eq!(req.query.line, 45);
        assert_eq!(req.query.column, 23);
    }
}

#[cfg(test)]
mod preview_image_tests {
    use super::*;

    fn encode(picture: &image::RgbaImage, format: image::ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        picture
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("encode");
        bytes
    }

    /// A still picture past 4K is kept at 4K's pixel count, aspect intact; a smaller one keeps
    /// its size; an animated GIF keeps every frame.
    #[gpui_kit::test]
    fn previews_cap_huge_stills_and_keep_animation(cx: &mut gpui_kit::TestAppContext) {
        let svg = cx.update(|cx| cx.svg_renderer());
        let huge = encode(&image::RgbaImage::new(5120, 2880), image::ImageFormat::Png);
        let image = decode_preview_image(ImageFormat::Png, huge, svg.clone()).expect("decodes");
        let size = image.size(0);
        let (w, h) = (size.width.0 as u64, size.height.0 as u64);
        assert!(w * h <= MAX_PREVIEW_PIXELS, "{w}×{h}");
        assert_eq!((w, h), (3840, 2160));

        let small = encode(&image::RgbaImage::new(800, 600), image::ImageFormat::Png);
        let image = decode_preview_image(ImageFormat::Png, small, svg.clone()).expect("decodes");
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (800, 600));

        let mut gif = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
            for shade in [0_u8, 255] {
                let frame = image::RgbaImage::from_pixel(4, 4, image::Rgba([shade, 0, 0, 255]));
                encoder
                    .encode_frame(image::Frame::new(frame))
                    .expect("gif frame");
            }
        }
        let image = decode_preview_image(ImageFormat::Gif, gif, svg).expect("decodes");
        assert_eq!(image.frame_count(), 2, "an animated GIF still animates");
    }
}
