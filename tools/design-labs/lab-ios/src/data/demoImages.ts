function svg(body: string): string {
  const markup = `<svg xmlns="http://www.w3.org/2000/svg" width="240" height="160" viewBox="0 0 240 160">${body}</svg>`;
  return `data:image/svg+xml;utf8,${encodeURIComponent(markup)}`;
}

/** Wide, differently coloured pictures, so a square crop shows `object-fit: cover` working. */
export const DEMO_IMAGES = [
  svg(
    '<defs><linearGradient id="a" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#38bdf8"/><stop offset="1" stop-color="#6366f1"/></linearGradient></defs><rect width="240" height="160" fill="url(#a)"/><circle cx="170" cy="60" r="34" fill="#fff" fill-opacity=".85"/><path d="M0 130 L70 80 L120 120 L170 90 L240 140 V160 H0Z" fill="#0f172a" fill-opacity=".55"/>',
  ),
  svg(
    '<rect width="240" height="160" fill="#1e293b"/><rect x="20" y="22" width="200" height="16" rx="4" fill="#475569"/><rect x="20" y="52" width="140" height="10" rx="4" fill="#64748b"/><rect x="20" y="72" width="170" height="10" rx="4" fill="#64748b"/><rect x="20" y="92" width="110" height="10" rx="4" fill="#64748b"/><rect x="20" y="122" width="60" height="22" rx="6" fill="#22c55e"/>',
  ),
  svg(
    '<defs><linearGradient id="b" x1="0" y1="1" x2="1" y2="0"><stop offset="0" stop-color="#f97316"/><stop offset="1" stop-color="#facc15"/></linearGradient></defs><rect width="240" height="160" fill="url(#b)"/><rect x="40" y="40" width="70" height="80" rx="10" fill="#fff" fill-opacity=".8"/><rect x="130" y="60" width="70" height="60" rx="10" fill="#7c2d12" fill-opacity=".6"/>',
  ),
] as const;
