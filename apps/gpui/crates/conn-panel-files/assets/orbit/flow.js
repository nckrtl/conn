// Vendored from hardimpactdev/orbit@3d643979062267f128105acb24c2766acfae739a, docs/flow.js.
// Conn reports unsupported input and handles lane metadata from arbitrary workspace files.
// Draws each chart placed with <div className="flow-at" data-chart="<path>"></div>, with a step-detail panel.
// Mintlify loads every .js file in docs/ on every page.
// docs/flows/build.py writes window.orbitFlows to docs/flows-data.js from docs/flows/**/*.mmd.
(() => {
  // The Mermaid message arrows the renderer draws. docs/flows/check.py reads this list, so a chart
  // that uses another arrow fails the check and no line is dropped unseen. Longer arrows come first.
  //   ->>  call          -->>  reply
  //   -x   failed call   --x   failed reply
  //   -)   async message --)   async reply or progress (open arrowhead, no activation bar)
  const ARROWS = ['-->>', '->>', '--x', '-x', '--)', '-)'];
  const MESSAGE = new RegExp(
    `^(\\w+)\\s*(${ARROWS.map((a) => a.replace(/[)]/g, '\\$&')).join('|')})\\s*(\\w+)\\s*:\\s*(.+)$`
  );
  // Renders a Mermaid sequenceDiagram subset as an interactive lane chart.
  // Lane options are Mermaid comments, so the source stays valid Mermaid:
  //   %% lane Gateway icon=gateway pill=control tone=blue
  function renderFlow(src, el) {
    const esc = (s) => String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
    // Mermaid shows these entities as their characters; decode them once so `esc` does not escape them twice.
    const decode = (s) => s && s.replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');
    const lanes = [], rows = [], frames = [], stack = [], meta = new Map();
    let numbered = false;
    let started = false;
    const participants = new Set();
    for (const [index, raw] of src.split('\n').entries()) {
      const l = raw.trim();
      const fail = (why) => { throw new Error(`Line ${index + 1}: ${why}`); };
      const requireParticipant = (id) => {
        if (!participants.has(id)) fail(`Declare participant ${id} before using it.`);
      };
      let m;
      if ((m = l.match(/^%%\s*lane\s+(\w+)\s+(.*)$/))) {
        const {icon, pill, tone = 'gray'} = Object.fromEntries(m[2].split(/\s+/).map((kv) => kv.split('=')));
        if (!/^[a-zA-Z0-9_-]+$/.test(tone)) fail('Invalid lane tone.');
        meta.set(m[1], {icon, pill, tone});
        continue;
      }
      // `%%> text` lines explain the step above them; Mermaid treats them as comments.
      if ((m = l.match(/^%%>\s?(.*)$/))) {
        if (rows.length) {
          const r = rows.at(-1);
          r.info = (r.info ? r.info + '\n' : '') + m[1];
        }
        continue;
      }
      if (!l || l.startsWith('%%')) continue;
      if (l === 'sequenceDiagram' && !started) {
        started = true;
        continue;
      }
      if (!started) fail('Orbit previews Mermaid sequenceDiagram files.');
      if (l === 'autonumber') {
        numbered = true;
        continue;
      }
      if ((m = l.match(/^participant\s+(\w+)(?:\s+as\s+(.+))?$/))) {
        if (participants.has(m[1])) fail(`Duplicate participant ${m[1]}.`);
        participants.add(m[1]);
        const [t, s] = (m[2] || m[1]).split('<br/>');
        lanes.push({ id: m[1], title: t, sub: s || '' });
        continue;
      }
      if ((m = l.match(/^(alt|loop|opt|par)\b\s*(.*)$/))) {
        stack.push({ type: m[1], label: m[2], start: rows.length, sections: [], depth: stack.length });
        continue;
      }
      if ((m = l.match(/^(else|and)\b\s*(.*)$/))) {
        if (!stack.length) fail(`Unexpected ${m[1]} outside a block.`);
        stack.at(-1).sections.push({ at: rows.length, word: m[1], label: m[2] });
        continue;
      }
      if (l === 'end') {
        const f = stack.pop();
        if (!f) fail('Unexpected end outside a block.');
        if (f.start === rows.length) fail('The block contains no steps.');
        f.end = rows.length;
        frames.push(f);
        continue;
      }
      if ((m = l.match(/^Note\s+over\s+([\w,\s]+):\s*(.+)$/))) {
        const ids = m[1].split(',').map((s) => s.trim());
        ids.forEach(requireParticipant);
        rows.push({ kind: 'note', lanes: ids, text: m[2] });
        continue;
      }
      if ((m = l.match(MESSAGE))) {
        requireParticipant(m[1]);
        requireParticipant(m[3]);
        rows.push({ kind: 'msg', from: m[1], to: m[3], arrow: m[2], text: m[4] });
        continue;
      }
      fail('This statement is outside the sequence syntax Orbit can draw.');
    }
    if (!started || !lanes.length) throw new Error('Expected a sequenceDiagram with a declared participant.');
    if (stack.length) throw new Error('A block is missing its end.');
    lanes.forEach((ln) => Object.assign(ln, { tone: 'gray' }, meta.get(ln.id)));
    const W = Math.max(900, lanes.length * 220), P = 14, LW = (W - 2 * P) / lanes.length;
    const idx = (id) => lanes.findIndex((x) => x.id === id);
    const cx = (i) => P + i * LW + LW / 2;
    const tone = (i) => `var(--${lanes[i].tone})`;
    const tw = (s, px, mono) => s.length * px * (mono ? 0.6 : 0.56);
    // vertical layout
    let y = 112;
    const starts = [...frames].sort((a, b) => a.depth - b.depth);
    const pass = (i) => {
      for (const f of frames) if (f.end === i) { y += 4; f.y2 = y; y += 14; }
      for (const f of frames) for (const s of f.sections) if (s.at === i) { s.y = y + 2; y += 30; }
      for (const f of starts) if (f.start === i) { f.y1 = y; y += 32; }
    };
    rows.forEach((r, i) => {
      pass(i);
      [r.main, r.detail] = r.text.split('<br/>').map(decode);
      r.h = r.kind === 'msg' ? (r.detail ? 52 : 40) : (r.detail ? 54 : 42);
      r.y = y;
      y += r.h;
    });
    pass(rows.length);
    const H = y + 20;
    const out = [`<rect class="canvas" width="${W}" height="${H}" rx="14"/><rect width="${W}" height="${H}" rx="14" fill="url(#dots)"/>`];
    // lanes, lifelines, cards
    lanes.forEach((ln, i) => {
      const x = P + i * LW, c = tone(i), cw = LW - 40, cxr = x + 20 + cw;
      out.push(
        `<rect class="lane" x="${x + 10}" y="12" width="${LW - 20}" height="${H - 24}" rx="20"/>`,
        `<line class="life" x1="${cx(i)}" y1="84" x2="${cx(i)}" y2="${H - 22}"/>`,
        `<rect class="card" x="${x + 20}" y="28" width="${cw}" height="56" rx="10"/>`,
        `<rect class="chip" x="${x + 30}" y="42" width="28" height="28" rx="7"/>`,
        icon(ln.icon, x + 44, 56, ln.title),
        `<text class="ttl" x="${x + 68}" y="52">${esc(ln.title)}</text>`,
        `<text class="sub" x="${x + 68}" y="69">${esc(ln.sub)}</text>`
      );
      if (ln.pill) {
        const t = ln.pill.toUpperCase(), w = tw(t, 9, false) + t.length * 0.6 + 16;
        out.push(
          `<rect x="${cxr - 12 - w}" y="19" width="${w}" height="18" rx="9" style="fill:color-mix(in srgb,${c} 16%,var(--card));stroke:color-mix(in srgb,${c} 50%,transparent)"/>`,
          `<text class="pill" x="${cxr - 12 - w / 2}" y="31.5" text-anchor="middle" style="fill:${c}">${esc(t)}</text>`
        );
      }
    });
    // activation bars: a call stays open on the receiver until its reply
    const open = [];
    rows.forEach((r) => {
      // An async message waits for no reply and a self-message stays on its own lane: neither opens or closes a bar.
      if (r.kind !== 'msg' || r.arrow.endsWith(')') || r.from === r.to) return;
      const ay = r.y + 18;
      if (!r.arrow.startsWith('--')) open.push({ from: r.from, to: r.to, y: ay });
      else {
        const k = open.findLastIndex((o) => o.from === r.to && o.to === r.from);
        if (k >= 0) {
          const o = open.splice(k, 1)[0], i = idx(o.to);
          out.push(`<rect class="act" x="${cx(i) - 5}" y="${o.y - 8}" width="10" height="${ay - o.y + 16}" rx="3" style="fill:color-mix(in srgb,${tone(i)} 22%,var(--card));stroke:color-mix(in srgb,${tone(i)} 60%,transparent)"/>`);
        }
      }
    });
    // frames
    for (const f of frames) {
      const inside = rows.filter((_, ri) => ri >= f.start && ri < f.end).flatMap((r) => (r.kind === 'msg' ? [idx(r.from), idx(r.to)] : r.lanes.map(idx)));
      const a = Math.min(...inside), b = Math.max(...inside), x1 = P + a * LW + 10, x2 = P + (b + 1) * LW - 10;
      out.push(`<rect class="frame" x="${x1}" y="${f.y1}" width="${x2 - x1}" height="${f.y2 - f.y1}" rx="10"/>`);
      const tag = (yy, t, lbl) => {
        const w = tw(t, 9.5) + t.length * 1;
        out.push(`<text class="ftag" x="${x1 + 12}" y="${yy + 19}">${t}</text><text class="flbl" x="${x1 + 20 + w}" y="${yy + 19}">${esc(lbl)}</text>`);
      };
      tag(f.y1, f.type.toUpperCase(), f.label);
      for (const s of f.sections) {
        out.push(`<line class="frame" x1="${x1}" y1="${s.y}" x2="${x2}" y2="${s.y}"/>`);
        tag(s.y, s.word.toUpperCase(), s.label);
      }
    }
    // rows
    rows.forEach((r, i) => {
      const n = numbered ? `${i + 1}` : '';
      out.push(`<g class="step" data-step="${i}">`);
      if (r.kind === 'msg') {
        const a = idx(r.from), b = idx(r.to), self = a === b, dir = Math.sign(b - a) || 1;
        const fail = r.arrow.endsWith('x'), async = r.arrow.endsWith(')'), ret = r.arrow.startsWith('--');
        const c = fail ? 'var(--red)' : tone(a), ay = r.y + 18;
        // The arrowhead at (x, y), pointing along `d` (1 right, -1 left): a cross, an open head or a filled one.
        const head = (x, y, d) =>
          fail
            ? `<path class="x" d="M${x - 4.5},${y - 4.5} l9,9 m0,-9 l-9,9" style="stroke:${c}"/>`
            : async
              ? `<path class="open" d="M${x - d * 9},${y - 5} L${x},${y} L${x - d * 9},${y + 5}" style="stroke:${c}"/>`
              : `<path d="M${x - d * 9},${y - 5} L${x},${y} L${x - d * 9},${y + 5} z" style="fill:${c}"/>`;
        // A filled head covers the last 8 px of its line; a cross and an open head sit on the line's end.
        const gap = fail || async ? 0 : 8;
        let mid;
        if (self) {
          // A message to the sender's own lane: a loop that leaves the lifeline and comes back below.
          const x0 = cx(a) + 6, xr = x0 + 26, w = pillWidth(r.main, n);
          out.push(`<path class="edge loop${ret ? ' ret' : ''}" d="M${x0},${ay - 8} H${xr - 6} a6,6 0 0,1 6,6 v4 a6,6 0 0,1 -6,6 H${x0 + gap}" style="stroke:${c}"/>`);
          if (!ret) out.push(`<circle cx="${x0}" cy="${ay - 8}" r="2.6" style="fill:${c}"/>`);
          out.push(head(x0, ay + 8, -1));
          // The label sits right of the loop, pulled back inside the canvas when the lane is the last one.
          mid = Math.min(xr + 8 + w / 2, W - P - 6 - w / 2);
        } else {
          const x1 = cx(a) + dir * 6, x2 = cx(b) - dir * 6;
          out.push(`<line class="edge${ret ? ' ret' : ''}" x1="${x1}" y1="${ay}" x2="${x2 - dir * gap}" y2="${ay}" style="stroke:${c}"/>`);
          if (!ret) out.push(`<circle cx="${x1}" cy="${ay}" r="2.6" style="fill:${c}"/>`);
          out.push(head(x2, ay, dir));
          mid = (x1 + x2) / 2;
        }
        out.push(pill(mid, ay, r.main, n, c));
        if (r.detail) out.push(`<text class="mono" x="${mid}" y="${ay + 24}" text-anchor="middle">${esc(r.detail)}</text>`);
      } else {
        const ls = r.lanes.map(idx), c = tone(ls[0]), c0 = (cx(Math.min(...ls)) + cx(Math.max(...ls))) / 2;
        const w = Math.max(tw(r.main, 12), r.detail ? tw(r.detail, 10.5, true) : 0) + 28;
        const bx = Math.max(P + 6, Math.min(W - P - 6 - w, c0 - w / 2)), by = r.y + 5, bh = r.h - 10;
        out.push(
          `<rect class="note" x="${bx}" y="${by}" width="${w}" height="${bh}" rx="9"/>`,
          `<text class="lbl" x="${bx + w / 2}" y="${by + (r.detail ? 19 : bh / 2 + 4)}" text-anchor="middle">${esc(r.main)}</text>`
        );
        if (n) out.push(badge(bx, by + bh / 2, n, c));
        if (r.detail) out.push(`<text class="mono" x="${bx + w / 2}" y="${by + 35}" text-anchor="middle">${esc(r.detail)}</text>`);
      }
      out.push('</g>');
    });
    const steps = rows.map((r, i) => ({
      index: i,
      number: numbered ? i + 1 : null,
      kind: r.kind,
      main: r.main,
      detail: r.detail ?? null,
      info: r.info ?? null,
      from: r.from ?? null,
      to: r.to ?? null,
      lanes: r.lanes ?? null,
    }));
    el.innerHTML = `<svg viewBox="0 0 ${W} ${H}" role="img"><defs><pattern id="dots" width="18" height="18" patternUnits="userSpaceOnUse"><circle cx="1.5" cy="1.5" r="1" class="dot"/></pattern></defs>${out.join('')}</svg>`;
    return steps;

    function pillWidth(text, n) {
      return tw(text, 11) + (n ? 24 : 18);
    }
    function pill(x, y, text, n, c) {
      const w = pillWidth(text, n), tx = x + (n ? 3 : 0);
      return (
        `<rect x="${x - w / 2}" y="${y - 10}" width="${w}" height="20" rx="10" class="epill" style="stroke:color-mix(in srgb,${c} 55%,transparent)"/>` +
        `<text class="elbl" x="${tx}" y="${y + 3.8}" text-anchor="middle" style="fill:${c}">${esc(text)}</text>` +
        (n ? badge(x - w / 2, y, n, c) : '')
      );
    }
    // Small numbered circle on a block's left edge, centered vertically.
    function badge(x, y, n, c) {
      return (
        `<circle cx="${x}" cy="${y}" r="6.5" style="fill:color-mix(in srgb,${c} 14%,var(--card));stroke:color-mix(in srgb,${c} 60%,transparent)"/>` +
        `<text class="num" x="${x}" y="${y + 2.8}" text-anchor="middle" style="fill:${c}">${n}</text>`
      );
    }
    function icon(name, x, y, title) {
      const p = {
        terminal: `M${x - 6},${y - 4} l4,4 l-4,4 M${x},${y + 4} h6`,
        gateway: `M${x},${y - 7} l6,2.5 v4 c0,4 -3,6.5 -6,7.5 c-3,-1 -6,-3.5 -6,-7.5 v-4 z`,
        workflow: `M${x - 3},${y - 4} h6 M${x - 5},${y - 2} l3.6,5.2 M${x + 5},${y - 2} l-3.6,5.2`,
        server: `M${x - 7},${y - 7} h14 v6 h-14 z M${x - 7},${y + 1} h14 v6 h-14 z`,
        database: `M${x - 6},${y - 4.5} a6,2.2 0 1,0 12,0 a6,2.2 0 1,0 -12,0 M${x - 6},${y - 4.5} v9 a6,2.2 0 0,0 12,0 v-9 M${x - 6},${y} a6,2.2 0 0,0 12,0`,
        cloud: `M${x - 4},${y + 5} h8.5 a3.5,3.5 0 0,0 .4,-7 a5,5 0 0,0 -9.6,-1.2 a4.1,4.1 0 0,0 .7,8.2 z`,
      }[name];
      if (!p) return `<text class="glyph-t" x="${x}" y="${y + 4.5}" text-anchor="middle">${esc(title[0])}</text>`;
      const dots =
        name === 'workflow'
          ? [[x - 5, y - 4], [x + 5, y - 4], [x, y + 5]].map(([a, b]) => `<circle cx="${a}" cy="${b}" r="2.2" class="glyph"/>`).join('')
          : name === 'server'
            ? `<circle cx="${x + 4}" cy="${y - 4}" r=".9" class="glyph-f"/><circle cx="${x + 4}" cy="${y + 4}" r=".9" class="glyph-f"/>`
            : '';
      return `<path d="${p}" class="glyph"/>${dots}`;
    }
  }

  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  // Renders `code` spans in one explanation line.
  const inline = (parent, line) => {
    for (const part of line.split(/(`[^`]+`)/)) parent.append(part.startsWith('`') ? el('code', '', part.substring(1, part.length - 1)) : part);
    return parent;
  };
  // Renders "Heading:" lines, "- " list lines and plain lines of a step explanation.
  function info(text) {
    const box = el('div', 'flow-panel-info');
    let list = null;
    for (const line of text.split('\n')) {
      if (line.startsWith('- ')) {
        if (!list) box.append((list = el('ul')));
        list.append(inline(el('li'), line.substring(2)));
        continue;
      }
      list = null;
      if (/^[^\s`][^:`]{0,40}:$/.test(line.trim())) box.append(el('div', 'info-head', line.trim().replace(/:$/, '')));
      else if (line.trim()) box.append(inline(el('p'), line));
    }
    return box;
  }

  function chart(kind, src) {
    const root = el('div', 'flow-doc not-prose');
    root.tabIndex = 0;
    const statusMatch = src.match(/%%\s*status:\s*(reviewed|draft)\b/);
    const head = el('div', 'flow-head');
    head.append(el('strong', '', 'Flow'), el('code', '', kind));
    if (statusMatch) head.append(el('span', `flow-status ${statusMatch[1]}`, statusMatch[1]));
    head.append(el('span', 'flow-hint', 'Click a step for details · ↑ ↓ move'));
    const host = el('div', 'flow flow-inline'), panel = el('div', 'flow-panel');
    root.append(head, host, panel);
    const steps = renderFlow(src, host);
    const lanes = Object.fromEntries([...src.matchAll(/participant\s+(\w+)\s+as\s+([^<\n]+)/g)].map((m) => [m[1], m[2].trim()]));
    let selected = null;
    const show = (i) => {
      selected = i;
      host.querySelectorAll('.step').forEach((g) => g.classList.toggle('selected', Number(g.dataset.step) === i));
      const step = i === null ? null : steps[i];
      if (!step) {
        panel.replaceChildren(el('p', 'flow-muted', 'Click a step in the chart to see what it does and why. Use the arrow keys to move through the steps.'));
        return;
      }
      const who =
        step.kind === 'msg'
          ? `${lanes[step.from] ?? step.from} → ${lanes[step.to] ?? step.to}`
          : (step.lanes ?? []).map((l) => lanes[l] ?? l).join(', ');
      panel.replaceChildren(
        el('div', 'flow-panel-num', `Step ${step.number ?? step.index + 1} of ${steps.length} · ${who}`),
        el('div', 'flow-panel-title', step.main)
      );
      if (step.detail) panel.append(el('div', 'flow-panel-detail', step.detail));
      panel.append(step.info ? info(step.info) : el('p', 'flow-muted', 'No explanation written for this step yet.'));
    };
    host.addEventListener('click', (e) => {
      const g = e.target.closest('.step');
      show(g ? Number(g.dataset.step) : null);
    });
    root.addEventListener('keydown', (e) => {
      const move = (d) => {
        e.preventDefault();
        show(selected === null ? 0 : Math.max(0, Math.min(steps.length - 1, selected + d)));
      };
      if (e.key === 'ArrowDown' || e.key === 'ArrowRight') move(1);
      if (e.key === 'ArrowUp' || e.key === 'ArrowLeft') move(-1);
      if (e.key === 'Escape') show(null);
    });
    show(null);
    return root;
  }

  function mount() {
    const data = window.orbitFlows;
    if (!data) return;
    for (const at of document.querySelectorAll('.flow-at:not([data-done])')) {
      const placed = data.charts[at.dataset.chart];
      if (!placed) continue;
      at.dataset.done = '1';
      at.append(chart(placed.kind, placed.src));
    }
  }
  window.orbitMountFlows = mount;
  new MutationObserver(mount).observe(document.documentElement, { childList: true, subtree: true });
  document.addEventListener('DOMContentLoaded', mount);
  mount();
})();
