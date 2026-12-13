// @ts-check

// ---------- transport icons: inline SVG, no icon font/CDN ----------
//
// Hand-drawn (not pulled from a specific library's asset file) in a plain
// Feather/Lucide-style stroke — 24x24 viewBox, currentColor, no fills —
// so buttons stay crisp at any size and recolor with the surrounding
// text/hover state for free. Kept inline rather than fetched from a CDN:
// this is a self-hosted, single-file app meant to work without a network
// round trip just to render its own chrome.
export const ICON_PATHS = {
  play: '<polygon points="6 3 20 12 6 21 6 3"></polygon>',
  pause: '<rect x="6" y="4" width="4" height="16" rx="1"></rect><rect x="14" y="4" width="4" height="16" rx="1"></rect>',
  "skip-back": '<polygon points="19 20 9 12 19 4 19 20"></polygon><line x1="5" y1="19" x2="5" y2="5"></line>',
  "skip-forward": '<polygon points="5 4 15 12 5 20 5 4"></polygon><line x1="19" y1="5" x2="19" y2="19"></line>',
  shuffle:
    '<polyline points="16 3 21 3 21 8"></polyline><line x1="4" y1="20" x2="21" y2="3"></line><polyline points="21 16 21 21 16 21"></polyline><line x1="15" y1="15" x2="21" y2="21"></line><line x1="4" y1="4" x2="9" y2="9"></line>',
  repeat:
    '<polyline points="17 1 21 5 17 9"></polyline><path d="M3 11V9a4 4 0 0 1 4-4h14"></path><polyline points="7 23 3 19 7 15"></polyline><path d="M21 13v2a4 4 0 0 1-4 4H3"></path>',
  "repeat-1":
    '<polyline points="17 1 21 5 17 9"></polyline><path d="M3 11V9a4 4 0 0 1 4-4h14"></path><polyline points="7 23 3 19 7 15"></polyline><path d="M21 13v2a4 4 0 0 1-4 4H3"></path><text x="12.5" y="15.5" text-anchor="middle" font-size="8" font-family="sans-serif" font-weight="700" stroke="none" fill="currentColor">1</text>',
  "chevron-down": '<polyline points="6 9 12 15 18 9"></polyline>',
  "chevron-up": '<polyline points="18 15 12 9 6 15"></polyline>',
  "list-plus":
    '<line x1="3" y1="6" x2="15" y2="6"></line><line x1="3" y1="12" x2="15" y2="12"></line><line x1="3" y1="18" x2="11" y2="18"></line><line x1="18" y1="13" x2="18" y2="21"></line><line x1="14" y1="17" x2="22" y2="17"></line>',
  grip:
    '<circle cx="9" cy="6" r="1" fill="currentColor"></circle><circle cx="15" cy="6" r="1" fill="currentColor"></circle><circle cx="9" cy="12" r="1" fill="currentColor"></circle><circle cx="15" cy="12" r="1" fill="currentColor"></circle><circle cx="9" cy="18" r="1" fill="currentColor"></circle><circle cx="15" cy="18" r="1" fill="currentColor"></circle>',
  sliders:
    '<line x1="4" y1="6" x2="20" y2="6"></line><line x1="4" y1="12" x2="20" y2="12"></line><line x1="4" y1="18" x2="20" y2="18"></line><circle cx="9" cy="6" r="2" fill="var(--paper)"></circle><circle cx="15" cy="12" r="2" fill="var(--paper)"></circle><circle cx="7" cy="18" r="2" fill="var(--paper)"></circle>',
  x: '<line x1="18" y1="6" x2="6" y2="18"></line><line x1="6" y1="6" x2="18" y2="18"></line>',
  plus: '<line x1="12" y1="5" x2="12" y2="19"></line><line x1="5" y1="12" x2="19" y2="12"></line>',
  search: '<circle cx="11" cy="11" r="8"></circle><line x1="21" y1="21" x2="16.65" y2="16.65"></line>',
  "volume-2":
    '<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"></polygon><path d="M15.5 8.5a5 5 0 0 1 0 7"></path><path d="M19 5a10 10 0 0 1 0 14"></path>',
  "volume-x":
    '<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"></polygon><line x1="23" y1="9" x2="17" y2="15"></line><line x1="17" y1="9" x2="23" y2="15"></line>',
  // Feather's "speaker" — the device picker (Spotify Connect's own
  // affordance is a speaker-and-screen glyph).
  speaker:
    '<rect x="4" y="2" width="16" height="20" rx="2"></rect><circle cx="12" cy="14" r="4"></circle><line x1="12" y1="6" x2="12.01" y2="6"></line>',
  star: '<polygon points="12 2 15.1 8.6 22 9.3 16.8 14 18.2 21 12 17.3 5.8 21 7.2 14 2 9.3 8.9 8.6 12 2"></polygon>',
  headphones:
    '<path d="M4 13v-1a8 8 0 0 1 16 0v1"></path><rect x="2" y="13" width="5" height="7" rx="2"></rect><rect x="17" y="13" width="5" height="7" rx="2"></rect>',
  // Simplified, hand-drawn nods to each provider's mark (rounded-rect +
  // play triangle / circle + rising bars) rather than a traced reproduction
  // of the real logo — enough to read as "YouTube" / "Spotify" at a glance
  // in the per-player volume dial, in the same outline style as every
  // other icon here.
  youtube:
    '<rect x="2" y="5" width="20" height="14" rx="5"></rect><polygon points="10 9 16 12 10 15 10 9" fill="currentColor" stroke="none"></polygon>',
  spotify:
    '<circle cx="12" cy="12" r="10"></circle><path d="M6.5 9.5c3.5-1.2 8-1.2 11.5 1"></path><path d="M7 13c2.8-0.9 6.2-0.9 9.5 1"></path><path d="M7.5 16.3c2.2-0.6 5-0.6 7.5 0.8"></path>',
  soundcloud:
    '<path d="M4.5 16a3 3 0 0 1 .3-6 5 5 0 0 1 9.6-1.4A4 4 0 0 1 19.5 12.5 3.3 3.3 0 0 1 19 16H4.5z"></path><line x1="7" y1="16" x2="7" y2="12.5"></line><line x1="9.5" y1="16" x2="9.5" y2="10.5"></line><line x1="12" y1="16" x2="12" y2="9.5"></line>',
  // NicoNico's mark is a little TV set with antennae and feet.
  nicovideo:
    '<rect x="2.5" y="7.5" width="19" height="12" rx="3"></rect><polyline points="8 3 12 7.5 16 3"></polyline><line x1="7" y1="19.5" x2="6" y2="21.5"></line><line x1="17" y1="19.5" x2="18" y2="21.5"></line>',
};

export function svgIcon(name, size = 16) {
  return (
    `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" ` +
    `stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICON_PATHS[name]}</svg>`
  );
}
