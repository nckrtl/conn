# Conn Annotation Overlay (`inject.js`)

`inject.js` is frozen and hand-owned. Edit it here; nothing regenerates it.

- **Last built from:** `packages/annotation-overlay/dist/inject.js` (`vp build`, a self-contained IIFE) at
  `93dda184da382af9cd06062da11bbdcbe9e4ec5e` (#169). Its PR branch built it at `52495101c64f`.
- **Original source:** [annotation-overlay at the pre-cleanup revision](https://github.com/nckrtl/conn/tree/6a1f49065cd0d27d6806525b80e785b5e90f14e2/packages/annotation-overlay).

## Hand-written changes since the last build

- **Top Layer placement and pins inside modals** (the readable `connTop*` and `connAnchor*` block before the mount
  code, plus the call sites that use it). While annotate mode is on, a draft is open or a comment is finishing, the
  host is a `popover="manual"` in the Top Layer, so it paints above every `z-index`, `<dialog>` and `[popover]`.
  It re-enters the Top Layer when another element enters it, and it moves into the topmost open modal
  (`dialog:modal`, an open `popover="auto"`, `[aria-modal="true"]`, `[role="dialog"]`, `[role="alertdialog"]`):
  a `showModal()` dialog makes everything outside it inert, a popover light-dismisses on a press outside it, and
  script modals trap focus. A modal that is hidden, transparent or inert does not count as open. Otherwise the
  host stays a plain layer in `<body>`. Shadow roots that hold a modal are watched too. The host stops its own
  key, pointer, mouse and click events in the bubble phase, so page shortcuts and a modal's dismiss handlers do
  not act on them.
  Tests: `crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs` (`node --test`, real Chrome).
- **Pins anchored to their element** (the readable `connAnchor*` and `connReflow*` block, plus the call sites in the
  pin, draft and edit code). Every pin follows the element it was made on, not only pins inside modals: through
  inner scroll containers (also inside open shadow roots), fixed and sticky shells, viewport resizes, layout shifts
  and modals. The walk over clipping ancestors follows the flat tree and clips each axis by its own computed
  `overflow-x` or `overflow-y` (`hidden`, `clip`, `scroll` or `auto`). It stops at a modal or a Top Layer element.
  A `position: fixed` element skips ancestors up to the one that holds fixed descendants (`transform`,
  `translate`, `rotate`, `scale`, `perspective`, `filter`, `backdrop-filter`, `contain`, `will-change` or
  `container-type`), which clips it again.
  The viewport clips last. A clipped pin hides, and so does the pin of an element that is in the page
  but not rendered, or whose own or inherited `visibility` is `hidden` or `collapse`. A new annotation stores `metadata.connAnchor = { v: 1, selector, fx, fy }`, merged into any
  `metadata` the page's hook returns. `selector` is a unique `#id`, `[data-testid]` or `tag:nth-of-type` path;
  selectors of open shadow roots are joined by ` >>> `. `fx` and `fy` are the clicked point within the element's
  box, from 0 to 1. On load the overlay finds the element again by the selector, and finds it again when the page
  re-renders it. Each selector segment must match exactly one element; an ambiguous selector finds no element.
  Stored `x` and `y` stay the fallback when there is no anchor or no element.
  One scheduler (`connReflow`) re-renders pins at most once per frame. It runs on captured scrolls of the window
  and of the shadow roots on an anchored element's path, resizes, a `ResizeObserver` on the page and anchored
  elements, a `MutationObserver` on the page that ignores the overlay's own host, and captured `load` events (an
  image, video or iframe that loads) and `document.fonts` `loadingdone`, which move elements without a mutation. The observer also watches the
  reachable shadow roots on the stored selector path of a pin whose element is missing, so the pin returns with the
  element. While a CSS transition or a finite animation runs outside the overlay, the scheduler asks for the next
  frame, and the end or cancel event flushes once more. An animation counts as infinite only when its own entry in
  the `animation-name` and `animation-iteration-count` lists of its element or pseudo-element says so. An entry
  lives as long as its own Web Animation runs or is paused, so a long transition is followed to the end and one that
  finished or left the page is dropped. While all tracked motion is paused, no frame is requested: a resume through
  styles is a mutation and schedules a render at once, and paused entries are checked every 250ms for a resume by
  script (`play()`), which fires no event. Each render records the elements it positions, and `connReflowSync`
  watches exactly those: a cancelled draft or a removed pin is unobserved, and nothing is watched while no
  anchored pin or draft is shown (annotate mode off, for example).
  Anchors stay when annotate mode ends or the overlay stops; they go when their annotation goes. The composer's
  metadata list hides `connAnchor`. Conn Server keeps `metadata` in the annotation payload, so no contract changed.
  Tests: `crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs` (`node --test`, real Chrome).

- **The claiming thread on a pin in progress** (the `conn-claim-label` rule, the label after the pin's button, its
  `title` and `aria-label`, and `connClaimedBy` in the refresh's equality check). Conn's `list` reply adds
  `connClaimedBy`, the title of the thread that holds the claim, to an annotation in progress. Windowless CEF draws
  no `title` tooltips, so the overlay draws `Claimed by <title>` beside the pin on hover or keyboard focus. A new
  title with the same revision (a renamed thread) still refreshes the pin.
  Tests: `crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs` (`node --test`, real Chrome).

## Bridge contract expected by `inject.js`

Provided by `crates/conn-panel-browser/src/browser_overlay_bridge.js` over CEF's suppressed `__CONN_OVERLAY_RPC__:` console bridge:

- `window.__CONN_ANNOTATIONS__`: `{ list(), submit(capture), remove(ids), subscribe(onChange) }` + `window.__connAnnotationsChanged()`
- `window.__ANNOTATOR_HOST__`: `{ dictation(action, { signal }), dictationSession(action, session, { signal }) }` -> `conn_desktop::operator::OperatorClient` with the page's `Origin` header
- `window.__CONN_CAPTURE_HOOK__`: `(rect) => Promise<string>` -> crops CEF's Retina BGRA frame buffer to a PNG data URL
- `window.ConnAnnotationOverlay`: `.mount(options)`, `.setMode(active)`, `.getState()`, `.subscribe(cb)`
