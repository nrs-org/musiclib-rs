// @ts-check
import { S } from "./state.js";
import { PLATFORM_COLOR, PROVIDER_LABEL } from "./consts.js";
import { Ingest } from "./ingest.js";
import { getProviderPreference } from "./prefs.js";
import { privacyChip, sourceStamp } from "./unmerge.js";
import { el } from "./util.js";

// ---------- entry detail (browsing only — never touches Player) ----------

export function stamp(source, identifier, isPlatform) {
  const href = identifier && identifier.startsWith("http") ? identifier : null;
  const dot = el("span", { className: "dot [.rail-foot-label_&]:w-1.5 [.rail-foot-label_&]:h-1.5 [.rail-foot-label_&]:rounded-[50%] [.rail-foot-label_&]:bg-base-content/48 [.rail-foot-label_&]:flex-none [.rail-foot-label_&.on]:bg-secondary [.stamp_&]:w-[7px] [.stamp_&]:h-[7px] [.stamp_&]:rounded-[50%] [.stamp_&]:bg-base-content/48 [.stamp_&]:flex-none [.edition-dots_&]:w-[7px] [.edition-dots_&]:h-[7px] [.edition-dots_&]:rounded-[50%]" });
  dot.style.background = isPlatform && PLATFORM_COLOR[source] ? PLATFORM_COLOR[source] : "var(--verdigris)";
  const label = el("span", { text: source });
  if (href) {
    return el("a", { className: "stamp", href, target: "_blank", rel: "noopener noreferrer" }, [dot, label]);
  }
  return el("span", { className: "stamp" }, [dot, label]);
}

export const SOURCE_LABEL = {
  ...PROVIDER_LABEL,
  apple_music: "Apple Music",
  deezer: "Deezer",
  tidal: "TIDAL",
  musicbrainz: "MusicBrainz",
  discogs: "Discogs",
  vgmdb: "VGMdb",
  lastfm: "Last.fm",
  vocadb: "VocaDB",
  utaitedb: "UtaiteDB",
  touhoudb: "TouhouDB",
  local: "Local file",
  isrc: "ISRC",
  upc: "UPC",
};

// Stores that hold the audio but that this player can't mount; listed
// after the playable providers.
export const STORE_SOURCES = ["apple_music", "deezer", "tidal"];

export const CATALOG_ORDER = ["musicbrainz", "discogs", "vgmdb", "vocadb", "utaitedb", "touhoudb", "lastfm"];

export const CODE_SOURCES = ["isrc", "upc"];

export const LINK_SOURCES = ["unknown_url", "url"];

// The entry page's source sections, in display order.
export const SOURCE_SECTIONS = [
  ["listen", "Listen"],
  ["catalog", "Catalog"],
  ["codes", "Codes"],
  ["links", "Links"],
];

export function sourceSection(source) {
  if (source in PLATFORM_COLOR || STORE_SOURCES.includes(source)) return "listen";
  if (CODE_SOURCES.includes(source)) return "codes";
  if (LINK_SOURCES.includes(source)) return "links";
  return "catalog";
}

// Sort rank of `source` within its section: playable providers in the
// Settings preference order (so the first is what Play mounts), then
// stores; known catalogs first; anything else after, by name.
export function sourceRank(source) {
  const order = [...getProviderPreference(), ...STORE_SOURCES, ...CATALOG_ORDER, ...CODE_SOURCES];
  const i = order.indexOf(source);
  return i === -1 ? order.length : i;
}

// A short tag telling apart two sources of one provider: the last path
// segment of its URL (a YouTube video id, a MusicBrainz MBID's first
// block), or the start of a bare identifier.
export function shortSourceId(identifier) {
  try {
    const url = new URL(identifier);
    const last = url.pathname.split("/").filter(Boolean).pop() || url.hostname;
    const id = decodeURIComponent(last);
    return id.length > 14 ? id.slice(0, 8) : id;
  } catch {
    return identifier.slice(0, 10);
  }
}

export function urlPath(identifier) {
  try {
    const url = new URL(identifier);
    return decodeURIComponent(url.pathname.replace(/^\/+/, "")) + url.search;
  } catch {
    return identifier;
  }
}

export function hostOf(identifier) {
  try {
    return new URL(identifier).hostname.replace(/^www\./, "");
  } catch {
    return identifier;
  }
}

export function entryImportActions(sources) {
  if (!sources?.length) return null;
  let mode = null;
  const options = el("div", { className: "root-actions flex flex-wrap gap-1.5 [.entry-import_.root-actions+&]:mt-1.5 [.entry-import_&[hidden]]:hidden [.entry-import_&]:gap-1.5", hidden: true }, sources.map((source) =>
    el("button", {
      className: "btn btn-sm",
      type: "button",
      text: `${SOURCE_LABEL[source.source] || source.source} · ${urlPath(source.identifier)}`,
      onclick: () => {
        if (mode) Ingest.openForEntry(source.identifier, mode);
      },
    })
  ));
  const buttons = [
    ["reimport", "Reimport"],
    ["root", "Add as root"],
  ].map(([action, text]) => el("button", {
    className: "btn btn-sm",
    type: "button",
    text,
    "aria-expanded": sources.length > 1 ? false : null,
    onclick: (event) => {
      if (sources.length === 1) {
        Ingest.openForEntry(sources[0].identifier, action);
        return;
      }
      mode = mode === action ? null : action;
      options.hidden = !mode;
      for (const button of buttons) {
        button.setAttribute("aria-expanded", String(!!mode && button === event.currentTarget));
      }
      if (mode) options.firstElementChild?.focus();
    },
  }));
  return el("div", { className: "entry-import mt-2 mt-0 mr-0 mb-0 ml-auto max-[760px]:ml-0" }, [
    el("div", { className: "root-actions flex flex-wrap gap-1.5 [.entry-import_.root-actions+&]:mt-1.5 [.entry-import_&[hidden]]:hidden [.entry-import_&]:gap-1.5" }, buttons),
    sources.length > 1 ? options : null,
  ]);
}

// The entry page's sources, grouped by what they're for (listen, look up,
// codes, other links) and sorted within each. A provider's label gets a
// short id only when it appears more than once; codes always show their
// value, plain links their host. Sources that come from a soft-linked
// duplicate rather than this entry itself sort after its own, and say so
// in their tooltip.
export function fillSources(host, entry) {
  host.replaceChildren();
  const sources = entry.sources || [];
  host.hidden = sources.length === 0;
  const memberOf = new Map();
  for (const m of entry.members || []) {
    for (const s of m.sources) memberOf.set(`${s.source}\u0000${s.identifier}`, m.entry_id);
  }
  const counts = new Map();
  for (const s of sources) counts.set(s.source, (counts.get(s.source) || 0) + 1);
  const rows = sources.map((s, i) => {
    const member = memberOf.get(`${s.source}\u0000${s.identifier}`);
    return { s, i, via: member != null && member !== entry.entry_id ? member : null };
  });
  rows.sort(
    (a, b) =>
      sourceRank(a.s.source) - sourceRank(b.s.source) ||
      a.s.source.localeCompare(b.s.source) ||
      (a.via != null) - (b.via != null) ||
      a.i - b.i
  );

  for (const r of rows) {
    if (CODE_SOURCES.includes(r.s.source)) r.tag = r.s.identifier;
    else if (LINK_SOURCES.includes(r.s.source)) r.tag = hostOf(r.s.identifier);
    else if (counts.get(r.s.source) > 1) r.tag = shortSourceId(r.s.identifier);
  }
  // Two URLs for one id (Apple Music's `us/` and `jp/` storefronts) give
  // the same short id; their paths tell them apart instead.
  for (const r of rows) {
    if (r.tag && !LINK_SOURCES.includes(r.s.source)
        && rows.some((o) => o !== r && o.s.source === r.s.source && o.tag === r.tag)) {
      r.collides = true;
    }
  }
  for (const r of rows) if (r.collides) r.tag = urlPath(r.s.identifier);

  const privacy = new Map((entry.privacy || []).map((p) => [`${p.source}\u0000${p.identifier}`, p]));
  for (const [section, label] of SOURCE_SECTIONS) {
    const inSection = rows.filter((r) => sourceSection(r.s.source) === section);
    if (!inSection.length) continue;
    const stamps = el("div", { className: "stamps flex flex-wrap gap-2 mb-7 [.source-section_&]:mb-0" });
    for (const { s, tag, via } of inSection) {
      const stamp = sourceStamp(s, tag, via);
      if (s.source !== "youtube") {
        stamps.appendChild(stamp);
        continue;
      }
      const key = `${s.source}\u0000${s.identifier}`;
      const row = privacy.get(key) || { source: s.source, identifier: s.identifier, provider: null, manual: null };
      privacy.set(key, row);
      stamps.appendChild(el("span", { className: "stamp-group inline-flex" }, [stamp, privacyChip(row)]));
    }
    host.appendChild(
      el("div", { className: "source-section flex gap-3 items-baseline mb-2 max-[520px]:flex-col max-[520px]:gap-1" }, [el("span", { className: "source-section-label flex-none w-[6em] font-sans text-[11px] tracking-[0] normal-case text-base-content/48", text: label }), stamps])
    );
  }
}
