// The Files panel, ported from GPUI `panels/files.rs`, `files/navigator.rs` and `files/view_prefs.rs`.
// The "Files" tab draws the tree; each file opens as its own right-panel tab (Panel.tsx).
import {
  Fragment,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type ReactNode,
  type RefObject,
} from "react";
import { copyFeedText } from "../../../lab-ios/src/components/copyFeedText";
import { MarkdownText } from "../../../lab-ios/src/components/Markdown";
import { Icon, Tool } from "./Icon";
import { LabProjectContext } from "./LabProjectContext";
import { useLabChoice, writeChoice } from "./labState";
import { ZedFileIcon, ZedFolderIcon } from "./ZedIcon";
import {
  definitionFor,
  fileDocuments,
  fileImages,
  fileSources,
  type FileLocation,
  type FileSelection,
  iconShowcaseFiles,
} from "./filesFixture";
import "./FilesPanel.css";

export {
  walkthroughReveal,
  walkthroughStart,
  type FileLocation,
  type FileSelection,
} from "./filesFixture";

type Entry = { path: string; name: string; dir: boolean };

const parentOf = (path: string) => (path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : "");
const nameOf = (path: string) => path.split("/").at(-1)!;
function ancestors(path: string) {
  const parts = path.split("/");
  return parts.slice(1).map((_, i) => parts.slice(0, i + 1).join("/"));
}

const files = [...Object.keys(fileSources), ...Object.keys(fileImages), ...fileDocuments, ...iconShowcaseFiles];
const folders = new Set(files.flatMap(ancestors));
const collator = new Intl.Collator(undefined, { numeric: true, sensitivity: "base" });
const entries: Entry[] = [
  ...[...folders].map((path) => ({ path, name: nameOf(path), dir: true })),
  ...files.map((path) => ({ path, name: nameOf(path), dir: false })),
];
/** A folder's children: folders first, then by name (`compare_entries`, `breadcrumb_children`). */
function childrenOf(dir: string) {
  return entries
    .filter((entry) => parentOf(entry.path) === dir)
    .sort((a, b) => Number(b.dir) - Number(a.dir) || collator.compare(a.name, b.name));
}

type Row = Entry & { depth: number; expanded: boolean };
/** `FileTreeState::visible_rows`: expanded folders, or every match with its folders while searching. */
function visibleRows(expanded: ReadonlySet<string>, query: string) {
  const needle = query.trim().toLowerCase();
  const matches = needle ? entries.filter((e) => e.path.toLowerCase().includes(needle)) : [];
  const shown = new Set(matches.flatMap((e) => [e.path, ...ancestors(e.path)]));
  const rows: Row[] = [];
  const walk = (dir: string, depth: number) => {
    for (const entry of childrenOf(dir)) {
      if (needle && !shown.has(entry.path)) continue;
      const open = entry.dir && (needle ? matches.some((m) => m.path.startsWith(entry.path + "/")) : expanded.has(entry.path));
      rows.push({ ...entry, depth, expanded: open });
      if (open) walk(entry.path, depth + 1);
    }
  };
  walk("", 0);
  return rows;
}

type PreviewKind = "text" | "markdown" | "table" | "html" | "pdf" | "image";
function previewKind(path: string): PreviewKind {
  const ext = path.toLowerCase().split(".").at(-1);
  if (ext === "md" || ext === "mdx" || ext === "markdown") return "markdown";
  if (ext === "csv" || ext === "tsv") return "table";
  if (ext === "html" || ext === "htm") return "html";
  if (ext === "pdf") return "pdf";
  if (path in fileImages) return "image";
  return "text";
}
const hasRenderedView = (kind: PreviewKind) => kind === "markdown" || kind === "table";

/** Markdown preview and word wrap follow the user from file to file (`view_prefs.rs`). */
type ViewPrefs = { markdownPreview: boolean; wordWrap: boolean };
type NavigatorPrefs = { open: boolean; width: number };
function readStored<T>(key: string, fallback: T): T {
  try {
    return { ...fallback, ...(JSON.parse(localStorage.getItem(key) ?? "null") as Partial<T> | null) };
  } catch {
    return fallback;
  }
}
function store(key: string, value: unknown) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    /* Keep the choice in memory when storage is unavailable. */
  }
}
const viewKey = "conn.gpui-lab.files-view";
const navigatorKey = "conn.gpui-lab.files-navigator";
const NAVIGATOR_MIN = 160;
const NAVIGATOR_MAX = 560;

/** `file_path::mention`: a Markdown link to the workspace path. */
function mention(path: string) {
  const label = nameOf(path).replace(/[\\[\]]/g, "\\$&");
  return `[${label}](${path.split("/").map(encodeURIComponent).join("/").replaceAll("%5B", "[").replaceAll("%5D", "]")})`;
}
/** "Add to chat" puts the mention at the end of the composer's draft. */
function addToChat(text: string) {
  const composer = document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Message"]');
  if (!composer) return;
  const setValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!;
  const draft = composer.value;
  setValue.call(composer, draft && !/\s$/.test(draft) ? draft + " " + text : draft + text);
  composer.dispatchEvent(new Event("input", { bubbles: true }));
  composer.focus();
}

// Pierre Icons, the set on diffs.com/icons (see pierreIcons.ts).
function FileTypeIcon({ path }: { path: string; muted?: boolean }) {
  return (
    <span className="lf-file-icon">
      <ZedFileIcon path={path} />
    </span>
  );
}

/** A text selection can start inside a syntax span. Measure offsets within its source line. */
function sourcePoint(node: Node, offset: number, editor: HTMLElement) {
  const element = node.nodeType === Node.TEXT_NODE ? node.parentElement : (node as Element);
  const line = element?.closest<HTMLElement>("[data-source-line]");
  if (!line || !editor.contains(line)) return undefined;
  const prefix = document.createRange();
  prefix.selectNodeContents(line);
  prefix.setEnd(node, offset);
  return { line: Number(line.dataset.sourceLine), column: prefix.toString().length };
}
function readSelection(path: string, lines: string[], editor: HTMLElement): FileSelection | null {
  const browserSelection = window.getSelection();
  if (!browserSelection?.rangeCount || browserSelection.isCollapsed) return null;
  const range = browserSelection.getRangeAt(0);
  const a = sourcePoint(range.startContainer, range.startOffset, editor);
  const b = sourcePoint(range.endContainer, range.endOffset, editor);
  if (!a || !b) return null;
  const excerpt = lines.slice(a.line - 1, b.line);
  excerpt[excerpt.length - 1] = excerpt.at(-1)!.slice(0, b.column);
  excerpt[0] = excerpt[0]!.slice(a.column);
  const text = excerpt.join("\n");
  if (!text) return null;
  return { path, start: a.line, end: b.column === 0 && b.line > a.line ? b.line - 1 : b.line, text };
}

// Run the tokenizer once per opened fixture. Offset-preserving text nodes keep browser selections exact.
const syntax =
  /(?<comment>\/\/.*$|\/\*.*?\*\/)|(?<string>"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*')|(?<variable>\$[\w]+)|(?<keyword>\b(?:class|const|declare|else|extends|final|from|function|if|import|interface|let|namespace|new|private|public|readonly|return|type|use|export|false|null|true)\b)|(?<tag><\/?[\w-]+)|(?<type>\b[A-Z][\w]*\b)|(?<number>\b\d+(?:\.\d+)?\b)|(?<call>\b\w+(?=\())/g;
function tokensFor(line: string) {
  const tokens: { offset: number; text: string; kind?: string | undefined }[] = [];
  let end = 0;
  for (const token of line.matchAll(syntax)) {
    if (token.index > end) tokens.push({ offset: end, text: line.slice(end, token.index) });
    const kind = Object.keys(token.groups!).find((name) => token.groups![name] !== undefined);
    tokens.push({ offset: token.index, text: token[0], kind });
    end = token.index + token[0].length;
  }
  if (end < line.length) tokens.push({ offset: end, text: line.slice(end) });
  return tokens;
}

const treeStates = ["files", "loading", "error", "empty folder"] as const;
const previewStates = ["file", "loading", "error", "truncated"] as const;
const retryTree = () =>
  writeChoice(
    { kind: "choice", section: "Files", key: "tree", label: "Tree", options: treeStates, fallback: "files" },
    "files",
  );

type RowMenu = { path: string; x: number; y: number };
type CrumbMenu = { root: string; directory: string; x: number; y: number };

/** Closes a floating menu on a press outside it (`on_mouse_down_out`), but not on its own trigger. */
function useDismiss(open: boolean, close: () => void, ref: RefObject<HTMLElement | null>) {
  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- listens for document presses outside the open menu
  useEffect(() => {
    if (!open) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target as Element;
      if (ref.current?.contains(target) || target.closest?.("[data-menu-trigger]")) return;
      close();
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [open, close, ref]);
}

function MenuItem({ icon, label, onClick, current, trailing, muted }: {
  icon: ReactNode;
  label: string;
  onClick: () => void;
  current?: boolean;
  trailing?: boolean;
  muted?: boolean;
}) {
  return (
    <button
      type="button"
      className="lf-menu-item"
      data-current={current || undefined}
      data-muted={muted || undefined}
      onClick={onClick}
    >
      {icon}
      <span>{label}</span>
      {trailing && (
        <span className="lf-menu-trailing">
          <Icon name="chevron-right" />
        </span>
      )}
    </button>
  );
}

export function FilesPanel({
  file,
  reveal,
  onOpen,
  onAddSelection,
}: {
  /** The open file tab's path, or null for the Files tree tab. */
  file: string | null;
  reveal?: FileLocation | undefined;
  onOpen: (location: FileLocation | null) => void;
  onAddSelection: (selection: FileSelection) => void;
}) {
  const project = useContext(LabProjectContext);
  const treeState = useLabChoice("Files", "tree", "Tree", treeStates);
  const previewState = useLabChoice("Files", "preview", "Preview", previewStates);
  const [query, setQuery] = useState("");
  const [expanded, setExpanded] = useState<ReadonlySet<string>>(new Set());
  const [selected, setSelected] = useState<string | null>(null);
  const [shownFile, setShownFile] = useState<string | null>(null);
  const [prefs, setPrefs] = useState(() => readStored<ViewPrefs>(viewKey, { markdownPreview: false, wordWrap: false }));
  const [renderPreview, setRenderPreview] = useState(false);
  const [navigator, setNavigator] = useState(() => readStored<NavigatorPrefs>(navigatorKey, { open: true, width: 256 }));
  const [copied, setCopied] = useState(false);
  const [selection, setSelection] = useState<FileSelection | null>(null);
  const [rowMenu, setRowMenu] = useState<RowMenu | null>(null);
  const [crumbMenu, setCrumbMenu] = useState<CrumbMenu | null>(null);
  const editor = useRef<HTMLDivElement>(null);
  const split = useRef<HTMLDivElement>(null);
  const rowMenuRef = useRef<HTMLDivElement>(null);
  const crumbMenuRef = useRef<HTMLDivElement>(null);
  const crumbScroll = useRef<HTMLDivElement>(null);

  // `open_file`: a newly shown file expands its folders, is selected, and resets its view.
  if (file !== shownFile) {
    setShownFile(file);
    setCrumbMenu(null);
    setSelection(null);
    setCopied(false);
    if (file) {
      setExpanded(new Set([...expanded, ...ancestors(file)]));
      setSelected(file);
      const kind = previewKind(file);
      setRenderPreview(kind === "table" || (kind === "markdown" && prefs.markdownPreview));
    }
  }

  const kind = file ? previewKind(file) : "text";
  const known = !!file && (file in fileSources || file in fileImages || fileDocuments.has(file));
  const preview =
    !file ? "empty" : !known || previewState === "error" ? "error" : previewState === "loading" ? "loading" : kind === "pdf" ? "document" : kind === "image" ? "image" : "loaded";
  const truncated = previewState === "truncated";
  const source = file && file in fileSources ? fileSources[file]! : "";
  const lines = useMemo(() => source.replace(/\n$/, "").split("\n"), [source]);
  const code = useMemo(() => lines.map(tokensFor), [lines]);
  const rendered = hasRenderedView(kind) && renderPreview;
  // A plain open (tree, tab) has no `start`; a source link or definition reveals its lines.
  const highlight =
    reveal && reveal.path === file && new URLSearchParams(location.search).has("start") ? reveal : null;
  const activeSelection = selection?.path === file ? selection : null;

  function savePrefs(next: ViewPrefs) {
    setPrefs(next);
    store(viewKey, next);
  }
  function saveNavigator(next: NavigatorPrefs) {
    setNavigator(next);
    store(navigatorKey, next);
  }
  function openFile(path: string) {
    setSelected(path);
    setRowMenu(null);
    setCrumbMenu(null);
    onOpen({ path, start: 1, end: 1 });
  }
  /** `reveal_folder`: show the tree with the folder and its parents expanded, and select it. */
  function revealFolder(folder: string) {
    setCrumbMenu(null);
    setExpanded(new Set([...expanded, ...ancestors(folder), ...(folder ? [folder] : [])]));
    if (folder) setSelected(folder);
    onOpen(null);
  }

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- scrolls the DOM viewport so a revealed range starts two rows below the top
  useLayoutEffect(() => {
    const viewport = editor.current;
    if (!viewport) return;
    const first = highlight && viewport.querySelector<HTMLElement>(`[data-row="${highlight.start}"]`);
    if (!first) {
      viewport.scrollTop = 0;
      return;
    }
    viewport.scrollTop = Math.max(0, first.offsetTop - 2 * first.offsetHeight);
  }, [file, highlight?.start, highlight?.end, preview, rendered]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- reads browser text selections in the source view
  useEffect(() => {
    function read() {
      if (!file || !editor.current) return;
      setSelection(readSelection(file, lines, editor.current));
    }
    document.addEventListener("selectionchange", read);
    return () => document.removeEventListener("selectionchange", read);
  }, [file, lines]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- clears the Copied check after 1.2 s (`show_copied`)
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1200);
    return () => clearTimeout(timer);
  }, [copied]);

  // oxlint-disable-next-line t3code/no-unreasoned-state-sync -- keeps a long breadcrumb trail scrolled to its end and its edge fades aligned with the DOM scroll
  useLayoutEffect(() => {
    const scroller = crumbScroll.current;
    if (!scroller) return;
    const sync = () => {
      scroller.toggleAttribute("data-fade-start", scroller.scrollLeft > 0.5);
      scroller.toggleAttribute("data-fade-end", scroller.scrollWidth - scroller.clientWidth - scroller.scrollLeft > 0.5);
    };
    scroller.scrollLeft = scroller.scrollWidth;
    sync();
    scroller.addEventListener("scroll", sync, { passive: true });
    const observer = new ResizeObserver(sync);
    observer.observe(scroller);
    return () => {
      observer.disconnect();
      scroller.removeEventListener("scroll", sync);
    };
  }, [file]);

  useDismiss(!!rowMenu, () => setRowMenu(null), rowMenuRef);
  useDismiss(!!crumbMenu, () => setCrumbMenu(null), crumbMenuRef);

  const rows = useMemo(() => visibleRows(expanded, query), [expanded, query]);
  const treeLoaded = treeState === "files";
  const knownFolders = treeLoaded ? [...folders] : [];
  const allExpanded = knownFolders.length > 0 && knownFolders.every((f) => expanded.has(f));

  const treeToolbar = (
    <div className="lf-toolbar">
      <label
        className="lf-search"
        onKeyDown={(event) => {
          // `FileSearchField`: Escape clears the search and leaves the field.
          if (event.key !== "Escape") return;
          setQuery("");
          (event.target as HTMLElement).blur();
        }}
      >
        <Icon name="search" />
        <input
          aria-label="Search files"
          placeholder="Search files"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
        />
      </label>
      <div className="lf-group">
        <Tool
          icon="refresh"
          label={treeState === "loading" ? "Refreshing…" : "Refresh files"}
          aria-label="Refresh workspace files"
          data-spinning={treeState === "loading" || undefined}
          onClick={() => {
            if (treeState === "error") retryTree();
          }}
        />
        {knownFolders.length > 0 && (
          <Tool
            icon={allExpanded ? "chevrons-down-up" : "chevrons-up-down"}
            label={allExpanded ? "Collapse all folders" : "Expand all folders"}
            onClick={() => setExpanded(allExpanded ? new Set() : new Set(folders))}
          />
        )}
      </div>
    </div>
  );

  let treeBody: ReactNode;
  if (treeState === "loading") treeBody = <p className="lf-status lf-status-loading">Loading files…</p>;
  else if (treeState === "error")
    treeBody = (
      <button type="button" className="lf-tree-error" aria-label="Retry loading files" onClick={retryTree}>
        Could not reach the server. Click to retry.
      </button>
    );
  else if (treeState === "empty folder" || (!rows.length && !query.trim()))
    treeBody = <p className="lf-message">This folder is empty.</p>;
  else if (!rows.length) treeBody = <p className="lf-status">No matching files.</p>;
  else
    treeBody = rows.map((row) => (
      <button
        key={row.path}
        type="button"
        className="lf-row"
        aria-label={row.name}
        aria-expanded={row.dir ? row.expanded : undefined}
        data-selected={selected === row.path || undefined}
        style={{ paddingLeft: 8 + row.depth * 19 }}
        draggable
        onDragStart={(event) => {
          // The chip that follows the pointer toward the composer (`MentionDragPreview`).
          event.dataTransfer.setData("text/plain", mention(row.path));
          const chip = document.createElement("div");
          chip.className = "lf-drag-chip";
          chip.textContent = row.name;
          document.querySelector(".lab-files")!.append(chip);
          event.dataTransfer.setDragImage(chip, 0, 0);
          requestAnimationFrame(() => chip.remove());
        }}
        onContextMenu={(event) => {
          event.preventDefault();
          setRowMenu({ path: row.path, x: event.clientX, y: event.clientY });
        }}
        onClick={() => {
          if (!row.dir) return openFile(row.path);
          if (query.trim()) return;
          const next = new Set(expanded);
          if (next.has(row.path)) next.delete(row.path);
          else next.add(row.path);
          setExpanded(next);
        }}
      >
        <span className="lf-slot">
          {row.dir ? (
            <span className="lf-file-icon">
              <ZedFolderIcon path={row.path} open={!!row.expanded} />
            </span>
          ) : (
            <FileTypeIcon path={row.path} />
          )}
        </span>
        <span className="lf-name">{row.name}</span>
      </button>
    ));
  const treeColumn = (
    <div className="lf-tree" role="group" aria-label="File tree">
      {treeBody}
    </div>
  );

  const rowMenuCard = rowMenu && (
    <div
      ref={rowMenuRef}
      className="lf-menu lf-row-menu"
      role="menu"
      aria-label="File actions"
      style={{ left: Math.min(rowMenu.x, innerWidth - 228), top: Math.min(rowMenu.y, innerHeight - 330) }}
    >
      {(
        [
          ["Open", "external-link"],
          ["Reveal in Finder", "folder"],
          ["Open with VS Code", "code"],
          ["Open with Zed", "code"],
        ] as const
      ).map(([label, icon]) => (
        <MenuItem key={label} label={label} icon={<Icon name={icon} />} onClick={() => setRowMenu(null)} />
      ))}
      <div className="lf-menu-separator" />
      {(
        [
          ["Copy relative path", rowMenu.path],
          ["Copy full path", `~/apps/${project}/${rowMenu.path}`],
          ["Copy mention", mention(rowMenu.path)],
        ] as const
      ).map(([label, text]) => (
        <MenuItem
          key={label}
          label={label}
          icon={<Icon name="copy" />}
          onClick={() => {
            void copyFeedText(text);
            setRowMenu(null);
          }}
        />
      ))}
      <MenuItem
        label="Add to chat"
        icon={<Icon name="comment-text" />}
        onClick={() => {
          addToChat(mention(rowMenu.path));
          setRowMenu(null);
        }}
      />
    </div>
  );

  if (!file)
    return (
      <div className="lab-files" aria-label="Workspace files">
        {treeToolbar}
        {treeColumn}
        {rowMenuCard}
      </div>
    );

  const crumbs = [
    { label: project, path: "", isFile: false },
    ...file.split("/").map((label, i, parts) => ({
      label,
      path: parts.slice(0, i + 1).join("/"),
      isFile: i === parts.length - 1,
    })),
  ];

  let crumbMenuCard: ReactNode = null;
  if (crumbMenu) {
    const parent = parentOf(crumbMenu.directory);
    const canGoBack =
      crumbMenu.directory !== crumbMenu.root &&
      (crumbMenu.root === "" || parent === crumbMenu.root || parent.startsWith(crumbMenu.root + "/"));
    const children = childrenOf(crumbMenu.directory);
    crumbMenuCard = (
      <div
        ref={crumbMenuRef}
        className="lf-menu lf-crumb-menu"
        role="menu"
        aria-label="Folder contents"
        style={{ left: crumbMenu.x - 8, top: crumbMenu.y + 14 }}
      >
        {canGoBack && (
          <>
            <MenuItem
              label={"Back to " + (parent ? nameOf(parent) : project)}
              icon={<Icon name="arrow-left" />}
              onClick={() => setCrumbMenu({ ...crumbMenu, directory: parent })}
            />
            <div className="lf-menu-separator" />
          </>
        )}
        {!children.length && <p className="lf-menu-status">This folder is empty.</p>}
        {children.map((child) => (
          <MenuItem
            key={child.path}
            label={child.name}
            icon={child.dir ? <ZedFolderIcon path={child.path} open={false} /> : <FileTypeIcon path={child.path} muted />}
            trailing={child.dir}
            current={!child.dir && child.path === file}
            onClick={() =>
              child.dir ? setCrumbMenu({ ...crumbMenu, directory: child.path }) : openFile(child.path)
            }
          />
        ))}
      </div>
    );
  }

  const opensInBrowser = (kind === "html" && preview === "loaded") || preview === "document";
  const previewActions = (opensInBrowser || activeSelection) && (
    <div className="lf-group">
      {opensInBrowser && <Tool icon="globe" label="Open file in browser" />}
      {activeSelection && (
        <Tool
          icon="attach"
          label="Add selection"
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => onAddSelection(activeSelection)}
        />
      )}
    </div>
  );

  const switchControl =
    kind === "markdown" && !renderPreview
      ? { icon: "show", label: "Preview Markdown" }
      : kind === "table" && !renderPreview
        ? { icon: "table", label: "Show table" }
        : hasRenderedView(kind)
          ? { icon: "code", label: "Show source" }
          : null;
  const fileControls = (preview === "loaded" || preview === "document") && (
    <div className="lf-group lf-file-controls">
      {preview === "loaded" && switchControl && (
        <Tool
          icon={switchControl.icon}
          label={switchControl.label}
          aria-pressed={renderPreview}
          onClick={() => {
            setRenderPreview(!renderPreview);
            if (kind === "markdown") savePrefs({ ...prefs, markdownPreview: !renderPreview });
          }}
        />
      )}
      {preview === "loaded" && !rendered && (
        <Tool
          icon="wrap-lines"
          label={prefs.wordWrap ? "Disable word wrap" : "Enable word wrap"}
          aria-pressed={prefs.wordWrap}
          onClick={() => savePrefs({ ...prefs, wordWrap: !prefs.wordWrap })}
        />
      )}
      {preview === "loaded" && (
        <Tool
          icon={copied ? "check" : "copy"}
          label={copied ? "Copied" : "Copy contents"}
          aria-pressed={copied}
          onClick={async () => {
            if (await copyFeedText(source)) setCopied(true);
          }}
        />
      )}
      <Tool
        icon="more-horizontal"
        label="More actions"
        aria-pressed={!!rowMenu}
        data-menu-trigger
        onMouseDown={(event) => setRowMenu({ path: file, x: event.clientX, y: event.clientY })}
      />
    </div>
  );

  let body: ReactNode;
  if (preview === "loading") body = <p className="lf-message lf-centered">Loading {file}…</p>;
  else if (preview === "error")
    body = (
      <p className="lf-message lf-centered lf-wide">
        Could not read {file}: {known ? "The server did not answer." : "File not found."}
      </p>
    );
  else if (preview === "document")
    body = (
      <p className="lf-message lf-centered lf-wide">
        PDFs open in the Browser panel. Use “Open file in browser” above.
      </p>
    );
  else if (preview === "image")
    body = (
      <div className="lf-image">
        <img src={fileImages[file]} alt="" />
      </div>
    );
  else if (rendered && kind === "markdown")
    body = (
      <div className="lf-markdown">
        <MarkdownText markdown={source} />
      </div>
    );
  else if (rendered) {
    const table = lines.filter((line) => line.length).map((line) => line.split(file.endsWith(".tsv") ? "\t" : ","));
    const columns = Math.max(0, ...table.map((row) => row.length));
    body = !columns ? (
      <p className="lf-message lf-centered">This file is empty.</p>
    ) : (
      <div className="lf-table">
        {table.map((row, index) => (
          <div key={index} className="lf-table-row" data-header={index === 0 || undefined}>
            {Array.from({ length: columns }, (_, column) => (
              <span key={column}>{row[column] ?? ""}</span>
            ))}
          </div>
        ))}
      </div>
    );
  } else
    body = (
      <>
        {truncated && <p className="lf-message">File preview was truncated.</p>}
        <div className="lf-lines" data-wrap={prefs.wordWrap} aria-label={file}>
          {code.map((tokens, i) => {
            const line = i + 1;
            const revealed = !!highlight && line >= highlight.start && line <= highlight.end;
            return (
              <div className="lf-line" key={line} data-row={line} data-revealed={revealed || undefined}>
                <span className="lf-number" aria-hidden="true">
                  {line}
                </span>
                <code className="lf-source" data-source-line={line}>
                  {tokens.map(({ text, offset, kind: syntaxKind }) => {
                    const destination = definitionFor(file, text);
                    const content = syntaxKind ? (
                      <span key={offset} data-syntax={syntaxKind}>
                        {text}
                      </span>
                    ) : (
                      <Fragment key={offset}>{text}</Fragment>
                    );
                    if (!destination) return content;
                    // Command-click goes to the definition (`files_definition.rs`); nothing marks the symbol.
                    return (
                      <span
                        key={offset}
                        data-syntax={syntaxKind}
                        onClick={(event) => {
                          if (event.metaKey || event.ctrlKey) onOpen(destination);
                        }}
                      >
                        {text}
                      </span>
                    );
                  })}
                </code>
              </div>
            );
          })}
        </div>
      </>
    );

  const navigatorWidth = Math.min(Math.max(navigator.width, NAVIGATOR_MIN), NAVIGATOR_MAX);
  return (
    <div className="lab-files" aria-label="Workspace files">
      <div className="lf-toolbar">
        <div className="lf-path-field">
          <div className="lf-crumbs" ref={crumbScroll} role="group" aria-label="File path">
            {crumbs.map((crumb, index) => (
              <Fragment key={crumb.path || "/"}>
                {crumb.isFile ? (
                  <span className="lf-crumb" data-file>
                    <span>{crumb.label}</span>
                  </span>
                ) : (
                  <button type="button" className="lf-crumb" onClick={() => revealFolder(crumb.path)}>
                    <span>{crumb.label}</span>
                  </button>
                )}
                {index < crumbs.length - 1 && (
                  <button
                    type="button"
                    className="lf-crumb-chevron"
                    aria-label={"Browse " + crumb.label}
                    data-open={crumbMenu?.root === crumb.path || undefined}
                    data-menu-trigger
                    onMouseDown={(event) => {
                      event.stopPropagation();
                      setCrumbMenu(
                        crumbMenu?.root === crumb.path
                          ? null
                          : { root: crumb.path, directory: crumb.path, x: event.clientX, y: event.clientY },
                      );
                    }}
                  >
                    <Icon name="chevron-right" />
                  </button>
                )}
              </Fragment>
            ))}
          </div>
        </div>
        {previewActions}
        <Tool
          icon="file-tree"
          label={navigator.open ? "Hide file explorer" : "Show file explorer"}
          aria-expanded={navigator.open}
          data-shape="circle"
          onClick={() => saveNavigator({ ...navigator, open: !navigator.open })}
        />
      </div>
      <div className="lf-split" ref={split}>
        <div className="lf-viewport">
          <div
            ref={editor}
            className="lf-preview"
            data-kind={preview === "loaded" && !rendered ? "source" : preview}
            role="group"
            aria-label="File preview"
            tabIndex={-1}
          >
            {body}
          </div>
          {fileControls}
        </div>
        {navigator.open && (
          <div className="lf-navigator" role="group" aria-label="File explorer" style={{ width: navigatorWidth } as CSSProperties}>
            {treeToolbar}
            {treeColumn}
            <div
              className="lf-navigator-resize"
              role="separator"
              aria-label="Resize file explorer"
              onPointerDown={(event) => {
                event.preventDefault();
                const handle = event.currentTarget;
                handle.setPointerCapture(event.pointerId);
                let width = navigatorWidth;
                const move = (e: PointerEvent) => {
                  const bounds = split.current!.getBoundingClientRect();
                  const max = Math.min(bounds.width * 0.45, NAVIGATOR_MAX);
                  width = Math.min(Math.max(bounds.right - e.clientX, Math.min(NAVIGATOR_MIN, max)), max);
                  setNavigator((current) => ({ ...current, width }));
                };
                const up = () => {
                  handle.removeEventListener("pointermove", move);
                  handle.removeEventListener("pointerup", up);
                  saveNavigator({ ...navigator, width });
                };
                handle.addEventListener("pointermove", move);
                handle.addEventListener("pointerup", up);
              }}
            />
          </div>
        )}
      </div>
      {crumbMenuCard}
      {rowMenuCard}
    </div>
  );
}
