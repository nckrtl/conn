// The viewport fills the available pane. Its center is in the chart's original SVG units.
const viewport = host.querySelector('.flow-inline');
const svg = viewport.querySelector('svg');
const {width, height} = svg.viewBox.baseVal;
const controls = document.getElementById('controls');
const level = controls.querySelector('output');
viewport.append(controls);
controls.hidden = false;
let centerX = width / 2;
let centerY = height / 2;
let scale = 1;
let fitted = true;

function draw() {
  const w = viewport.clientWidth / scale;
  const h = viewport.clientHeight / scale;
  if (!w || !h) return;
  svg.setAttribute('viewBox', [centerX - w / 2, centerY - h / 2, w, h].join(' '));
  level.value = Math.round(scale * 100) + '%';
}
function fitScale() {
  return Math.min(Math.max(1, viewport.clientWidth - 24) / width,
                  Math.max(1, viewport.clientHeight - 24) / height, 1);
}
function fit() {
  scale = fitScale();
  centerX = width / 2;
  centerY = height / 2;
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

const empty = target => !target.closest('.step, #controls');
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
// Orbit clears the selected step on a background click. Keep it when panning or using controls.
viewport.addEventListener('click', event => {
  if (dragged) event.stopImmediatePropagation();
}, true);
controls.addEventListener('click', event => {
  event.stopPropagation();
  if (event.target.id === 'fit') fit();
  if (event.target.id === 'in') zoom(1.25);
  if (event.target.id === 'out') zoom(1 / 1.25);
});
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
