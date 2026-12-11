// The viewport fills the pane. Its center is in the chart's original SVG units.
// The Files panel draws the title and zoom control over the viewport's top edge: fit keeps
// `inset.top` clear, and every zoom change is reported so the native control shows it.
const viewport = host.querySelector('.flow-inline');
const svg = viewport.querySelector('svg');
const {width, height} = svg.viewBox.baseVal;
let centerX = width / 2;
let centerY = height / 2;
let scale = 1;
let fitted = true;
let reported;

// The canvas's dot grid is flow.css's chart pattern: one dot at (1.5, 1.5) in every 18-unit
// tile. The viewport's CSS background draws it and follows the chart. Where the dots would sit
// under 8 px or 36 px and more apart, the grid doubles or halves its step, so it keeps those dots.
const GRID = 18;
const DOT = 1.5;
function drawGrid(left, top) {
  let step = GRID;
  while (step * scale < 8) step *= 2;
  while (step * scale >= 36) step /= 2;
  const size = step * scale;
  // The background centers its dot in each tile.
  const offset = origin => (((DOT - origin) * scale - size / 2) % size + size) % size;
  viewport.style.backgroundSize = `${size}px ${size}px`;
  viewport.style.backgroundPosition = `${offset(left)}px ${offset(top)}px`;
}

// The chart's own card is hidden, so fit frames what the chart draws, not the card's margin.
let bounds;
function content() {
  if (!bounds) {
    const box = svg.getBBox();
    if (box.width > 0 && box.height > 0) bounds = box;
  }
  return bounds ?? {x: 0, y: 0, width, height};
}

function draw() {
  const w = viewport.clientWidth / scale;
  const h = viewport.clientHeight / scale;
  if (!w || !h) return;
  svg.setAttribute('viewBox', [centerX - w / 2, centerY - h / 2, w, h].join(' '));
  drawGrid(centerX - w / 2, centerY - h / 2);
  const percent = Math.max(1, Math.round(scale * 100));
  if (percent !== reported) {
    reported = percent;
    send({zoom: percent});
  }
}
function fitScale() {
  const box = content();
  return Math.min(Math.max(1, viewport.clientWidth - 2 * inset.edge) / box.width,
                  Math.max(1, viewport.clientHeight - inset.top - inset.edge) / box.height, 1);
}
function fit() {
  const box = content();
  scale = fitScale();
  centerX = box.x + box.width / 2;
  // Center the chart in the space under the panel's controls.
  centerY = box.y + box.height / 2 - (inset.top - inset.edge) / 2 / scale;
  fitted = true;
  draw();
}
function zoom(factor, offsetX = 0, offsetY = 0) {
  // Very large charts can fit below 10%. Allow zooming back to that overview.
  const next = Math.max(Math.min(0.1, fitScale()), Math.min(8, scale * factor));
  centerX += offsetX * (1 / scale - 1 / next);
  centerY += offsetY * (1 / scale - 1 / next);
  scale = next;
  fitted = false;
  draw();
}
function pan(dx, dy) {
  centerX += dx / scale;
  centerY += dy / scale;
  fitted = false;
  draw();
}
new ResizeObserver(() => fitted ? fit() : draw()).observe(viewport);
fit();
// The panel's zoom control calls these.
window.__connCanvas = {fit, zoomIn: () => zoom(1.25), zoomOut: () => zoom(1 / 1.25)};

viewport.addEventListener('wheel', event => {
  event.preventDefault();
  const unit = event.deltaMode === WheelEvent.DOM_DELTA_LINE ? 16
             : event.deltaMode === WheelEvent.DOM_DELTA_PAGE ? viewport.clientHeight : 1;
  if (event.ctrlKey || event.metaKey) {
    const rect = viewport.getBoundingClientRect();
    zoom(Math.exp(-event.deltaY * unit / 100), event.clientX - rect.x - rect.width / 2,
         event.clientY - rect.y - rect.height / 2);
  } else {
    pan(event.deltaX * unit, event.deltaY * unit);
  }
}, {passive: false});

const empty = target => !target.closest('.step');
let drag;
let dragged = false;
viewport.addEventListener('pointerdown', event => {
  dragged = false;
  if (event.button !== 0 || !empty(event.target)) return;
  drag = {id: event.pointerId, x: event.clientX, y: event.clientY};
  viewport.setPointerCapture(event.pointerId);
});
viewport.addEventListener('pointermove', event => {
  if (drag?.id !== event.pointerId) return;
  const dx = drag.x - event.clientX;
  const dy = drag.y - event.clientY;
  if (!dragged && Math.hypot(dx, dy) < 3) return;
  dragged = true;
  viewport.classList.add('dragging');
  pan(dx, dy);
  drag.x = event.clientX;
  drag.y = event.clientY;
});
viewport.addEventListener('lostpointercapture', () => {
  drag = undefined;
  viewport.classList.remove('dragging');
});
// Orbit clears the selected step on a background click. Keep it when panning.
viewport.addEventListener('click', event => {
  if (dragged) event.stopImmediatePropagation();
}, true);
viewport.addEventListener('dblclick', event => {
  if (empty(event.target)) fit();
});
document.addEventListener('keydown', event => {
  if (!(event.metaKey || event.ctrlKey) || event.altKey) return;
  switch (event.key) {
    case '0': fit(); break;
    case '=': case '+': zoom(1.25); break;
    case '-': zoom(1 / 1.25); break;
    default: return;
  }
  event.preventDefault();
});
