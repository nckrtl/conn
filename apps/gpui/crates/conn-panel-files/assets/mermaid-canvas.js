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
  drawPins(centerX - w / 2, centerY - h / 2);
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
// Annotations. The Files panel turns annotation mode on and off and sends this file's pins.
// A pin is a point in chart units; it is drawn with the chart, so it stays on that point. In
// annotation mode a click reports its chart point, with the step and lane under it, and shows
// a draft pin there until the panel saves or drops it.
const PIN = 22;
let annotating = false;
let pins = [];
let draft;
let draftAt;
const layer = document.createElement('div');
layer.className = 'conn-pins';
viewport.append(layer);
function pinElement(label, state, comment, claimedBy) {
  const pin = document.createElement('div');
  pin.className = 'conn-pin';
  pin.dataset.state = state;
  pin.textContent = label;
  if (comment) {
    const note = document.createElement('div');
    note.className = 'conn-pin-note';
    note.textContent = comment;
    // The thread working on it, while it is in progress.
    if (claimedBy) {
      const owner = document.createElement('div');
      owner.className = 'conn-pin-owner';
      owner.textContent = `Claimed by ${claimedBy}`;
      note.append(owner);
    }
    pin.append(note);
  }
  return pin;
}
function drawPins(left, top) {
  const place = (element, x, y) => {
    const sx = (x - left) * scale;
    const sy = (y - top) * scale;
    const shown = sx > -PIN && sy > -PIN && sx < viewport.clientWidth + PIN
      && sy < viewport.clientHeight + PIN;
    element.hidden = !shown;
    if (shown) element.style.transform = `translate(${sx - PIN / 2}px, ${sy - PIN / 2}px)`;
    // Near the right edge the comment opens to the pin's left.
    element.classList.toggle('flip', sx > viewport.clientWidth / 2);
    return shown && [sx, sy];
  };
  for (const pin of pins) place(pin.element, pin.x, pin.y);
  if (!draft) return;
  // The panel keeps its comment card beside the draft pin.
  const at = place(draft.element, draft.x, draft.y);
  const rect = viewport.getBoundingClientRect();
  const next = at ? [Math.round(rect.x + at[0]), Math.round(rect.y + at[1])] : null;
  if (String(next) !== String(draftAt)) {
    draftAt = next;
    send({draftAt: next});
  }
}
function setPins(list) {
  for (const pin of pins) pin.element.remove();
  pins = (Array.isArray(list) ? list : []).filter(p => Number.isFinite(p.x) && Number.isFinite(p.y))
    .map(p => ({x: p.x, y: p.y,
                element: pinElement(String(p.number), p.state, p.comment, p.claimedBy)}));
  for (const pin of pins) layer.append(pin.element);
  draw();
}
function clearDraft() {
  draft?.element.remove();
  draft = undefined;
  draftAt = undefined;
}
function setAnnotating(on) {
  annotating = on === true;
  viewport.classList.toggle('annotating', annotating);
  if (!annotating) clearDraft();
}
const label = element => element?.textContent.trim() || undefined;
// The step under a chart point, else the nearest one in its row.
function stepAt(x, y, target) {
  const direct = target?.closest?.('.step');
  if (direct) return direct;
  let best;
  for (const step of svg.querySelectorAll('.step')) {
    const box = step.getBBox();
    if (y < box.y - 6 || y > box.y + box.height + 6) continue;
    const distance = Math.max(box.x - x, 0, x - box.x - box.width);
    if (distance <= 120 && (!best || distance < best.distance)) best = {step, distance};
  }
  return best?.step;
}
function laneAt(x) {
  const lanes = [...svg.querySelectorAll('rect.lane')];
  const index = lanes.findIndex(lane => x >= lane.x.baseVal.value
    && x <= lane.x.baseVal.value + lane.width.baseVal.value);
  if (index < 0) return undefined;
  return {title: label(svg.querySelectorAll('text.ttl')[index]),
          sub: label(svg.querySelectorAll('text.sub')[index])};
}
function annotate(event, target) {
  const rect = viewport.getBoundingClientRect();
  const w = viewport.clientWidth / scale;
  const h = viewport.clientHeight / scale;
  const x = centerX - w / 2 + (event.clientX - rect.x) / scale;
  const y = centerY - h / 2 + (event.clientY - rect.y) / scale;
  const step = stepAt(x, y, target);
  clearDraft();
  draft = {x, y, element: pinElement('+', 'draft')};
  layer.append(draft.element);
  draw();
  send({annotate: {
    x, y, sx: event.clientX, sy: event.clientY,
    step: step && {index: Number(step.dataset.step), label: label(step.querySelector('.elbl, .lbl')),
                   detail: label(step.querySelector('.mono'))},
    lane: laneAt(x),
  }});
}

new ResizeObserver(() => fitted ? fit() : draw()).observe(viewport);
fit();
// The panel's zoom and annotation controls call these.
window.__connCanvas = {fit, zoomIn: () => zoom(1.25), zoomOut: () => zoom(1 / 1.25),
                       setPins, setAnnotating, clearDraft};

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
  // In annotation mode a drag pans from anywhere, a step too: a click there annotates it.
  if (event.button !== 0 || (!annotating && !empty(event.target))) return;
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
// Orbit clears the selected step on a background click. Keep it when panning. In annotation
// mode a click annotates instead of selecting a step.
// Outside annotation mode a pin passes its click on to the step under it.
let forwarding = false;
viewport.addEventListener('click', event => {
  if (forwarding) return;
  if (dragged) {
    event.stopImmediatePropagation();
    return;
  }
  // A pan's pointer capture makes the viewport the click's target: look under the pointer.
  const hit = document.elementFromPoint(event.clientX, event.clientY);
  const onPin = hit?.closest('.conn-pin');
  if (annotating && event.button === 0) {
    event.stopImmediatePropagation();
    if (!onPin) annotate(event, hit);
  } else if (onPin) {
    event.stopImmediatePropagation();
    const under = document.elementsFromPoint(event.clientX, event.clientY)
      .find(element => !element.closest('.conn-pins'));
    forwarding = true;
    try {
      under?.dispatchEvent(new MouseEvent('click', {
        bubbles: true, cancelable: true, button: event.button,
        clientX: event.clientX, clientY: event.clientY,
      }));
    } finally {
      forwarding = false;
    }
  }
}, true);
viewport.addEventListener('dblclick', event => {
  // A pan's pointer capture makes the viewport the target: look under the pointer, past pins.
  const under = document.elementsFromPoint(event.clientX, event.clientY)
    .find(element => !element.closest('.conn-pins'));
  if (!annotating && (!under || empty(under))) fit();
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
