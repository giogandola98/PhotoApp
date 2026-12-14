// Icone lineari SVG (24x24, tratto 1.8) per un aspetto uniforme su ogni sistema.
const P = {
  library: '<rect x="3" y="3" width="7.5" height="7.5" rx="1.5"/><rect x="13.5" y="3" width="7.5" height="7.5" rx="1.5"/><rect x="3" y="13.5" width="7.5" height="7.5" rx="1.5"/><rect x="13.5" y="13.5" width="7.5" height="7.5" rx="1.5"/>',
  heart: '<path d="M12 20.5s-7.5-4.6-9.2-9.3C1.6 7.8 3.9 4.5 7.3 4.5c2 0 3.6 1.1 4.7 2.8 1.1-1.7 2.7-2.8 4.7-2.8 3.4 0 5.7 3.3 4.5 6.7-1.7 4.7-9.2 9.3-9.2 9.3z"/>',
  heartFill: '<path fill="currentColor" d="M12 20.5s-7.5-4.6-9.2-9.3C1.6 7.8 3.9 4.5 7.3 4.5c2 0 3.6 1.1 4.7 2.8 1.1-1.7 2.7-2.8 4.7-2.8 3.4 0 5.7 3.3 4.5 6.7-1.7 4.7-9.2 9.3-9.2 9.3z"/>',
  video: '<rect x="2.5" y="5.5" width="13" height="13" rx="2.5"/><path d="M15.5 10.2l5-3v9.6l-5-3"/>',
  raw: '<circle cx="12" cy="12" r="9"/><path d="M12 3l3.5 8.5M21 12l-8.5 3.5M12 21l-3.5-8.5M3 12l8.5-3.5"/>',
  people: '<circle cx="9" cy="8" r="3.5"/><path d="M2.5 20c.6-3.6 3.2-5.5 6.5-5.5s5.9 1.9 6.5 5.5"/><path d="M15.5 4.8a3.5 3.5 0 010 6.4M18 14.8c2 .8 3.2 2.6 3.5 5.2"/>',
  globe: '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c2.6 2.6 3.8 5.6 3.8 9s-1.2 6.4-3.8 9c-2.6-2.6-3.8-5.6-3.8-9S9.4 5.6 12 3z"/>',
  album: '<rect x="3" y="6" width="18" height="14" rx="2.5"/><path d="M6 3h12"/><path d="M3 16l5-4.5 4 3.5 3-2.5 6 5"/>',
  folder: '<path d="M3 7.5A2.5 2.5 0 015.5 5H9l2 2.5h7.5A2.5 2.5 0 0121 10v7.5a2.5 2.5 0 01-2.5 2.5h-13A2.5 2.5 0 013 17.5z"/>',
  hidden: '<path d="M3 3l18 18"/><path d="M10.6 5.6A9.8 9.8 0 0112 5.5c5 0 8.5 4.5 9.5 6.5a14 14 0 01-3 3.9M6.4 6.9C4.4 8.3 3 10.4 2.5 12c1 2 4.5 6.5 9.5 6.5 1.6 0 3-.4 4.2-1"/><path d="M9.9 9.9a3 3 0 004.2 4.2"/>',
  trash: '<path d="M4 7h16M9.5 7V4.5h5V7M6 7l1 13h10l1-13"/><path d="M10 11v5M14 11v5"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  share: '<path d="M12 3v12M8 7l4-4 4 4"/><path d="M8.5 10H6.5A1.5 1.5 0 005 11.5v8A1.5 1.5 0 006.5 21h11a1.5 1.5 0 001.5-1.5v-8a1.5 1.5 0 00-1.5-1.5h-2"/>',
  info: '<circle cx="12" cy="12" r="9"/><path d="M12 11v6M12 7.5v.5"/>',
  back: '<path d="M15 5l-7 7 7 7"/>',
  rotL: '<path d="M4 9a8 8 0 111 8"/><path d="M4 4v5h5"/>',
  rotR: '<path d="M20 9a8 8 0 10-1 8"/><path d="M20 4v5h-5"/>',
  flip: '<path d="M12 3v18"/><path d="M8 7L3 17h5zM16 7l5 10h-5z"/>',
  import: '<path d="M12 3v12M7 10l5 5 5-5"/><path d="M4 17v2.5A1.5 1.5 0 005.5 21h13a1.5 1.5 0 001.5-1.5V17"/>',
  live: '<circle cx="12" cy="12" r="3"/><circle cx="12" cy="12" r="6.5"/><circle cx="12" cy="12" r="9.5" stroke-dasharray="1.2 2.3"/>',
  screenshot: '<path d="M4 8V5.5A1.5 1.5 0 015.5 4H8M16 4h2.5A1.5 1.5 0 0120 5.5V8M20 16v2.5a1.5 1.5 0 01-1.5 1.5H16M8 20H5.5A1.5 1.5 0 014 18.5V16"/><rect x="8" y="8" width="8" height="8" rx="1"/>',
  search: '<circle cx="10.5" cy="10.5" r="6.5"/><path d="M15.5 15.5L21 21"/>',
  close: '<path d="M6 6l12 12M18 6L6 18"/>',
  // Bacchetta con scintille (miglioramento automatico).
  wand: '<path d="M4 20L15 9"/><path d="M13.5 7.5l3 3"/><path d="M18 3v3M16.5 4.5h3M20.5 9v2M19.5 10h2M9 3.5v2M8 4.5h2"/>',
  play: '<path fill="currentColor" stroke="none" d="M8 5.5v13l10.5-6.5z"/>',
} as const satisfies Record<string, string>;

export type IconName = keyof typeof P;

const cache = new Map<string, SVGSVGElement>();

/**
 * Icona SVG. Il markup si interpreta una volta sola per nome e dimensione:
 * le chiamate successive clonano il nodo già pronto.
 * `shadow`: contorno scuro disegnato sotto (per le icone sopra le foto),
 * molto più leggero di un `filter: drop-shadow` per ogni cella.
 */
export function icon(name: IconName, size = 18, shadow = false): SVGSVGElement {
  const key = `${name}:${size}:${shadow ? 1 : 0}`;
  let svg = cache.get(key);
  if (!svg) {
    const t = document.createElement("template");
    const under = shadow ? `<g stroke="rgba(0,0,0,0.45)" stroke-width="3.6" fill="none">${P[name].replace(/fill="currentColor"/g, "").replace(/stroke="none"/g, "")}</g>` : "";
    t.innerHTML = `<svg class="ic" width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${under}${P[name]}</svg>`;
    svg = t.content.firstChild as SVGSVGElement;
    cache.set(key, svg);
  }
  return svg.cloneNode(true) as SVGSVGElement;
}
