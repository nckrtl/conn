// Tests that the annotation overlay (`assets/annotation-overlay/inject.js`) works above modals and
// keeps pins on their elements.
// Run with `node --test crates/conn-panel-browser/src/browser_annotation_overlay.test.mjs` from `apps/gpui`.
//
// The tests drive a real headless Chrome over the DevTools protocol, because the Top Layer, modal
// inertness and popover light dismiss only exist in a browser and only react to trusted input.
// Each page loads the real `browser_overlay_bridge.js` and `inject.js` in the order
// `BrowserPanel::ensure_overlay_injected` uses; the test answers the bridge's RPC as Conn does.
// Needs Node 22 or later and Chrome or Chromium. `CONN_OVERLAY_TEST_CHROME` names the binary.
// Without a browser the tests are skipped.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { after, before } from "node:test";
import { inflateSync } from "node:zlib";

const PREFIX = "__CONN_OVERLAY_RPC__:";
const bridgeSource = readFileSync(new URL("./browser_overlay_bridge.js", import.meta.url), "utf8");
const overlaySource = readFileSync(
  new URL("../assets/annotation-overlay/inject.js", import.meta.url),
  "utf8",
);
const CONFIGURE =
  'window.__CONN_GPUI_OVERLAY_BRIDGE__?.configure({ floatingControl: false, dictation: { provider: "host", autoStart: true, stopOnNextElement: true } });';
const PIXEL =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const VIEW = { width: 900, height: 700 };

const chromePath = [
  process.env.CONN_OVERLAY_TEST_CHROME,
  process.env.CHROME_PATH,
  "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  "/Applications/Chromium.app/Contents/MacOS/Chromium",
  "/usr/bin/google-chrome",
  "/usr/bin/chromium",
  "/usr/bin/chromium-browser",
].find((path) => path && existsSync(path));
const skip =
  !chromePath || typeof WebSocket !== "function"
    ? "needs Chrome or Chromium (set CONN_OVERLAY_TEST_CHROME) and Node 22 or later"
    : false;

// The page under annotation. Every modal has a white panel, so a screenshot shows what paints on it.
const FIXTURE = `<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  body { margin: 0; font: 14px sans-serif; background: #fff; }
  button { font: inherit; }
  .target { display: block; width: 160px; height: 40px; margin: 40px; padding: 0; border: 0; background: #fff; }
  #spacer { height: 2400px; }
  dialog { padding: 0; border: 0; background: #fff; }
  #native { width: 500px; height: 400px; }
  #native .body { height: 100%; overflow: auto; }
  #native .filler { height: 1600px; }
  #moved { width: 420px; height: 300px; margin: 0; left: 50%; top: 50%; transform: translate(-50%, -50%); overflow: hidden; opacity: 0.99; }
  #pop { width: 440px; height: 320px; padding: 0; border: 0; background: #fff; }
  #tip { margin: 0; inset: auto; left: 0; top: 0; width: 900px; height: 700px; padding: 0; border: 0; background: #fff; }
  .portal { position: fixed; inset: 0; z-index: 2147483647; background: rgb(0 0 0 / 0.5); }
  .panel { position: absolute; left: 200px; top: 150px; width: 500px; height: 400px; background: #fff; }
  #veiled { visibility: hidden; width: 420px; height: 300px; background: transparent; }
  #veiled .inner { visibility: visible; height: 100%; background: #fff; }
  #clip { width: 20px; height: 20px; overflow: hidden; }
  #wrapped { width: 420px; height: 300px; }
  #late { position: fixed; left: 200px; top: 150px; width: 500px; height: 400px; background: #fff; }
  #side { position: fixed; left: 0; top: 560px; width: 300px; height: 130px; background: #fff; }
  #side .target { margin: 20px; }
  html.tinted ::backdrop { background: rgb(255 0 0 / 0.6); }
</style>
</head>
<body>
<button id="page-target" class="target">Page target</button>
<dialog id="native"><div class="body"><button id="in-dialog" class="target">In dialog</button><div class="filler"></div></div></dialog>
<dialog id="second"><button id="in-second" class="target">In second</button></dialog>
<dialog id="moved"><button id="in-moved" class="target">In moved</button></dialog>
<div id="pop" popover><button id="in-popover" class="target">In popover</button></div>
<div id="tip" popover="manual"></div>
<x-modal id="shadow-modal"></x-modal>
<dialog id="veiled"><div class="inner"><button id="in-veiled" class="target">In veiled</button></div></dialog>
<div id="clip"><dialog id="wrapped"></dialog></div>
<div id="spacer"></div>
<script>
  window.keys = [];
  window.addEventListener("keydown", (event) => window.keys.push(event.key));

  // A portal with the highest z-index, appended to the body like a React portal.
  window.openPortal = () => {
    const portal = document.createElement("div");
    portal.id = "portal";
    portal.className = "portal";
    portal.innerHTML = '<div class="panel"><button id="in-portal" class="target">In portal</button></div>';
    document.body.appendChild(portal);
  };

  // A script modal as Radix, Headless UI and Base UI build one: the rest of the page is inert,
  // focus that leaves the modal is pulled back, and a press outside the modal closes it.
  window.openTrap = () => {
    const modal = document.createElement("div");
    modal.id = "trap";
    modal.className = "portal";
    modal.style.zIndex = "1000";
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");
    modal.innerHTML = '<div class="panel"><button id="in-trap" class="target">In trap</button></div>';
    for (const sibling of document.body.children) sibling.setAttribute("inert", "");
    document.body.appendChild(modal);
    const trap = (event) => {
      if (!modal.contains(event.target)) modal.querySelector("button").focus();
    };
    const dismiss = (event) => {
      if (modal.contains(event.target)) return;
      modal.remove();
      document.removeEventListener("focusin", trap, true);
      document.removeEventListener("pointerdown", dismiss, true);
    };
    document.addEventListener("focusin", trap, true);
    document.addEventListener("pointerdown", dismiss, true);
  };

  // A script modal whose only dismiss handlers listen on the modal itself, in the bubble phase:
  // a press outside the panel, by target or by position, closes it.
  window.openBubble = () => {
    const modal = document.createElement("div");
    modal.id = "bubble";
    modal.className = "portal";
    modal.style.zIndex = "1000";
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");
    modal.innerHTML = '<div class="panel"><button id="in-bubble" class="target">In bubble</button></div>';
    document.body.appendChild(modal);
    const panel = modal.firstElementChild;
    const dismiss = (event) => {
      const box = panel.getBoundingClientRect();
      const inside =
        event.clientX >= box.left && event.clientX <= box.right && event.clientY >= box.top && event.clientY <= box.bottom;
      if (!panel.contains(event.target) || !inside) modal.remove();
    };
    for (const type of ["pointerdown", "mousedown", "pointerup", "mouseup", "click"]) modal.addEventListener(type, dismiss);
  };

  // A script modal that is in the page before it opens: hidden, transparent or inert.
  window.mountLate = (how) => {
    const modal = document.createElement("div");
    modal.id = "late";
    modal.setAttribute("role", "dialog");
    modal.innerHTML = '<button id="in-late" class="target">In late</button>';
    if (how === "inert") modal.inert = true;
    else if (how === "visibility") modal.style.visibility = "hidden";
    else modal.style.opacity = "0";
    document.body.appendChild(modal);
  };
  window.openLate = () => {
    const modal = document.getElementById("late");
    modal.inert = false;
    modal.style.visibility = "";
    modal.style.opacity = "";
  };

  // A second script dialog, outside any native dialog that is open.
  window.openSide = () => {
    const side = document.createElement("div");
    side.id = "side";
    side.setAttribute("role", "dialog");
    side.innerHTML = '<button id="in-side" class="target">In side</button>';
    document.body.appendChild(side);
  };

  customElements.define(
    "x-modal",
    class extends HTMLElement {
      constructor() {
        super();
        this.attachShadow({ mode: "open" }).innerHTML =
          '<dialog style="width:420px;height:300px;padding:0;border:0;background:#fff"><button id="in-shadow" style="display:block;width:160px;height:40px;margin:40px;border:0;background:#fff">In shadow</button></dialog>';
      }
      open() {
        this.shadowRoot.querySelector("dialog").showModal();
      }
      close() {
        this.shadowRoot.querySelector("dialog").close();
      }
      drop() {
        this.shadowRoot.querySelector("dialog").remove();
      }
    },
  );
</script>
</body>
</html>`;

// Pages for pins that follow their element outside modals.
const ANCHOR_STYLE = `
  html, body { margin: 0; height: 100%; font: 14px sans-serif; background: #fff; }
  button { font: inherit; }
  .target { display: block; width: 160px; height: 40px; margin: 40px; padding: 0; border: 0; background: #fff; }`;
const PAGES = {
  // A page that never scrolls: an inner pane scrolls instead, so \`window.scrollY\` stays 0.
  "/pane": `<!doctype html>
<html><head><meta charset="utf-8"><style>${ANCHOR_STYLE}
  #pane { position: absolute; left: 100px; top: 100px; width: 400px; height: 300px; overflow: auto; }
  #pane .lead { height: 100px; }
  #pane .filler { height: 1600px; }
  #right { position: absolute; right: 40px; top: 520px; width: 200px; height: 40px; margin: 0; }
  x-card { position: absolute; left: 560px; top: 100px; width: 300px; height: 200px; }
</style></head><body>
<div id="pane"><div class="lead"></div><button id="in-pane" class="target">In pane</button><div class="filler"></div></div>
<button id="right" class="target">Right</button>
<x-card></x-card>
<script>
  customElements.define("x-card", class extends HTMLElement {
    constructor() {
      super();
      this.attachShadow({ mode: "open" }).innerHTML =
        '<div><span></span><button class="card-button" style="display:block;width:160px;height:40px;margin:40px;border:0;background:#fff">In card</button></div>';
    }
  });
</script>
</body></html>`,
  // Edge cases, one per area of the viewport.
  "/edge": `<!doctype html>
<html><head><meta charset="utf-8"><style>${ANCHOR_STYLE}
  .box { position: absolute; }
  .box .target { margin: 0; }
  x-scroller { position: absolute; left: 40px; top: 40px; width: 260px; height: 200px; }
  #axis { left: 340px; top: 40px; width: 200px; height: 30px; overflow-x: clip; overflow-y: visible; }
  #axis .target { margin: 20px 0 0 20px; }
  #held { left: 600px; top: 40px; width: 260px; height: 200px; overflow: auto; transform: translate(0, 0); }
  #held .filler { height: 800px; }
  #held .target { position: fixed; left: 20px; top: 60px; }
  #slid { left: 360px; top: 280px; width: 200px; height: 200px; overflow: auto; translate: 0px; }
  #slid .filler { height: 800px; }
  #slid .target { position: fixed; left: 20px; top: 60px; }
  #shift { left: 40px; top: 360px; width: 300px; height: 300px; }
  #lead { height: 20px; }
  /* Motion set by data attributes, which the overlay's modal watcher ignores. */
  @keyframes conn-test-fade { from { opacity: 1; } to { opacity: 0.9; } }
  @keyframes conn-test-grow { from { height: 20px; } to { height: 80px; } }
  #lead[data-tall] { height: 80px; }
  #lead[data-ease] { transition: height 450ms linear; }
  #lead[data-long] { transition: height 14s linear; }
  #lead[data-mixed] { animation: conn-test-fade 1s infinite, conn-test-grow 2s linear forwards; }
  #amb-target[data-pulse]::before { content: ""; animation: conn-test-fade 1s infinite; }
  #lead[data-slow] { animation: conn-test-grow 2s linear forwards; }
  #lead[data-paused] { animation-play-state: paused; }
  #amb { left: 600px; top: 400px; width: 160px; height: 40px; }
</style></head><body>
<x-scroller></x-scroller>
<div id="axis" class="box"><button id="axis-target" class="target">Axis</button></div>
<div id="held" class="box"><div class="filler"></div><button id="held-target" class="target">Held</button></div>
<div id="slid" class="box"><div class="filler"></div><button id="slid-target" class="target">Slid</button></div>
<div id="shift" class="box"><div id="lead"></div><button id="shift-target" class="target">Shift</button></div>
<div id="amb" class="box"><button id="amb-target" class="target">Ambiguous</button></div>
<script>
  customElements.define("x-scroller", class extends HTMLElement {
    constructor() {
      super();
      this.attachShadow({ mode: "open" }).innerHTML =
        '<div class="pane" style="height:200px;overflow:auto"><div style="height:60px"></div>' +
        '<button class="shadow-target" style="display:block;width:160px;height:40px;margin:0 40px;border:0;background:#fff">In shadow pane</button>' +
        '<div style="height:800px"></div></div>';
    }
  });
</script>
</body></html>`,
  // A scroll pane whose image arrives late, above the target.
  "/media": `<!doctype html>
<html><head><meta charset="utf-8"><style>${ANCHOR_STYLE}
  #pane { position: absolute; left: 100px; top: 100px; width: 400px; height: 300px; overflow: auto; }
  #pane img { display: block; }
  #pane .lead { height: 100px; }
  #pane .filler { height: 1600px; }
</style></head><body>
<div id="pane"><img src="/held.svg" alt=""><div class="lead"></div><button id="in-media" class="target">In media</button><div class="filler"></div></div>
</body></html>`,
  // A full-screen \`position: fixed\` app shell whose main pane scrolls.
  "/shell": `<!doctype html>
<html><head><meta charset="utf-8"><style>${ANCHOR_STYLE}
  #shell { position: fixed; inset: 0; }
  #shell header { height: 60px; }
  #shell main { position: absolute; top: 60px; left: 0; right: 0; bottom: 0; overflow-y: auto; }
  #shell .lead { height: 200px; }
  #shell .filler { height: 2000px; }
</style></head><body>
<div id="shell"><header></header><main><div class="lead"></div><section><p>Text</p><button class="target shell-target">In shell</button></section><div class="filler"></div></main></div>
</body></html>`,
};

// Helpers the tests call inside the page. They find the host wherever the overlay moved it.
const HELPERS = `(() => {
  const walk = (root, visit) => {
    for (const el of root.querySelectorAll("*")) {
      if (visit(el)) return el;
      if (el.shadowRoot) {
        const found = walk(el.shadowRoot, visit);
        if (found) return found;
      }
    }
    return null;
  };
  const host = () => walk(document, (el) => el.id === "conn-annotation-host");
  const box = (el) => {
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return { x: r.x, y: r.y, width: r.width, height: r.height, cx: r.x + r.width / 2, cy: r.y + r.height / 2 };
  };
  const deepest = (x, y) => {
    let hit = document.elementFromPoint(x, y);
    while (hit && hit.shadowRoot) {
      const inner = hit.shadowRoot.elementFromPoint(x, y);
      if (!inner || inner === hit) break;
      hit = inner;
    }
    return hit;
  };
  window.__t = {
    async hostTogglesForEvent(target, type) {
      const host = document.getElementById("conn-annotation-host");
      const calls = { hidePopover: 0, showPopover: 0 };
      const originals = { hidePopover: host.hidePopover, showPopover: host.showPopover };
      for (const name of Object.keys(originals)) {
        host[name] = function (...args) {
          calls[name]++;
          return originals[name].apply(this, args);
        };
      }
      try {
        target.dispatchEvent(new Event(type, { bubbles: true }));
        for (let frame = 0; frame < 4; frame++) await new Promise(requestAnimationFrame);
        return calls;
      } finally {
        for (const name of Object.keys(originals)) host[name] = originals[name];
      }
    },
    rect: (selector) => box(walk(document, (el) => el.matches(selector))),
    state() {
      const h = host();
      const root = h && h.shadowRoot;
      if (!root) return null;
      const parent = h.parentNode;
      const textarea = root.querySelector("textarea");
      return {
        parent: parent ? parent.id || parent.nodeName.toLowerCase() : null,
        open: h.matches(":popover-open"),
        inert: h.hasAttribute("inert"),
        host: box(h),
        highlights: [...root.querySelectorAll("[data-annotation-highlight]")].map(box),
        composer: box(textarea),
        value: textarea ? textarea.value : null,
        typing: !!textarea && root.activeElement === textarea,
        plus: box(root.querySelector("[data-annotation-plus]")),
        pins: [...root.querySelectorAll("[data-annotation-marker]")].map(box),
      };
    },
    // True when the overlay is the topmost hit target at (x, y) and takes input there. An overlay
    // under a modal, or made inert by one, fails this.
    onTop(x, y) {
      const root = host().shadowRoot;
      const probe = document.createElement("div");
      probe.style.cssText =
        "position:fixed;width:2px;height:2px;pointer-events:auto;z-index:2147483647;left:" + (x - 1) + "px;top:" + (y - 1) + "px";
      root.appendChild(probe);
      try {
        return deepest(x, y) === probe;
      } finally {
        probe.remove();
      }
    },
  };
})()`;

class Cdp {
  constructor(socket) {
    this.socket = socket;
    this.nextId = 0;
    this.pending = new Map();
    this.listeners = new Set();
    // A lost connection must fail the calls that wait for an answer, not hang them.
    const fail = (reason) => {
      this.closed = reason;
      for (const entry of this.pending.values()) entry.reject(new Error(`${entry.method}: ${reason}`));
      this.pending.clear();
    };
    socket.addEventListener("close", () => fail("the DevTools connection closed"));
    socket.addEventListener("error", () => fail("the DevTools connection failed"));
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(event.data);
      if (message.id === undefined) {
        for (const listener of this.listeners) listener(message);
        return;
      }
      const entry = this.pending.get(message.id);
      this.pending.delete(message.id);
      if (!entry) return;
      if (message.error) entry.reject(new Error(`${entry.method}: ${message.error.message}`));
      else entry.resolve(message.result);
    });
  }

  send(method, params = {}, sessionId) {
    if (this.closed) return Promise.reject(new Error(`${method}: ${this.closed}`));
    const id = ++this.nextId;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      this.socket.send(JSON.stringify({ id, method, params, sessionId }));
    });
  }
}

let chrome;
let cdp;
let server;
let origin;
const held = [];
const HELD_SVG = '<svg xmlns="http://www.w3.org/2000/svg" width="100" height="70"><rect width="100" height="70" fill="#ddd"/></svg>';
function releaseHeld() {
  for (const response of held.splice(0)) {
    response.writeHead(200, { "content-type": "image/svg+xml", "cache-control": "no-store" });
    response.end(HELD_SVG);
  }
}
let profile;

const chromeRuns = () => !!chrome && chrome.exitCode === null && chrome.signalCode === null;
// A run that is interrupted or crashes must not leave Chrome behind.
process.on("exit", () => {
  if (chromeRuns()) chrome.kill("SIGKILL");
});

before(async () => {
  if (skip) return;
  server = createServer((request, response) => {
    const path = new URL(request.url, "http://localhost").pathname;
    // An image that arrives only when a test releases it.
    if (path === "/held.svg") {
      held.push(response);
      return;
    }
    response.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    response.end(PAGES[path] ?? FIXTURE);
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  origin = `http://127.0.0.1:${server.address().port}`;

  profile = mkdtempSync(join(tmpdir(), "conn-overlay-test-"));
  chrome = spawn(
    chromePath,
    [
      "--headless=new",
      "--remote-debugging-port=0",
      `--user-data-dir=${profile}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-extensions",
      "--hide-scrollbars",
      `--window-size=${VIEW.width},${VIEW.height}`,
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  const endpoint = await new Promise((resolve, reject) => {
    let log = "";
    const timer = setTimeout(() => reject(new Error(`Chrome did not start: ${log}`)), 20_000);
    chrome.stderr.on("data", (chunk) => {
      log += chunk;
      const match = /DevTools listening on (ws:\/\/\S+)/.exec(log);
      if (!match) return;
      clearTimeout(timer);
      resolve(match[1]);
    });
    chrome.once("exit", (code) => {
      clearTimeout(timer);
      reject(new Error(`Chrome exited with ${code}: ${log}`));
    });
  });
  const socket = new WebSocket(endpoint);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", () => reject(new Error("No DevTools connection")), { once: true });
  });
  cdp = new Cdp(socket);
});

after(async () => {
  cdp?.socket.close();
  if (chromeRuns()) {
    const exited = new Promise((resolve) => chrome.once("exit", resolve));
    chrome.kill();
    const force = setTimeout(() => chromeRuns() && chrome.kill("SIGKILL"), 3_000);
    await exited;
    clearTimeout(force);
  }
  releaseHeld();
  await new Promise((resolve) => (server ? server.close(resolve) : resolve()));
  if (profile) rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
});

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Opens the fixture with the bridge and the overlay loaded, and annotate mode off.
// `untilReady` waits for DOMContentLoaded instead of load, for a page whose images are held.
async function openPage(path = "/", { untilReady = false } = {}) {
  const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
  const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
  const send = (method, params) => cdp.send(method, params, sessionId);
  const submitted = [];
  const errors = [];

  const evaluate = async (expression) => {
    const result = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
    if (result.exceptionDetails) {
      throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
    }
    return result.result.value;
  };

  // Conn's side of the bridge: annotations are stored, dictation is not available.
  const answer = (message) => {
    if (message.type !== "rpc") return;
    let value = null;
    if (message.op === "list") value = submitted;
    else if (message.op === "capture") value = PIXEL;
    else if (message.op === "dictation" || message.op === "dictationSession") value = false;
    else if (message.op === "submit") {
      value = { ...message.payload, revision: 1, source: "browser" };
      submitted.push(value);
    }
    evaluate(
      `window.__CONN_OVERLAY_REPLY__(${JSON.stringify(message.requestId)}, true, ${JSON.stringify(value)})`,
    ).catch(() => {});
  };
  const listener = (message) => {
    if (message.sessionId !== sessionId) return;
    if (message.method === "Runtime.exceptionThrown") {
      errors.push(
        message.params.exceptionDetails.exception?.description ?? message.params.exceptionDetails.text,
      );
    }
    if (message.method !== "Runtime.consoleAPICalled") return;
    const text = message.params.args?.[0]?.value;
    if (typeof text === "string" && text.startsWith(PREFIX)) answer(JSON.parse(text.slice(PREFIX.length)));
  };
  cdp.listeners.add(listener);

  await send("Page.enable");
  await send("Runtime.enable");
  await send("Emulation.setDeviceMetricsOverride", { ...VIEW, deviceScaleFactor: 1, mobile: false });
  await send("Emulation.setFocusEmulationEnabled", { enabled: true });
  // Loads the page with the helpers and without the overlay. Stored annotations stay.
  const navigate = async () => {
    const loaded = new Promise((resolve) => {
      const onLoad = (message) => {
        const event = untilReady ? "Page.domContentEventFired" : "Page.loadEventFired";
        if (message.sessionId !== sessionId || message.method !== event) return;
        cdp.listeners.delete(onLoad);
        resolve();
      };
      cdp.listeners.add(onLoad);
    });
    await send("Page.navigate", { url: `${origin}${path}` });
    await loaded;
    await send("Page.bringToFront");
    await evaluate(HELPERS);
  };
  await navigate();

  const mouse = (type, x, y, extra = {}) =>
    send("Input.dispatchMouseEvent", { type, x, y, button: "none", ...extra });
  const page = {
    submitted,
    errors,
    evaluate,
    send,
    reload: navigate,
    resize: (width, height = VIEW.height) =>
      send("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: 1, mobile: false }),
    state: () => evaluate("window.__t.state()"),
    rect: (selector) => evaluate(`window.__t.rect(${JSON.stringify(selector)})`),
    onTop: (x, y) => evaluate(`window.__t.onTop(${x}, ${y})`),
    move: (x, y) => mouse("mouseMoved", x, y),
    async click(x, y) {
      await mouse("mouseMoved", x, y);
      await mouse("mousePressed", x, y, { button: "left", buttons: 1, clickCount: 1 });
      await mouse("mouseReleased", x, y, { button: "left", clickCount: 1 });
    },
    wheel: (x, y, deltaY) => mouse("mouseWheel", x, y, { deltaX: 0, deltaY }),
    type: (text) => send("Input.insertText", { text }),
    async key(key, code, keyCode, text) {
      const event = { key, code, windowsVirtualKeyCode: keyCode, nativeVirtualKeyCode: keyCode };
      await send("Input.dispatchKeyEvent", {
        type: text ? "keyDown" : "rawKeyDown",
        ...event,
        ...(text ? { text } : {}),
      });
      await send("Input.dispatchKeyEvent", { type: "keyUp", ...event });
    },
    // Waits until `read` returns something truthy and returns it.
    async until(read, what) {
      const deadline = Date.now() + 15_000;
      for (;;) {
        const value = await read();
        if (value) return value;
        if (Date.now() > deadline)
          throw new Error(`Timed out waiting for ${what}; state: ${JSON.stringify(await page.state())}`);
        await sleep(25);
      }
    },
    // Injects as `BrowserPanel::ensure_overlay_injected` does.
    async inject() {
      await evaluate(bridgeSource);
      await evaluate(CONFIGURE);
      await evaluate(overlaySource);
      await evaluate("window.__CONN_GPUI_OVERLAY_BRIDGE__?.attachModeSync();");
      await page.until(async () => (await page.state()) !== null, "the overlay host");
    },
    setMode: (active) => evaluate(`window.__CONN_GPUI_OVERLAY_BRIDGE__.setMode(${active})`),
    // The colour of one screenshot pixel, as [red, green, blue].
    async pixel(x, y) {
      const { data } = await send("Page.captureScreenshot", { format: "png" });
      return decodePng(Buffer.from(data, "base64"))(Math.round(x), Math.round(y));
    },
    async close() {
      cdp.listeners.delete(listener);
      await cdp.send("Target.closeTarget", { targetId });
    },
  };
  return page;
}

// Decodes an 8-bit RGB or RGBA PNG and returns a pixel reader.
function decodePng(png) {
  let offset = 8;
  let width = 0;
  let channels = 0;
  const chunks = [];
  while (offset < png.length) {
    const length = png.readUInt32BE(offset);
    const type = png.toString("latin1", offset + 4, offset + 8);
    const data = png.subarray(offset + 8, offset + 8 + length);
    if (type === "IHDR") {
      width = data.readUInt32BE(0);
      assert.equal(data[8], 8, "8-bit PNG");
      channels = data[9] === 6 ? 4 : 3;
      assert.ok(data[9] === 6 || data[9] === 2, "RGB or RGBA PNG");
    } else if (type === "IDAT") chunks.push(data);
    offset += 12 + length;
  }
  const raw = inflateSync(Buffer.concat(chunks));
  const stride = width * channels;
  const rows = [];
  let previous = Buffer.alloc(stride);
  for (let at = 0; at < raw.length; at += stride + 1) {
    const filter = raw[at];
    const row = Buffer.from(raw.subarray(at + 1, at + 1 + stride));
    for (let i = 0; i < stride; i++) {
      const left = i >= channels ? row[i - channels] : 0;
      const up = previous[i];
      const upLeft = i >= channels ? previous[i - channels] : 0;
      let predicted = 0;
      if (filter === 1) predicted = left;
      else if (filter === 2) predicted = up;
      else if (filter === 3) predicted = (left + up) >> 1;
      else if (filter === 4) {
        const p = left + up - upLeft;
        const a = Math.abs(p - left);
        const b = Math.abs(p - up);
        const c = Math.abs(p - upLeft);
        predicted = a <= b && a <= c ? left : b <= c ? up : upLeft;
      }
      row[i] = (row[i] + predicted) & 0xff;
    }
    rows.push(row);
    previous = row;
  }
  return (x, y) => [...rows[y].subarray(x * channels, x * channels + 3)];
}

const near = (actual, expected, what) =>
  assert.ok(Math.abs(actual - expected) <= 1.5, `${what}: expected about ${expected}, got ${actual}`);

function sameBox(actual, expected, what) {
  assert.ok(actual, `${what} is shown`);
  for (const side of ["x", "y", "width", "height"]) near(actual[side], expected[side], `${what} ${side}`);
}

// Hovers the element, `dx` pixels right of its centre: the highlight frames it and paints on top
// of whatever holds it. Returns the element's box and the hovered point.
async function hover(page, selector, dx = 0) {
  const target = await page.rect(selector);
  assert.ok(target, `${selector} is in the page`);
  target.px = target.cx + dx;
  await page.move(target.px, target.cy);
  const state = await page.until(async () => {
    const now = await page.state();
    return now.highlights.length > 0 && Math.abs(now.highlights[0].x - target.x) <= 1.5 ? now : null;
  }, `the hover highlight on ${selector}`);
  sameBox(state.highlights[0], target, "hover highlight");
  sameBox(state.host, { x: 0, y: 0, ...VIEW }, "host");
  assert.equal(await page.onTop(target.px, target.cy), true, `the overlay is on top at ${selector}`);
  // The fixture's targets and panels are white, so only the highlight border can colour this pixel.
  const [red, green, blue] = await page.pixel(target.x + 1, target.cy);
  assert.ok(red < 250 || green < 250 || blue < 250, `the highlight border paints over ${selector}`);
  assert.equal(state.open, true, "the host is in the Top Layer");
  return target;
}

// Selects the element, types a comment with real input and submits it.
async function annotate(page, selector, comment, dx = 0) {
  const count = page.submitted.length;
  const target = await hover(page, selector, dx);
  await page.click(target.px, target.cy);
  const opened = await page.until(async () => {
    const now = await page.state();
    return now.composer ? now : null;
  }, "the comment composer");
  assert.equal(await page.onTop(opened.composer.cx, opened.composer.cy), true, "the composer is on top");
  await page.click(opened.composer.cx, opened.composer.cy);
  await page.type(comment);
  const typed = await page.state();
  assert.equal(typed.value, comment, "the composer takes the typed comment");
  assert.equal(typed.typing, true, "the composer keeps the focus");
  await page.key("Enter", "Enter", 13, "\r");
  await page.until(() => page.submitted.length === count + 1, "the submitted annotation");
  const sent = page.submitted[count];
  assert.equal(sent.comment, comment);
  // Pins of elements that are no longer rendered, in a closed modal for example, are hidden.
  const onTarget = (pin) => Math.abs(pin.cx - target.px) <= 1.5 && Math.abs(pin.cy - target.cy) <= 1.5;
  const pinned = await page.until(async () => {
    const now = await page.state();
    return !now.composer && now.pins.length <= count + 1 && now.pins.some(onTarget) ? now : null;
  }, "the pin of the new annotation");
  return { target, sent, state: pinned, pin: pinned.pins.find(onTarget) };
}

async function withPage(run, path, options) {
  const page = await openPage(path, options);
  try {
    await run(page);
    assert.deepEqual(page.errors, [], "no page errors");
  } finally {
    await page.close();
  }
}

test("a normal page: the host leaves the Top Layer when annotate mode ends", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    let state = await page.state();
    assert.deepEqual([state.parent, state.open], ["body", false], "idle: a plain layer in the body");

    assert.equal(await page.setMode(true), true);
    const { sent, state: after } = await annotate(page, "#page-target", "page comment");
    assert.match(sent.element, /Page target/);
    assert.equal(after.parent, "body");

    // A page pin stores document coordinates and follows the window scroll.
    const before = after.pins[0];
    await page.evaluate("window.scrollTo(0, 30)");
    state = await page.until(async () => {
      const now = await page.state();
      return now.pins[0] && Math.abs(now.pins[0].cy - (before.cy - 30)) <= 1.5 ? now : null;
    }, "the pin to follow the window scroll");
    near(state.pins[0].cx, before.cx, "pin x");

    assert.equal(await page.setMode(false), false);
    state = await page.until(async () => {
      const now = await page.state();
      return now.open ? null : now;
    }, "the host to leave the Top Layer");
    assert.equal(state.parent, "body");
    assert.deepEqual(state.pins, []);
  }),
);

test("a <dialog> opened with showModal() before the overlay mounts", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate('document.getElementById("native").showModal()');
    await page.inject();
    await page.setMode(true);
    const { sent, state } = await annotate(page, "#in-dialog", "dialog first");
    assert.match(sent.element, /In dialog/);
    assert.equal(
      state.parent,
      "native",
      "the host sits in the modal, which makes the rest of the page inert",
    );
    assert.equal(await page.evaluate('document.getElementById("native").open'), true);
  }),
);

test("a <dialog> opened with showModal() after the overlay mounts", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await hover(page, "#page-target");
    await page.evaluate('document.getElementById("native").showModal()');
    await page.until(
      async () => (await page.state())?.parent === "native",
      "the host to move into the dialog",
    );
    await annotate(page, "#in-dialog", "dialog later");

    // A second modal on top makes the first one inert, so the host moves again.
    await page.evaluate('document.getElementById("second").showModal()');
    await page.until(
      async () => (await page.state())?.parent === "second",
      "the host to move into the top dialog",
    );
    await annotate(page, "#in-second", "second dialog");

    await page.evaluate('document.getElementById("second").close()');
    await page.until(
      async () => (await page.state())?.parent === "native",
      "the host to return to the first dialog",
    );
    await hover(page, "#in-dialog", 50);

    await page.evaluate('document.getElementById("native").close()');
    await page.until(async () => (await page.state())?.parent === "body", "the host to return to the body");
    await annotate(page, "#page-target", "page after dialogs", 50);
  }),
);

test("a dialog the page removes takes the host out of the page; the overlay recovers", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    await page.until(
      async () => (await page.state())?.parent === "native",
      "the host to move into the dialog",
    );
    await page.evaluate('document.getElementById("native").remove()');
    await page.until(async () => (await page.state())?.parent === "body", "the host to return to the body");
    await annotate(page, "#page-target", "after removal");
  }),
);

test("removing only the host from an open modal schedules recovery without input", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    await page.until(
      async () => (await page.state())?.parent === "native" && await page.onTop(450, 350),
      "the overlay inside the dialog",
    );
    await page.evaluate('document.getElementById("conn-annotation-host").remove()');
    await page.until(
      async () => {
        const state = await page.state();
        return state?.parent === "native" && state.open && await page.onTop(450, 350);
      },
      "the removed host to recover inside the dialog without input",
    );
    await annotate(page, "#in-dialog", "after host removal");
  }),
);

test("a dialog with a transform and clipping does not move or clip the overlay", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("moved").showModal()');
    const { state } = await annotate(page, "#in-moved", "moved dialog");
    assert.equal(state.parent, "moved");
  }),
);

test("a pin inside a scrolling modal follows its element", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    const { state } = await annotate(page, "#in-dialog", "scrolling pin");
    const pin = state.pins[0];

    const scrollTo = (top) => page.evaluate(`document.querySelector("#native .body").scrollTop = ${top}`);
    await scrollTo(30);
    const moved = await page.until(async () => {
      const now = await page.state();
      return now.pins[0] && Math.abs(now.pins[0].cy - (pin.cy - 30)) <= 1.5 ? now : null;
    }, "the pin to follow the modal scroll");
    near(moved.pins[0].cx, pin.cx, "pin x");

    // Scrolled out of the modal's view, the pin must not float over the page behind the modal.
    await scrollTo(600);
    await page.until(async () => (await page.state()).pins.length === 0, "the clipped pin to hide");
    await scrollTo(0);
    const back = await page.until(async () => {
      const now = await page.state();
      return now.pins[0] ? now : null;
    }, "the pin to return");
    near(back.pins[0].cy, pin.cy, "pin y");

    // The open composer and its marker follow the element too.
    const target = await page.rect("#in-dialog");
    await page.click(target.cx + 40, target.cy);
    const opened = await page.until(async () => {
      const now = await page.state();
      return now.composer && now.plus ? now : null;
    }, "the composer");
    await scrollTo(20);
    const followed = await page.until(async () => {
      const now = await page.state();
      return now.plus && Math.abs(now.plus.cy - (opened.plus.cy - 20)) <= 1.5 ? now : null;
    }, "the draft marker to follow the modal scroll");
    near(followed.composer.y, opened.composer.y - 20, "composer y");
    sameBox(followed.highlights.at(-1), await page.rect("#in-dialog"), "selection highlight");
  }),
);

test("editing a pin inside a scrolled modal keeps the pin on its element", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    const { state } = await annotate(page, "#in-dialog", "first");
    await page.evaluate('document.querySelector("#native .body").scrollTop = 25');
    const scrolled = await page.until(async () => {
      const now = await page.state();
      return now.pins[0] && Math.abs(now.pins[0].cy - (state.pins[0].cy - 25)) <= 1.5 ? now : null;
    }, "the pin to follow the modal scroll");

    // A press on the pin opens its comment; the highlight frames the element where it is now.
    await page.click(scrolled.pins[0].cx, scrolled.pins[0].cy);
    const editing = await page.until(async () => {
      const now = await page.state();
      return now.composer && now.value === "first" ? now : null;
    }, "the composer with the stored comment");
    sameBox(editing.highlights.at(-1), await page.rect("#in-dialog"), "selection highlight");
    await page.click(editing.composer.cx, editing.composer.cy);
    await page.key("End", "End", 35);
    await page.type(" edited");
    await page.key("Enter", "Enter", 13, "\r");
    await page.until(() => page.submitted.length === 2, "the edited annotation");
    assert.equal(page.submitted[1].comment, "first edited");
    assert.equal(page.submitted[1].id, page.submitted[0].id);
    const after = await page.until(async () => {
      const now = await page.state();
      return now.pins.length === 1 && !now.composer ? now : null;
    }, "the pin after the edit");
    near(after.pins[0].cy, scrolled.pins[0].cy, "pin y");
    near(after.pins[0].cx, scrolled.pins[0].cx, "pin x");
  }),
);

test("a [popover] modal stays open while its elements are annotated", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("pop").showPopover()');
    const { sent, state } = await annotate(page, "#in-popover", "popover comment");
    assert.match(sent.element, /In popover/);
    assert.equal(
      state.parent,
      "pop",
      "the host sits in the popover, so a press on the composer is not a press outside it",
    );
    assert.equal(await page.evaluate('document.getElementById("pop").matches(":popover-open")'), true);
  }),
);

test("a [popover] modal opened before the overlay mounts", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate('document.getElementById("pop").showPopover()');
    await page.inject();
    await page.setMode(true);
    await annotate(page, "#in-popover", "popover first");
    assert.equal(await page.evaluate('document.getElementById("pop").matches(":popover-open")'), true);
  }),
);

test("an element that enters the Top Layer later does not cover the overlay", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await hover(page, "#page-target");
    // A manual popover over the whole view does not hold the host; the host re-enters the Top Layer above it.
    await page.evaluate('document.getElementById("tip").showPopover()');
    await page.until(
      async () =>
        (await page.evaluate('document.getElementById("tip").matches(":popover-open")')) &&
        (await page.onTop(450, 350)),
      "the overlay to return above the newer popover",
    );
    const state = await page.state();
    assert.deepEqual([state.parent, state.open], ["body", true]);
  }),
);

for (const type of ["transitionend", "animationend"]) {
  test(`a lower stacked script modal's ${type} preserves the upper host placement`, { skip }, () =>
    withPage(async (page) => {
      await page.inject();
      await page.setMode(true);
      await page.evaluate('window.mountLate("visibility"); window.openLate()');
      await page.until(async () => (await page.state())?.parent === "late", "the lower modal to hold the host");
      await page.evaluate("window.openSide()");
      await page.until(async () => (await page.state())?.parent === "side", "the upper modal to hold the host");
      const changes = await page.evaluate(`window.__t.hostTogglesForEvent(document.getElementById("late"), "${type}")`);
      assert.equal((await page.state()).parent, "side", "the upper modal keeps the host");
      assert.deepEqual(changes, { hidePopover: 0, showPopover: 0 }, "an unchanged stack does not hide and re-show the host");
      assert.equal(await page.onTop(450, 350), true);
    }),
  );

  for (const [id, open, selector] of [["native", "showModal", "dialog:modal"], ["pop", "showPopover", ":popover-open"]]) {
    test(`a ${selector} modal's ${type} does not re-toggle the host`, { skip }, () =>
      withPage(async (page) => {
        await page.inject();
        await page.setMode(true);
        await page.until(async () => (await page.state())?.open, "the overlay to open");
        const changes = await page.evaluate(`(async () => {
          const modal = document.getElementById("${id}");
          const toggled = new Promise(resolve => modal.addEventListener("toggle", resolve, { once: true }));
          modal.${open}();
          // A press checks placement synchronously, before Chrome delivers the queued toggle.
          modal.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
          if (window.__t.state().parent !== modal.id || !window.__t.onTop(450, 350))
            throw new Error("The overlay must already be on top inside the modal");
          await toggled;
          return window.__t.hostTogglesForEvent(modal, "${type}");
        })()`);
        assert.equal(await page.evaluate(`document.getElementById("${id}").matches("${selector}")`), true);
        assert.deepEqual(changes, { hidePopover: 0, showPopover: 0 }, "an unchanged Top Layer does not re-toggle the host");
        assert.equal((await page.state()).parent, id);
        assert.equal(await page.onTop(450, 350), true);
      }),
    );
  }
}

test("failed placement candidates settle until an undiscovered shadow modal is found", { skip }, () =>
  withPage(async (page) => {
    // The document dialog is visible, but the unhovered shadow dialog makes every known holder inert.
    await page.evaluate('window.openSide(); document.getElementById("shadow-modal").open()');
    await page.inject();
    await page.setMode(true);
    await page.until(async () => (await page.state())?.open, "the fallback host to open");
    assert.equal((await page.state()).parent, "body");
    assert.equal(await page.onTop(1, 1), false, "the unknown modal blocks fallback input");
    const moves = await page.evaluate(`(async () => {
      const host = document.getElementById("conn-annotation-host");
      let moves = 0;
      const observer = new MutationObserver(records => {
        for (const record of records) if ([...record.addedNodes].includes(host)) moves++;
      });
      observer.observe(document.body, { childList: true, subtree: true });
      for (let frame = 0; frame < 8; frame++) await new Promise(requestAnimationFrame);
      const idle = moves;
      // Independent page events must also leave the failed, unchanged placement settled.
      for (let frame = 0; frame < 4; frame++) {
        document.body.dispatchEvent(new Event("transitionend", { bubbles: true }));
        await new Promise(requestAnimationFrame);
      }
      observer.disconnect();
      return { idle, afterEvents: moves };
    })()`);
    assert.deepEqual(moves, { idle: 0, afterEvents: 0 }, "failed candidates are not retried every frame");
    await hover(page, "#in-shadow");
    assert.equal((await page.state()).parent, "dialog", "discovering the modal retries placement");
    assert.equal(await page.onTop(450, 350), true);
  }),
);

test("a same-tick popover re-open raises the overlay again", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("tip").showPopover()');
    await page.until(() => page.onTop(450, 350), "the overlay above the popover");
    await page.evaluate(`(() => {
      const popover = document.getElementById("tip");
      popover.hidePopover();
      popover.showPopover();
    })()`);
    // No hover or press may be needed to repair placement.
    await page.until(() => page.onTop(450, 350), "the overlay above the re-opened popover");
    assert.deepEqual([(await page.state()).parent, (await page.state()).open], ["body", true]);
  }),
);

test("a same-tick modal dialog re-open restores overlay input", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    await page.until(
      async () => (await page.state())?.parent === "native" && await page.onTop(450, 350),
      "the overlay inside the dialog",
    );
    await page.evaluate(`(() => {
      const dialog = document.getElementById("native");
      dialog.close();
      dialog.showModal();
    })()`);
    await page.until(() => page.onTop(450, 350), "the overlay above the re-opened dialog");
    assert.equal((await page.state()).parent, "native");
    await annotate(page, "#in-dialog", "after same-tick re-open");
  }),
);

for (const [attribute, closed, opened] of [["data-state", "closed", "open"], ["aria-hidden", "true", "false"]]) {
  test(`a mounted script dialog opens and closes via ${attribute} alone`, { skip }, () =>
    withPage(async (page) => {
      await page.evaluate(`(() => {
        const style = document.createElement("style");
        style.textContent = '#late[${attribute}="${closed}"] { display: none; }';
        document.head.appendChild(style);
        window.mountLate("visibility");
        const modal = document.getElementById("late");
        modal.style.visibility = "";
        modal.setAttribute("${attribute}", "${closed}");
      })()`);
      await page.inject();
      await page.setMode(true);
      await page.until(async () => (await page.state())?.open, "the overlay to open");
      assert.equal((await page.state()).parent, "body");
      await page.evaluate(`document.getElementById("late").setAttribute("${attribute}", "${opened}")`);
      await page.until(async () => (await page.state())?.parent === "late", "placement after the state opens");
      await annotate(page, "#in-late", `opened via ${attribute}`);
      await page.evaluate(`document.getElementById("late").setAttribute("${attribute}", "${closed}")`);
      await page.until(async () => (await page.state())?.parent === "body", "placement after the state closes");
      await annotate(page, "#page-target", `closed via ${attribute}`);
    }),
  );
}

test("a portal modal with the highest z-index, appended after the overlay mounts", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate("window.openPortal()");
    const { sent, state } = await annotate(page, "#in-portal", "portal comment");
    assert.match(sent.element, /In portal/);
    assert.equal(state.parent, "body");
  }),
);

test("a script modal that traps focus, closes on outside presses and makes the page inert", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await hover(page, "#page-target");
    await page.evaluate("window.openTrap()");
    const { state } = await annotate(page, "#in-trap", "trap comment");
    assert.equal(state.parent, "trap");
    assert.equal(state.inert, false);
    assert.equal(await page.evaluate('!!document.getElementById("trap")'), true, "the modal is still open");
  }),
);

test("a modal <dialog> inside a shadow root", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("shadow-modal").open()');
    const { sent, state } = await annotate(page, "#in-shadow", "shadow comment");
    assert.match(sent.element, /In shadow/);
    assert.equal(state.parent, "dialog");

    // `close` and `toggle` do not leave the shadow root, and the document's observer does not
    // see into it. The host must still leave the closed dialog.
    await page.evaluate('document.getElementById("shadow-modal").close()');
    await page.until(async () => (await page.state())?.parent === "body", "the host to leave the closed dialog");
    await annotate(page, "#page-target", "after the shadow dialog closed");

    await page.evaluate('document.getElementById("shadow-modal").open()');
    await page.until(async () => (await page.state())?.parent === "dialog", "the host to return before hovering");
    await hover(page, "#in-shadow", 50);
    await page.evaluate('document.getElementById("shadow-modal").drop()');
    await page.until(async () => (await page.state())?.parent === "body", "the host to leave the removed dialog");
    await annotate(page, "#page-target", "after the shadow dialog was removed", 50);
  }),
);

test("a native dialog that closes hands the host to a script dialog that stays open", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    await page.until(async () => (await page.state())?.parent === "native", "the host to move into the dialog");
    // The script dialog opens later, so it leads, but the modal dialog makes it inert.
    await page.evaluate("window.openSide()");
    await annotate(page, "#in-dialog", "while both are open");
    assert.equal((await page.state()).parent, "native", "an inert holder does not get the host");

    await page.evaluate('document.getElementById("native").close()');
    await page.until(async () => (await page.state())?.parent === "side", "the host to move into the open dialog");
    const { state } = await annotate(page, "#in-side", "after the native dialog closed");
    assert.equal(state.parent, "side");
  }),
);

test("a native dialog that closes hands the host to a popover that stays open", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    await page.until(async () => (await page.state())?.parent === "native", "the host to move into the dialog");
    await page.evaluate('document.getElementById("pop").showPopover()');
    await page.until(
      async () => (await page.evaluate('document.getElementById("pop").matches(":popover-open")')) && (await page.state()),
      "the popover",
    );
    await page.evaluate('document.getElementById("native").close()');
    await page.until(async () => (await page.state())?.parent === "pop", "the host to move into the open popover");
    await annotate(page, "#in-popover", "after the native dialog closed");
    assert.equal(await page.evaluate('document.getElementById("pop").matches(":popover-open")'), true);
  }),
);

for (const how of ["visibility", "opacity", "inert"]) {
  test(`a script dialog mounted with ${how} off holds the host only once it opens`, { skip }, () =>
    withPage(async (page) => {
      await page.evaluate(`window.mountLate(${JSON.stringify(how)})`);
      await page.inject();
      await page.setMode(true);
      const { state } = await annotate(page, "#page-target", "before it opens");
      assert.equal(state.parent, "body", "a dialog that is not open does not hold the host");

      await page.evaluate("window.openLate()");
      await page.until(async () => (await page.state())?.parent === "late", "the host to move into the opened dialog");
      const opened = await annotate(page, "#in-late", "after it opened");
      assert.equal(opened.state.parent, "late");
    }),
  );
}

test("presses on the composer and on a pin do not reach a modal's own dismiss handlers", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate("window.openBubble()");
    const open = () => page.evaluate('!!document.getElementById("bubble")');
    const target = await hover(page, "#in-bubble");
    await page.click(target.cx, target.cy);
    const opened = await page.until(async () => {
      const now = await page.state();
      return now.composer ? now : null;
    }, "the composer");
    assert.equal(opened.parent, "bubble");
    // The composer is wider than the gap to the panel's edge, so its left end is outside the panel.
    const panel = await page.rect("#bubble .panel");
    const outside = opened.composer.x + 5;
    assert.ok(outside < panel.x, "the press lands outside the panel");
    await page.click(outside, opened.composer.cy);
    await page.type("bubble comment");
    assert.equal((await page.state()).value, "bubble comment");
    assert.equal(await open(), true, "a press on the composer left the modal open");
    await page.key("Enter", "Enter", 13, "\r");
    await page.until(() => page.submitted.length === 1, "the submitted annotation");
    const pinned = await page.until(async () => {
      const now = await page.state();
      return now.pins.length === 1 && !now.composer ? now : null;
    }, "the pin");

    await page.click(pinned.pins[0].cx, pinned.pins[0].cy);
    await page.until(async () => (await page.state()).value === "bubble comment", "the pin's comment");
    assert.equal(await open(), true, "a press on the pin left the modal open");
    assert.equal((await page.state()).parent, "bubble");
  }),
);

test("a modal dialog that is hidden around a visible panel", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("veiled").showModal()');
    const { state } = await annotate(page, "#in-veiled", "veiled comment");
    assert.equal(state.parent, "veiled");
  }),
);

test("page ::backdrop styles do not paint a backdrop for the overlay", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate('document.documentElement.classList.add("tinted")');
    await page.inject();
    await page.setMode(true);
    await hover(page, "#page-target");
    assert.deepEqual(await page.pixel(600, 400), [255, 255, 255], "the page keeps its own colour");
  }),
);

test("a pin on the modal itself ignores clipping above the modal", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("wrapped").showModal()');
    const { state } = await annotate(page, "#wrapped", "on the dialog");
    assert.equal(state.parent, "wrapped");
    near(state.pins[0].cx, 450, "pin x");
    near(state.pins[0].cy, 350, "pin y");
  }),
);

test("keys typed in the composer do not reach page shortcuts or close the modal", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    await page.evaluate('document.getElementById("native").showModal()');
    const target = await hover(page, "#in-dialog");
    await page.click(target.cx, target.cy);
    const opened = await page.until(async () => {
      const now = await page.state();
      return now.composer ? now : null;
    }, "the composer");
    await page.click(opened.composer.cx, opened.composer.cy);
    await page.evaluate("window.keys.length = 0");
    await page.key("a", "KeyA", 65, "a");
    await page.key("ArrowLeft", "ArrowLeft", 37);
    assert.equal((await page.state()).value, "a");
    assert.deepEqual(await page.evaluate("window.keys"), [], "the page saw no key from the composer");

    await page.key("Escape", "Escape", 27);
    await page.until(async () => !(await page.state()).composer, "Escape to close the composer");
    assert.equal(
      await page.evaluate('document.getElementById("native").open'),
      true,
      "Escape left the dialog open",
    );
  }),
);

// ── Pins anchored to their element outside modals ─────────────────────────────────────────────

const scrollPane = (page, selector, top) =>
  page.evaluate(`document.querySelector(${JSON.stringify(selector)}).scrollTop = ${top}`);

// Waits for a pin at (x, y) and returns the state.
const pinAt = (page, x, y, what) =>
  page.until(async () => {
    const now = await page.state();
    return now.pins.some((pin) => Math.abs(pin.cx - x) <= 1.5 && Math.abs(pin.cy - y) <= 1.5) ? now : null;
  }, what);

test("a pin in an inner scroll container follows its element and hides outside the container", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target, sent } = await annotate(page, "#in-pane", "pane pin");
    assert.equal(await page.evaluate("window.scrollY"), 0, "the window does not scroll");
    assert.equal(sent.metadata?.connAnchor?.selector, "#in-pane", "the anchor is stored with the annotation");
    assert.ok(sent.metadata.connAnchor.fx >= 0 && sent.metadata.connAnchor.fx <= 1, "fx is relative");

    await scrollPane(page, "#pane", 50);
    await pinAt(page, target.px, target.cy - 50, "the pin to follow the pane scroll");

    // Still inside the viewport, but above the pane's visible box.
    await scrollPane(page, "#pane", 190);
    await page.until(async () => (await page.state()).pins.length === 0, "the clipped pin to hide");

    await scrollPane(page, "#pane", 0);
    await pinAt(page, target.px, target.cy, "the pin to come back");
  }, "/pane"),
);

test("a pin in a fixed app shell follows its scrolling pane", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target, sent } = await annotate(page, ".shell-target", "shell pin");
    const selector = sent.metadata?.connAnchor?.selector;
    assert.ok(selector, "the anchor has a selector");
    assert.equal(
      await page.evaluate(`document.querySelector(${JSON.stringify(selector)})?.textContent`),
      "In shell",
      `the selector ${selector} finds the element`,
    );

    await scrollPane(page, "#shell main", 100);
    const moved = await page.rect(".shell-target");
    near(moved.cy, target.cy - 100, "the element scrolled");
    await pinAt(page, target.px, moved.cy, "the pin to follow the shell's pane");

    await scrollPane(page, "#shell main", 400);
    await page.until(async () => (await page.state()).pins.length === 0, "the pin above the pane to hide");
  }, "/shell"),
);

test("a pin stays on its element when the viewport width changes", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#right", "right pin");
    await page.resize(600);
    const moved = await page.until(async () => {
      const now = await page.rect("#right");
      return Math.abs(now.cx - (target.cx - 300)) <= 1.5 ? now : null;
    }, "the element to move with the right edge");
    await pinAt(page, moved.cx, moved.cy, "the pin to follow the element");
    await page.resize(VIEW.width);
    await pinAt(page, target.px, target.cy, "the pin to return with the element");
  }, "/pane"),
);

test("a reloaded page puts pins back on their elements, also inside a shadow root", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const pane = await annotate(page, "#in-pane", "pane before reload");
    const card = await annotate(page, ".card-button", "card before reload");
    assert.equal(card.sent.metadata?.connAnchor?.selector, "body > x-card >>> div > button");

    await page.reload();
    // Scrolled before the overlay loads: stored page coordinates would put the pin 50px too low.
    await scrollPane(page, "#pane", 50);
    await page.inject();
    await page.setMode(true);
    await pinAt(page, pane.target.px, pane.target.cy - 50, "the pane pin on its element");
    await pinAt(page, card.target.px, card.target.cy, "the card pin on its element");

    await scrollPane(page, "#pane", 0);
    await pinAt(page, pane.target.px, pane.target.cy, "the restored pin to follow the pane scroll");
  }, "/pane"),
);

test("a pin stays anchored after annotate mode ends", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#in-pane", "mode pin");
    assert.equal(await page.setMode(false), false);
    await page.until(async () => (await page.state()).pins.length === 0, "the pins to hide with annotate mode");
    await scrollPane(page, "#pane", 50);
    await page.setMode(true);
    await pinAt(page, target.px, target.cy - 50, "the pin on its scrolled element");
  }, "/pane"),
);

test("a pin whose element is gone falls back to its stored position", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#in-pane", "gone pin");
    await scrollPane(page, "#pane", 50);
    await pinAt(page, target.px, target.cy - 50, "the pin to follow the pane scroll");
    await page.evaluate('document.getElementById("in-pane").remove()');
    await pinAt(page, target.px, target.cy, "the pin at its stored position");

    // After a reload: an element that is missing, and a stored selector that is not valid.
    await page.reload();
    await page.evaluate('document.getElementById("in-pane").remove()');
    await page.inject();
    await page.setMode(true);
    await pinAt(page, target.px, target.cy, "the pin at its stored position after a reload");

    page.submitted[0].metadata.connAnchor.selector = "::not-valid((";
    await page.reload();
    await page.inject();
    await page.setMode(true);
    await pinAt(page, target.px, target.cy, "the pin at its stored position with a broken selector");
  }, "/pane"),
);

// Records what the overlay watches: ResizeObserver targets, the layout MutationObserver (the one
// that watches character data), and capture `scroll` listeners on shadow roots.
const WATCH = `(() => {
  const ro = new Map(), mo = new Set(), scroll = new Set();
  const R = ResizeObserver.prototype, M = MutationObserver.prototype, E = EventTarget.prototype;
  const [observe, unobserve, disconnect] = [R.observe, R.unobserve, R.disconnect];
  R.observe = function (target, ...rest) {
    if (!ro.has(this)) ro.set(this, new Set());
    ro.get(this).add(target);
    return observe.call(this, target, ...rest);
  };
  R.unobserve = function (target) {
    ro.get(this)?.delete(target);
    return unobserve.call(this, target);
  };
  R.disconnect = function () {
    ro.delete(this);
    return disconnect.call(this);
  };
  const [mObserve, mDisconnect] = [M.observe, M.disconnect];
  M.observe = function (target, options) {
    if (options && options.characterData === true) mo.add(this);
    return mObserve.call(this, target, options);
  };
  M.disconnect = function () {
    mo.delete(this);
    return mDisconnect.call(this);
  };
  const [add, remove] = [E.addEventListener, E.removeEventListener];
  E.addEventListener = function (type, listener, options) {
    if (this instanceof ShadowRoot && type === "scroll") scroll.add(this);
    return add.call(this, type, listener, options);
  };
  E.removeEventListener = function (type, listener, options) {
    if (this instanceof ShadowRoot && type === "scroll") scroll.delete(this);
    return remove.call(this, type, listener, options);
  };
  // Pending animation frames, the most of them that re-render pins at once (frames that the
  // overlay's \`connReflow*\` functions request), and the overlay's transition and animation listeners.
  const frames = new Set(), reflows = new Set(), motion = new Set(), loads = new Set();
  const reflowCaller = /at connReflow/;
  let maxReflows = 0;
  window.__watchReset = () => (maxReflows = reflows.size);
  const [raf, caf] = [window.requestAnimationFrame, window.cancelAnimationFrame];
  window.requestAnimationFrame = function (callback) {
    const id = raf.call(window, (time) => {
      frames.delete(id);
      reflows.delete(id);
      callback(time);
    });
    frames.add(id);
    if (reflowCaller.test(new Error().stack)) reflows.add(id);
    maxReflows = Math.max(maxReflows, reflows.size);
    return id;
  };
  window.cancelAnimationFrame = function (id) {
    frames.delete(id);
    reflows.delete(id);
    return caf.call(window, id);
  };
  const [add2, remove2] = [E.addEventListener, E.removeEventListener];
  E.addEventListener = function (type, listener, options) {
    if (listener && listener.name === "connReflowMotion") motion.add(this);
    if (listener && /^connReflow(Loaded|FontsLoaded)$/.test(listener.name)) loads.add(this);
    return add2.call(this, type, listener, options);
  };
  E.removeEventListener = function (type, listener, options) {
    if (listener && listener.name === "connReflowMotion") motion.delete(this);
    if (listener && /^connReflow(Loaded|FontsLoaded)$/.test(listener.name)) loads.delete(this);
    return remove2.call(this, type, listener, options);
  };
  window.__watch = () => ({
    frames: frames.size,
    maxReflows,
    motion: motion.size,
    loads: loads.size,
    targets: [...ro.values()].flatMap((set) => [...set]).map((el) => el.id || el.className || el.localName),
    observers: ro.size,
    layout: mo.size,
    shadowScroll: scroll.size,
  });
})()`;
const watched = (page) => page.evaluate("window.__watch()");

test("a pin follows scrolling inside an open shadow root", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, ".shadow-target", "shadow pane pin");
    const scrollShadow = (top) =>
      page.evaluate(`document.querySelector("x-scroller").shadowRoot.querySelector(".pane").scrollTop = ${top}`);
    await scrollShadow(30);
    await pinAt(page, target.px, target.cy - 30, "the pin to follow the shadow pane");
    await scrollShadow(0);
    await pinAt(page, target.px, target.cy, "the pin to come back with the shadow pane");
  }, "/edge"),
);

test("clipping on one axis does not hide a pin past the other axis", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#axis-target", "axis pin");
    const box = await page.rect("#axis");
    assert.ok(target.cy > box.y + box.height, "the pin point is below the box, which clips only x");
    await page.evaluate('window.dispatchEvent(new Event("resize"))');
    await sleep(150);
    await pinAt(page, target.px, target.cy, "the pin to stay after a re-render");
  }, "/edge"),
);

test("a fixed element in a transformed scroll pane is clipped by that pane", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#held-target", "held pin");
    await scrollPane(page, "#held", 30);
    await pinAt(page, target.px, target.cy - 30, "the pin to follow the fixed element in the pane");
    await scrollPane(page, "#held", 100);
    const moved = await page.rect("#held-target");
    const pane = await page.rect("#held");
    assert.ok(moved.cy < pane.y && moved.cy > 0, "the element is above the pane, inside the viewport");
    await page.until(async () => (await page.state()).pins.length === 0, "the clipped pin to hide");
  }, "/edge"),
);

test("a layout shift that moves the element moves its pin", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#shift-target", "shift pin");
    // Let the submit reply and its re-render settle, so only the shift itself can move the pin.
    await sleep(500);
    const size = await page.evaluate("[document.body.offsetHeight, document.documentElement.scrollHeight].join()");
    await page.evaluate('document.getElementById("lead").style.height = "80px"');
    const moved = await page.rect("#shift-target");
    near(moved.cy, target.cy + 60, "the element moved");
    assert.equal(
      await page.evaluate("[document.body.offsetHeight, document.documentElement.scrollHeight].join()"),
      size,
      "the page keeps its size",
    );
    await pinAt(page, target.px, moved.cy, "the pin to follow the layout shift");
  }, "/edge"),
);

test("a selector that matches more than one element after a reload falls back to the stored position", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target, sent } = await annotate(page, "#amb-target", "ambiguous pin");
    assert.equal(sent.metadata?.connAnchor?.selector, "#amb-target");

    await page.reload();
    // A second element with the same id, first in document order, somewhere else.
    await page.evaluate(`(() => {
      const twin = document.createElement("button");
      twin.id = "amb-target";
      twin.style.cssText = "position:absolute;left:400px;top:600px;width:160px;height:40px;margin:0;border:0";
      document.body.insertBefore(twin, document.body.firstChild);
    })()`);
    const twin = await page.evaluate('(() => { const r = document.querySelector("#amb-target").getBoundingClientRect(); return { cx: r.x + r.width / 2, cy: r.y + r.height / 2 }; })()');
    assert.ok(Math.abs(twin.cy - target.cy) > 100, "the first match is elsewhere");
    await page.inject();
    await page.setMode(true);
    const state = await pinAt(page, target.px, target.cy, "the pin at its stored position");
    assert.ok(
      !state.pins.some((pin) => Math.abs(pin.cy - twin.cy) <= 30),
      "no pin on the other element with the same selector",
    );
  }, "/edge"),
);

test("the overlay releases what it watches when drafts close, pins go and annotate mode ends", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    let now = await watched(page);
    assert.deepEqual([now.observers, now.layout, now.shadowScroll], [0, 0, 0], "nothing is watched before a pin exists");

    await page.setMode(true);
    await annotate(page, "#in-pane", "watched pin");
    now = await page.until(async () => {
      const w = await watched(page);
      return w.targets.includes("in-pane") && w.layout === 1 ? w : null;
    }, "the pin's element to be watched");
    assert.equal(now.shadowScroll, 0);

    // A draft in a shadow root watches its element and root until it closes.
    const card = await hover(page, ".card-button");
    await page.click(card.px, card.cy);
    await page.until(async () => (await page.state()).composer, "the composer");
    await page.until(async () => {
      const w = await watched(page);
      return w.targets.includes("card-button") && w.shadowScroll === 1;
    }, "the draft's element and shadow root to be watched");
    await page.key("Escape", "Escape", 27);
    await page.until(async () => !(await page.state()).composer, "Escape to close the composer");
    now = await page.until(async () => {
      const w = await watched(page);
      return !w.targets.includes("card-button") && w.shadowScroll === 0 ? w : null;
    }, "the cancelled draft to be released");
    assert.ok(now.targets.includes("in-pane"), "the pin is still watched");

    // A resolved annotation's pin goes, and with it everything the overlay watched.
    page.submitted[0].status = "resolved";
    await page.evaluate("window.__connAnnotationsChanged()");
    await page.until(async () => (await page.state()).pins.length === 0, "the resolved pin to go");
    await page.until(async () => {
      const w = await watched(page);
      return w.observers === 0 && w.layout === 0 && w.shadowScroll === 0;
    }, "the pruned pin to be released");

    // Annotate mode ends: nothing to position, nothing watched.
    await annotate(page, "#right", "second pin");
    await page.until(async () => (await watched(page)).targets.includes("right"), "the new pin to be watched");
    await page.setMode(false);
    await page.until(async () => {
      const w = await watched(page);
      return w.observers === 0 && w.layout === 0 && w.shadowScroll === 0;
    }, "everything to be released when annotate mode ends");
  }, "/pane"),
);

test("a fixed element in a pane with the translate property is clipped by that pane", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#slid-target", "slid pin");
    assert.equal(await page.evaluate('getComputedStyle(document.getElementById("slid")).translate'), "0px");
    await scrollPane(page, "#slid", 30);
    await pinAt(page, target.px, target.cy - 30, "the pin to follow the fixed element in the pane");
    await scrollPane(page, "#slid", 100);
    const moved = await page.rect("#slid-target");
    const pane = await page.rect("#slid");
    assert.ok(moved.cy < pane.y && moved.cy > 0, "the element is above the pane, inside the viewport");
    await page.until(async () => (await page.state()).pins.length === 0, "the clipped pin to hide");
  }, "/edge"),
);

test("a shadow-root element that leaves and comes back gets its pin back", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, ".card-button", "returning pin");
    await page.evaluate(`(() => {
      window.card = document.querySelector("x-card").shadowRoot.querySelector(".card-button");
      window.card.remove();
    })()`);
    // Several frames pass and the overlay renders without the element.
    await sleep(300);
    await page.evaluate(`(() => {
      window.card.style.marginTop = "100px";
      document.querySelector("x-card").shadowRoot.querySelector("div").appendChild(window.card);
    })()`);
    const back = await page.rect(".card-button");
    near(back.cy, target.cy + 60, "the element came back lower");
    await pinAt(page, target.px, back.cy, "the pin on the element that came back");
  }, "/pane"),
);

test("a pin follows its element through a CSS transition, then the overlay goes idle", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#shift-target", "transition pin");
    await sleep(500);
    await page.evaluate(`(() => {
      const lead = document.getElementById("lead");
      lead.style.transition = "height 450ms linear";
      lead.offsetHeight;
      lead.style.height = "80px";
    })()`);
    await sleep(700);
    const moved = await page.rect("#shift-target");
    near(moved.cy, target.cy + 60, "the transition finished");
    const state = await page.state();
    assert.ok(
      state.pins.some((pin) => Math.abs(pin.cx - target.px) <= 1.5 && Math.abs(pin.cy - moved.cy) <= 1.5),
      `the pin ends on the element: ${JSON.stringify(state.pins)}`,
    );

    // No frame loop once the transition ends; the listeners stay only while a pin is shown.
    let now = await page.until(async () => {
      const w = await watched(page);
      return w.frames === 0 ? w : null;
    }, "no pending animation frame");
    assert.ok(now.motion > 0, "transitions are listened for while a pin is shown");
    await page.setMode(false);
    now = await page.until(async () => {
      const w = await watched(page);
      return w.frames === 0 && w.motion === 0 && w.layout === 0 && w.observers === 0 ? w : null;
    }, "everything to be released when annotate mode ends");
  }, "/edge"),
);

// True when a pin sits on the element's current centre, read once.
async function pinOn(page, selector, x) {
  const box = await page.rect(selector);
  const state = await page.state();
  return {
    box,
    on: state.pins.some((pin) => Math.abs(pin.cx - x) <= 1.5 && Math.abs(pin.cy - box.cy) <= 1.5),
    pins: state.pins,
  };
}

test("a finite animation is followed on an element that also has an infinite one", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#shift-target", "mixed pin");
    await sleep(500);
    await page.evaluate('document.getElementById("lead").setAttribute("data-mixed", "")');
    // Half way through the 2s animation: only a frame loop keeps the pin on the element.
    await sleep(1_000);
    const now = await pinOn(page, "#shift-target", target.px);
    assert.ok(now.box.cy > target.cy + 15 && now.box.cy < target.cy + 45, "the finite animation is half way");
    assert.ok(now.on, `the pin follows the element during the animation: ${JSON.stringify(now.pins)}`);
    await pinAt(page, target.px, target.cy + 60, "the pin at the animation's end");
  }, "/edge"),
);

test("an infinite ::before animation starts no frame loop", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    await page.setMode(true);
    await annotate(page, "#amb-target", "pulse pin");
    await sleep(300);
    await page.evaluate('document.getElementById("amb-target").setAttribute("data-pulse", "")');
    // Within 2 seconds, six samples in a row with no pending frame.
    let quiet = 0;
    for (const deadline = Date.now() + 2_000; quiet < 6; await sleep(50)) {
      quiet = (await watched(page)).frames === 0 ? quiet + 1 : 0;
      assert.ok(Date.now() < deadline, "the overlay keeps requesting frames for an infinite animation");
    }
  }, "/edge"),
);

test("a transition longer than 10 seconds is followed to its end", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#shift-target", "long pin");
    await sleep(500);
    await page.evaluate(`(() => {
      const lead = document.getElementById("lead");
      lead.setAttribute("data-long", "");
      lead.offsetHeight;
      lead.setAttribute("data-tall", "");
    })()`);
    await sleep(100);
    // Eleven seconds pass on the page clock, and the transition jumps to 11.5s of its 14s.
    await page.evaluate(`(() => {
      const now = performance.now.bind(performance);
      window.realNow = now;
      performance.now = () => now() + 11_000;
      document.getElementById("lead").getAnimations()[0].currentTime = 11_500;
    })()`);
    const lead = await page.evaluate('document.getElementById("lead").getBoundingClientRect().height');
    near(lead, 20 + (60 * 11.5) / 14, "the transition is at 11.5s");
    await sleep(200);
    let now = await pinOn(page, "#shift-target", target.px);
    assert.ok(now.on, `the pin follows the long transition at 11.5s: ${JSON.stringify(now.pins)}`);
    assert.ok((await watched(page)).frames > 0, "the transition is still followed");

    await page.evaluate('document.getElementById("lead").getAnimations()[0].finish(); performance.now = window.realNow;');
    await pinAt(page, target.px, target.cy + 60, "the pin at the transition's end");
    await page.until(async () => (await watched(page)).frames === 0, "no pending frame after the end");
  }, "/edge"),
);

test("scrolls during a transition share one frame, and an end or cancel flushes and goes idle", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#shift-target", "overlap pin");
    await sleep(500);
    await page.until(async () => (await watched(page)).frames === 0, "an idle overlay");
    await page.evaluate("window.__watchReset()");
    await page.evaluate(`(() => {
      const lead = document.getElementById("lead");
      lead.setAttribute("data-ease", "");
      lead.offsetHeight;
      lead.setAttribute("data-tall", "");
    })()`);
    for (let step = 1; step <= 10; step++) {
      await scrollPane(page, "#held", step * 5);
      await sleep(30);
    }
    await sleep(400);
    await pinAt(page, target.px, target.cy + 60, "the pin at the transition's end");
    await page.until(async () => (await watched(page)).frames === 0, "no pending frame after the end");
    assert.equal((await watched(page)).maxReflows, 1, "at most one pending re-render while scrolls and motion overlap");

    // A transition cancelled half way: the element jumps to its end and the pin follows.
    await page.evaluate("window.__watchReset()");
    await page.evaluate('document.getElementById("lead").removeAttribute("data-tall")');
    await sleep(150);
    const halfway = await page.rect("#shift-target");
    assert.ok(halfway.cy > target.cy + 5 && halfway.cy < target.cy + 55, "the transition back is running");
    await page.evaluate('document.getElementById("lead").removeAttribute("data-ease")');
    await pinAt(page, target.px, target.cy, "the pin after the cancelled transition");
    await page.until(async () => (await watched(page)).frames === 0, "no pending frame after the cancel");
    assert.equal((await watched(page)).maxReflows, 1, "at most one pending re-render");
  }, "/edge"),
);

test("a paused animation leaves the overlay idle, and the pin follows it again when it resumes", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#shift-target", "paused pin");
    await sleep(500);
    const lead = 'document.getElementById("lead")';
    const followed = async (what) => {
      const now = await pinOn(page, "#shift-target", target.px);
      assert.ok(now.box.cy > target.cy + 2 && now.box.cy < target.cy + 58, `${what}: the animation is under way`);
      assert.ok(now.on, `${what}: the pin is on the element: ${JSON.stringify(now.pins)}`);
    };
    // Paused, the element stands still and no frame is requested.
    const idleWhilePaused = async (what) => {
      await page.until(async () => (await watched(page)).frames === 0, `${what}: no pending frame`);
      const before = await page.rect("#shift-target");
      await sleep(300);
      const after = await page.rect("#shift-target");
      near(after.cy, before.cy, `${what}: the element stands still`);
      assert.equal((await watched(page)).frames, 0, `${what}: still no pending frame`);
    };

    await page.evaluate(`${lead}.setAttribute("data-slow", "")`);
    await sleep(300);
    await followed("running");

    await page.evaluate(`${lead}.setAttribute("data-paused", "")`);
    await idleWhilePaused("paused by CSS");
    await page.evaluate(`${lead}.removeAttribute("data-paused")`);
    await sleep(300);
    await followed("resumed by CSS");

    await page.evaluate(`${lead}.getAnimations()[0].pause()`);
    await idleWhilePaused("paused by script");
    await page.evaluate(`${lead}.getAnimations()[0].play()`);
    await sleep(450);
    await followed("resumed by script");

    await pinAt(page, target.px, target.cy + 60, "the pin at the animation's end");
    await page.until(async () => (await watched(page)).frames === 0, "no pending frame after the end");
  }, "/edge"),
);

test("a pin hides while its element inherits visibility: hidden", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#amb-target", "visibility pin");
    await page.evaluate('document.getElementById("amb").style.visibility = "hidden"');
    await page.until(async () => (await page.state()).pins.length === 0, "the pin to hide with its parent");
    // A child that sets visibility: visible shows again inside a hidden parent.
    await page.evaluate('document.getElementById("amb-target").style.visibility = "visible"');
    await pinAt(page, target.px, target.cy, "the pin of the visible child");
    await page.evaluate('document.getElementById("amb-target").style.visibility = "collapse"');
    await page.until(async () => (await page.state()).pins.length === 0, "the pin to hide with visibility: collapse");
    await page.evaluate('document.getElementById("amb-target").style.visibility = ""; document.getElementById("amb").style.visibility = ""');
    await pinAt(page, target.px, target.cy, "the pin to come back");
  }, "/edge"),
);

test("an image that loads above the element in a scroll pane moves its pin", { skip }, () =>
  withPage(async (page) => {
    await page.evaluate(WATCH);
    await page.inject();
    await page.setMode(true);
    const { target } = await annotate(page, "#in-media", "media pin");
    await sleep(300);
    near((await page.rect("#in-media")).cy, target.cy, "the image has not arrived yet");
    const listening = await watched(page);
    assert.ok(listening.loads >= 2, `load and font listeners while a pin is shown: ${listening.loads}`);
    const mutated = await page.evaluate(`(() => {
      window.mutations = 0;
      new MutationObserver((records) => (window.mutations += records.length)).observe(document.documentElement, {
        subtree: true, childList: true, attributes: true, characterData: true,
      });
      return true;
    })()`);
    assert.ok(mutated);

    releaseHeld();
    const moved = await page.until(async () => {
      const now = await page.rect("#in-media");
      return Math.abs(now.cy - (target.cy + 70)) <= 1.5 ? now : null;
    }, "the image to push the element down");
    assert.equal(await page.evaluate("window.mutations"), 0, "the image loaded without a DOM mutation");
    assert.equal(moved.height, target.height, "the element keeps its size");
    await pinAt(page, target.px, moved.cy, "the pin on the pushed element");

    await page.setMode(false);
    await page.until(async () => (await watched(page)).loads === 0, "load and font listeners released when annotate mode ends");
  }, "/media", { untilReady: true }),
);

test("a pin in progress names the thread that claimed it", { skip }, () =>
  withPage(async (page) => {
    await page.inject();
    await page.setMode(true);
    const { pin } = await annotate(page, "#page-target", "claimed pin");
    // Conn's list reply carries `connClaimedBy` on an annotation in progress.
    page.submitted[0] = {
      ...page.submitted[0],
      status: "in_progress",
      revision: 2,
      claimedByThreadId: "thread-1",
      connClaimedBy: "Fix the header",
    };
    await page.evaluate("window.__connAnnotationsChanged()");
    // CEF in Conn draws no `title` tooltips, so the overlay draws the label itself.
    const marker = () =>
      page.evaluate(`(() => {
        const root = document.getElementById("conn-annotation-host")?.shadowRoot;
        const pin = root?.querySelector("[data-annotation-marker]");
        const label = root?.querySelector("[data-conn-claim-label]");
        return pin && {
          label: pin.getAttribute("aria-label"),
          text: label ? label.textContent : null,
          shown: label ? getComputedStyle(label).display !== "none" : false,
        };
      })()`);
    const claimed = await page.until(async () => {
      const now = await marker();
      return now && now.text ? now : null;
    }, "the pin in progress");
    assert.equal(claimed.text, "Claimed by Fix the header");
    assert.equal(claimed.label, "In progress annotation 1, claimed by Fix the header");
    assert.equal(claimed.shown, false, "the label waits for the pointer");
    await page.move(pin.cx, pin.cy);
    await page.until(async () => (await marker()).shown, "the label on hover");

    // The holder is renamed: same revision, new title.
    page.submitted[0] = { ...page.submitted[0], connClaimedBy: "Header and footer" };
    await page.evaluate("window.__connAnnotationsChanged()");
    await page.until(
      async () => (await marker()).text === "Claimed by Header and footer",
      "the renamed holder",
    );

    // Released: back to waiting, no claimer.
    const { connClaimedBy: _, claimedByThreadId: __, ...released } = page.submitted[0];
    page.submitted[0] = { ...released, status: "todo", revision: 3 };
    await page.evaluate("window.__connAnnotationsChanged()");
    const waiting = await page.until(async () => {
      const now = await marker();
      return now && now.text === null ? now : null;
    }, "the released pin");
    assert.equal(waiting.label, "Edit annotation 1");
  }),
);
