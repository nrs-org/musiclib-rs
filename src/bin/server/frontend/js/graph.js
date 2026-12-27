// @ts-check
import { Backend } from "./backend.js";
import { S } from "./state.js";
import { renderSearchResults } from "./search.js";
import { api, catalogNo, friendlyType, postJson } from "./api.js";
import { releaseYear } from "./artist.js";
import { PLATFORM_COLOR } from "./consts.js";
import { resultsEl } from "./dom.js";
import { mountMergePicker, mountRelatePicker, refreshAfterEdit } from "./entry-edit.js";
import { stamp } from "./entry-sources.js";
import { viewEntry } from "./entry-view.js";
import { LibraryChanges } from "./library-changes.js";
import { setMode } from "./modes.js";
import { TRANSFORMATIONS } from "./now-playing.js";
import { el } from "./util.js";
import { svgIcon } from "./icons.js";

// ---------- relations graph (dedup calibration + structure browsing) ----------
//
// A soft-identity component is a graph, not a hierarchy — entries link in
// transitively (A same_identity B, B variant C), so a flattened "list of
// other members" can't show which specific pair an edge connects, or tell
// a manual link apart from an automatic one. Rendering the actual graph
// and editing it directly (click a node pair to link, click an edge to
// unlink) is both more honest and the only UI that can't silently no-op
// on the wrong pair. Every edit goes through the server's
// `record_identity_feedback` — reversible, and logged as real calibration
// data (`dedup_feedback`), not a UI-only toggle.
//
// Child (`entry_child`) edges are not drawn: an artist or release can
// have thousands, and the discography and release views list them.

// A plain string hash (FNV-1a), used in place of Math.random() to seed
// node starting positions — the same entry_id always hashes to the same
// spot, so reloading the same graph settles into the same arrangement
// instead of a fresh random one every time. `salt` gets two independent
// values (x and y) out of one id without needing a second hash function.
export function hashUnit(id, salt) {
  let h = 0x811c9dc5;
  const s = salt + id;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 0x01000193);
  }
  return (h >>> 0) / 4294967296;
}

// d3-force's own internals (forceCollide in particular) call into a
// random source to jiggle nodes that end up exactly — or, at floating
// point precision, near enough — coincident, which a graph dense enough
// to have several hundred nodes settling in a small area hits often
// enough to matter: that randomness was still leaking into the
// "deterministic" fixed-tick-count settle (see its call site), degrading
// right back into "different layout every reload" for large graphs
// despite the tick count itself being fixed. d3-force has a first-class,
// documented hook for exactly this — `simulation.randomSource(fn)` swaps
// in a seeded PRNG (mulberry32) that every force pulls from instead of
// `Math.random` directly (used at the simulation's creation, below,
// rather than monkeypatching the global `Math.random` — which wouldn't
// even reliably work if d3's own module scope cached a reference to it
// before this code ever runs).
export function mulberry32(seed) {
  return function () {
    seed |= 0;
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// Keep layouts beyond the visible node join: changing focus, collapsing
// uploads or hiding a removed link must not forget where its nodes were.
// Song and raw views have separate arrangements. Bound both caches so
// browsing the library cannot grow localStorage indefinitely.
export function createGraphLayoutMemory() {
  const key = "musiclib_graph_layout_v1";
  const layouts = new Map();
  let timer = null;
  try {
    const saved = JSON.parse(localStorage.getItem(key) || "{}");
    for (const mode of ["song", "raw"]) {
      const positions = new Map((saved[mode]?.positions || []).filter(([id, p]) =>
        typeof id === "string" && Number.isFinite(p?.x) && Number.isFinite(p?.y)
      ).slice(-4000));
      const cameras = new Map((saved[mode]?.cameras || []).filter(([id, t]) =>
        typeof id === "string" && Number.isFinite(t?.x) && Number.isFinite(t?.y) && t?.k >= 0.15 && t.k <= 3
      ).slice(-100));
      layouts.set(mode, { positions, cameras });
    }
  } catch {}
  function layout(mode) {
    if (!layouts.has(mode)) layouts.set(mode, { positions: new Map(), cameras: new Map() });
    return layouts.get(mode);
  }
  function put(map, id, value, limit) {
    map.delete(id);
    map.set(id, value);
    if (map.size > limit) map.delete(map.keys().next().value);
  }
  function flush() {
    clearTimeout(timer);
    timer = null;
    try {
      localStorage.setItem(key, JSON.stringify(Object.fromEntries(
        [...layouts].map(([mode, { positions, cameras }]) => [mode, { positions: [...positions], cameras: [...cameras] }])
      )));
    } catch {}
  }
  return {
    position: (mode, id) => layout(mode).positions.get(id),
    camera: (mode, entryId) => layout(mode).cameras.get(String(entryId)),
    remember(mode, nodes, entryId, transform) {
      const { positions, cameras } = layout(mode);
      for (const n of nodes) {
        if (!Number.isFinite(n.x) || !Number.isFinite(n.y)) continue;
        put(positions, n.id, { x: n.x, y: n.y, userPinned: Boolean(n.userPinned) }, 4000);
      }
      put(cameras, String(entryId), { x: transform.x, y: transform.y, k: transform.k }, 100);
      clearTimeout(timer);
      timer = setTimeout(flush, 200);
    },
    flush,
  };
}

// The kinds `/api/relations/relate` accepts — mirrors the server's
// `RELATE_KINDS` allowlist (`src/bin/server/player.rs`). `unrelate` and
// `restore` also take `derived_from` (the server's `TOGGLE_KINDS`).
// Every other kind (provider `arrangement` rows, pipeline-only
// predicates) is read-only here.
export const RELATE_KINDS = [
  "alt_version",
  "live",
  "remix",
  "instrumental",
  "cover",
  "medley",
  "release_variant",
  "in_release_group",
  "same_artist",
];

export const RELATE_KIND_SET = new Set(RELATE_KINDS);

export const TOGGLE_RELATION_KIND_SET = new Set(["derived_from"]);

// The soft-identity ledger's own kinds, owned by link/unlink.
export const IDENTITY_KIND_SET = new Set(["same_identity", "variant"]);

// `musicdb::EDITION_KINDS`: rows that make two entries editions of one
// work. New ones go through `/api/relations/derive` (see
// `connectionControls`), which records which side is the original —
// what the edition projection needs for the default edition and the
// rank target.
export const EDITION_KIND_SET = new Set(["derived_from", "alt_version", "live", "remix", "instrumental", "cover", "arrangement"]);

// What's left to offer as a plain relation once editions go through
// derive.
export const OTHER_RELATE_KINDS = RELATE_KINDS.filter((kind) => !EDITION_KIND_SET.has(kind));

// "active" is a live identity link, "blocked" an enabled
// different_identity row, "edition" an enabled edition row, "related"
// any other enabled row. "removed" is any disabled row — an unlinked
// link, a softened block, a rejected suggestion — which the graph hides
// unless asked (see `showRemoved`). Classified by rule rather than by
// listing every kind, so a kind this file doesn't know yet can never
// pass for an identity link.
export function dedupEdgeState(edge) {
  if (!edge.enabled) return "removed";
  if (IDENTITY_KIND_SET.has(edge.kind)) return "active";
  if (edge.kind === "different_identity" || edge.kind === "different_song") return "blocked";
  if (EDITION_KIND_SET.has(edge.kind)) return "edition";
  return "related";
}

// The original and derived side of an edition row, from its `extra`
// (`source_entry`/`derived_entry`); either one alone is enough, the
// other being the row's other endpoint — `build_edition_projection`
// reads `derived_entry` the same way. Null when the row records neither,
// or names an entry that isn't one of its endpoints.
export function editionDirection(edge) {
  if (!EDITION_KIND_SET.has(edge.kind)) return null;
  const ends = [edge.entry_a, edge.entry_b];
  let { source_entry: original, derived_entry: derived } = edge.extra || {};
  if (ends.includes(derived) && !ends.includes(original)) original = ends.find((id) => id !== derived);
  if (ends.includes(original) && !ends.includes(derived)) derived = ends.find((id) => id !== original);
  if (!ends.includes(original) || !ends.includes(derived) || original === derived) return null;
  return { original, derived };
}

// `extra.transformation` as one label — the match script emits an array
// when a track carries several markers.
export function transformationOf(extra) {
  return [extra?.transformation].flat().filter(Boolean).join(" ") || null;
}

export function pairKey(a, b) {
  return a < b ? `${a}-${b}` : `${b}-${a}`;
}

// Kind — and, for an edition, which side is the original — for a new
// connection between two entries: the graph's "New connection" panel and
// the "Relate as…" picker. Editions are recorded through
// `/api/relations/derive`, other kinds through `/api/relations/relate`,
// and identity through `/api/relations/link`. `nameOf("a"|"b")` labels
// each side in the original picker; `request(a, b)` sends the choice.
export function connectionControls(nameOf, { identity = false } = {}) {
  const kind = el("select", { className: "graph-detail-relate-select [.graph-detail-edition_&:first-child]:basis-[100%] [.graph-detail-edition_&:first-child]:min-h-8 [.graph-detail-fields_&]:min-w-[180px] [.graph-detail-fields_&]:min-h-7 flex-1", "aria-label": "Connection kind" }, [
    identity ? el("option", { value: "identity", text: "Same identity (link)" }) : null,
    ...TRANSFORMATIONS.map(([group, opts]) =>
      el(
        "optgroup",
        { label: `Edition: ${group.toLowerCase()}` },
        opts.map(([value, label]) => el("option", { value: `edition:${value}`, text: label }))
      )
    ),
    OTHER_RELATE_KINDS.length
      ? el(
          "optgroup",
          { label: "Other relation" },
          OTHER_RELATE_KINDS.map((k) => el("option", { value: k, text: friendlyType(k) }))
        )
      : null,
  ]);
  const original = el("select", { className: "graph-detail-relate-select [.graph-detail-edition_&:first-child]:basis-[100%] [.graph-detail-edition_&:first-child]:min-h-8 [.graph-detail-fields_&]:min-w-[180px] [.graph-detail-fields_&]:min-h-7 flex-1", "aria-label": "Original" }, [
    el("option", { value: "", text: "Which is the original?", selected: true, disabled: true }),
    el("option", { value: "a", text: `${nameOf("a")} is the original` }),
    el("option", { value: "b", text: `${nameOf("b")} is the original` }),
  ]);
  const sync = () => {
    original.hidden = !kind.value.startsWith("edition:");
  };
  kind.addEventListener("change", sync);
  sync();
  function request(a, b) {
    if (kind.value === "identity") return postJson("/api/relations/link", { a, b });
    if (kind.value.startsWith("edition:")) {
      if (!original.value) return Promise.reject(new Error("Pick which entry is the original."));
      const [from, to] = original.value === "a" ? [a, b] : [b, a];
      const transformation = kind.value.slice("edition:".length) || null;
      return postJson("/api/relations/derive", { original: from, derived: to, transformation });
    }
    return postJson("/api/relations/relate", { a, b, kind: kind.value });
  }
  return { elements: [kind, original], request };
}

export const SVG_NS = "http://www.w3.org/2000/svg";

export function svgEl(tag, attrs) {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v !== null && v !== undefined) node.setAttribute(k, v);
  }
  return node;
}

// Long titles (often CJK plus emoji, with no clean word-wrap boundary) are
// truncated rather than wrapped across multiple <tspan> lines — simpler
// than measuring text metrics to wrap, and the details panel always shows
// the untruncated title anyway. `Array.from` (not `.slice`) is required
// here: titles routinely contain emoji outside the BMP, which JS strings
// store as UTF-16 surrogate pairs — slicing by raw index can cut a pair
// in half and render as a "�" replacement character.
export function truncateLabel(text, max) {
  if (!text) return text;
  const chars = Array.from(text);
  return chars.length > max ? chars.slice(0, max - 1).join("") + "…" : text;
}

// Proper segment intersection (orientation test); touching endpoints
// don't count, so a stroke ending on a node doesn't cut its edges.
export function segmentsCross([ax, ay], [bx, by], [cx, cy], [dx, dy]) {
  const orient = (px, py, qx, qy, rx, ry) => Math.sign((qx - px) * (ry - py) - (qy - py) * (rx - px));
  return (
    orient(ax, ay, bx, by, cx, cy) * orient(ax, ay, bx, by, dx, dy) < 0 &&
    orient(cx, cy, dx, dy, ax, ay) * orient(cx, cy, dx, dy, bx, by) < 0
  );
}

// Whether a Cut stroke (a polyline of points) crosses force link `l`.
export function strokeCrosses(stroke, l) {
  const from = [l.source.x, l.source.y];
  const to = [l.target.x, l.target.y];
  for (let i = 1; i < stroke.length; i++) {
    if (segmentsCross(stroke[i - 1], stroke[i], from, to)) return true;
  }
  return false;
}

// Fixed simulation-space dimensions — the `viewBox` set on the SVG once
// at creation and never touched again, regardless of how big the
// `.dedup-graph` container actually renders (window resizes, side panels
// opening/closing, entry-card vs. fullscreen). The container's CSS
// `width:100%; height:100%` still scales it to fit visually, but the
// coordinate space the force simulation itself runs in — node seeding,
// the centering force, `fitToContent`'s fit math — stays constant, so a
// resize can't jitter node positions or shift the layout's center out
// from under an edit/navigation that happened to land mid-resize.
export const GRAPH_CANVAS_WIDTH = 1000;

export const GRAPH_CANVAS_HEIGHT = 640;

export const GRAPH_NODE_RADIUS = 11;

// Collision radius used to keep labels from overlapping — deliberately
// much bigger than GRAPH_NODE_RADIUS (the node shape itself), since it's
// really standing in for "node + its label" and truncateLabel's ~22
// characters of monospace 10px text run wider than the node alone.
export const GRAPH_LABEL_RADIUS = 46;

// Screen-space label metrics — must track the `.node-label` CSS rule
// (10px, monospace) and the `dy` set when a label is created. Since
// labels are counter-scaled to a fixed screen size (see zoomBehavior's
// "zoom" handler), these are also fixed screen-pixel values regardless
// of zoom, not model units. Monospace makes width a cheap, close-enough
// estimate straight from character count — no per-node getBBox() call
// (forces a layout reflow) needed just to decide what to hide.
export const LABEL_FONT_SIZE = 10;

export const LABEL_CHAR_WIDTH = LABEL_FONT_SIZE * 0.62;

export const LABEL_LINE_HEIGHT = LABEL_FONT_SIZE * 1.4;

export const LABEL_OFFSET_Y = GRAPH_NODE_RADIUS + 14;

// Which node kind's label wins when two overlap — the entry you're
// looking at, then its relations.
export const GRAPH_LABEL_PRIORITY = { self: 0, member: 1 };

// Arrowhead: original → derived edition.
export const EDITION_MARKER_ID = "graph-arrow-edition";

// The key under the hint. Swatches reuse the graph's own classes and
// arrow markers (a marker id resolves across inline SVGs in one
// document), so the legend can't drift from what the graph draws.
export function buildGraphLegend() {
  const lineSwatch = (cls, marker) => {
    const swatch = svgEl("svg", { width: 28, height: 10, "aria-hidden": "true" });
    swatch.appendChild(
      svgEl("line", {
        class: cls,
        x1: 1,
        y1: 5,
        x2: marker ? 22 : 27,
        y2: 5,
        "marker-end": marker ? `url(#${marker})` : null,
      })
    );
    return swatch;
  };
  const nodeSwatch = (cls) => {
    const swatch = svgEl("svg", { width: 16, height: 16, "aria-hidden": "true" });
    const layer = svgEl("g", { class: "nodes", transform: "translate(8,8) scale(0.6)" });
    const node = svgEl("g", { class: `node type-track ${cls}` });
    node.appendChild(svgEl("circle", { r: GRAPH_NODE_RADIUS }));
    node.appendChild(svgEl("circle", { class: "edition-badge", cx: 8, cy: -8, r: 4 }));
    layer.appendChild(node);
    swatch.appendChild(layer);
    return swatch;
  };
  const hullSwatch = svgEl("svg", { width: 18, height: 12, "aria-hidden": "true" });
  hullSwatch.appendChild(
    svgEl("rect", { class: "edition-hull", x: 1, y: 1, width: 16, height: 10, rx: 5, style: "stroke-width:0;opacity:0.3" })
  );
  const items = [
    [lineSwatch("edge dedup active-manual"), "same identity"],
    [lineSwatch("edge dedup edition", EDITION_MARKER_ID), "edition, arrow to derived"],
    [lineSwatch("edge dedup related"), "other relation"],
    [lineSwatch("edge dedup blocked"), "blocked"],
    [lineSwatch("edge dedup removed"), "removed"],
    [hullSwatch, "edition group"],
    [nodeSwatch("edition-default"), "default edition"],
    [nodeSwatch("edition-folded"), "scores its original"],
  ];
  return el(
    "ul",
    { className: "graph-legend flex flex-wrap gap-y-1 gap-x-3.5 mt-0 mr-0 mb-2.5 ml-0 p-0 list-none font-sans text-[10px] text-base-content/68 [&[hidden]]:hidden [&_li]:inline-flex [&_li]:items-center [&_li]:gap-1.5 [&_svg]:flex-none [&_svg]:overflow-visible" },
    items.map(([swatch, text]) => el("li", {}, [swatch, el("span", { text })]))
  );
}

// Song view's key: what its tree edges, rings and badges mean.
export function buildSongLegend() {
  const swatch = (draw, w = 28, h = 16) => {
    const svg = svgEl("svg", { width: w, height: h, "aria-hidden": "true" });
    draw(svg);
    return svg;
  };
  const node = (cls, r = 6) =>
    swatch((svg) => {
      const layer = svgEl("g", { class: "nodes", transform: "translate(8,8)" });
      const g = svgEl("g", { class: `node type-track ${cls}` });
      g.appendChild(svgEl("circle", { r }));
      layer.appendChild(g);
      svg.appendChild(layer);
    }, 16);
  const items = [
    [
      swatch((svg) =>
        svg.appendChild(svgEl("line", { class: "edge tree", x1: 1, y1: 8, x2: 22, y2: 8, "marker-end": `url(#${EDITION_MARKER_ID})` }))
      ),
      "made from → version",
    ],
    [node("song-original"), "the original"],
    [node("stacked"), "several uploads of one recording"],
    [node("edition-folded"), "scores its original"],
    [node("conflict"), "contradictory relations"],
  ];
  return el(
    "ul",
    { className: "graph-legend flex flex-wrap gap-y-1 gap-x-3.5 mt-0 mr-0 mb-2.5 ml-0 p-0 list-none font-sans text-[10px] text-base-content/68 [&[hidden]]:hidden [&_li]:inline-flex [&_li]:items-center [&_li]:gap-1.5 [&_svg]:flex-none [&_svg]:overflow-visible" },
    items.map(([svg, text]) => el("li", {}, [svg, el("span", { text })]))
  );
}

// The relations graph is built exactly once (see `graphEditor` below) and
// its DOM/simulation/node-position state is reused across every entry
// shown thereafter, rather than torn down and recreated per `viewGraph`
// call as `buildDedupSection` used to be. That's what makes two things
// possible:
//
//   - Navigating to a different entry morphs the graph instead of
//     replacing it: `load()` re-fetches and re-joins onto the *same*
//     node/link data (`currentNodesById`/`currentLinks`) that `update()`
//     already carries positions over from — nodes common to both entries
//     keep their spot, newly-relevant ones fade in, no-longer-relevant
//     ones are removed by d3's own join-exit, all in the same simulation.
//   - A dedup edit (link/unlink/relate/…) can call `refresh()` — re-fetch
//     plus the same join — without touching anything outside the graph at
//     all, instead of the old `viewEntry(entryId, {push:false})` full
//     detail-view rebuild.
export function createGraphEditor() {
  const section = el("div", { className: "merge-section mb-7 [#view-graph_&]:flex [#view-graph_&]:flex-col [#view-graph_&]:flex-1 [#view-graph_&]:min-h-0 [#view-graph_&]:mb-0" });
  // Mutable "what entry is this graph currently anchored on" state —
  // `load()` below is the only thing that changes these. Everything in
  // this function that used to read the old per-call `entryId`/
  // `entryType`/`softLinkedIds` parameters reads these instead.
  let currentEntryId = null;
  let currentEntryType = null;
  let currentSoftLinkedIds = [];
  const labelEl = el("p", { className: "merge-label font-sans text-[11px] text-secondary mt-0 mr-0 mb-2 ml-0 [#view-graph_&]:hidden", text: "Relations" });
  const hintEl = el("p", { className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0" });
  // Song view draws the anchor's song as a tree: one node per recording
  // (duplicate uploads collapsed, see `expanded`), each version under
  // what it was made from (`song_parent`, else the original). "All
  // relations" is the raw row graph. View mode only inspects; Edit mode
  // adds the tools (`tool`) and the panel's actions.
  let viewMode = "song";
  let editing = false;
  let tool = "select";
  // Node ids selected in Edit mode (Ctrl+click adds), and identities
  // whose uploads song view draws one by one.
  const selection = new Set();
  const expanded = new Set();
  // Entries waiting for "Move under…": the next node clicked becomes
  // what they were made from, with this transformation.
  let pickParent = null;
  // Versions detached from the anchor's song while it's on screen, by
  // identity: song view keeps drawing them, faded and unattached, so a
  // detach (a Cut stroke included) visibly happens instead of a node just
  // vanishing, and stays one click from "Put back". Cleared on re-anchor.
  const detachedHere = new Map();
  // Entries dragged in from search, by id, that the relations response
  // doesn't hold yet: every rebuild (mode or view switch, a refresh)
  // draws them again, until an edit makes them part of the graph.
  // Cleared on re-anchor.
  const droppedHere = new Map();
  function addDropped(nodes, present) {
    for (const node of droppedHere.values()) {
      if (!present(node.entry_id)) nodes.push({ ...node });
    }
  }
  const graphHost = el("div", { className: "dedup-graph relative border border-base-300 bg-base-200 mb-2.5 w-full h-[60vh] min-h-[420px] overflow-hidden [&.drag-over]:border-primary [&.drag-over]:[box-shadow:inset_0_0_0_1px_var(--brass)] [#view-graph_&]:flex-1 [#view-graph_&]:min-h-[max(360px,calc(100vh-26rem))] [#view-graph_&]:h-auto [#view-graph_&]:mb-0 [&.tool-cut]:cursor-crosshair" });
  const detailPanel = el("div", { className: "graph-detail-panel [#view-graph_&]:absolute [#view-graph_&]:left-0 [#view-graph_&]:right-0 [#view-graph_&]:bottom-0 [#view-graph_&]:max-h-[28vh] [#view-graph_&]:overflow-y-auto [#view-graph_&]:[box-shadow:0_-6px_16px_rgba(0,_0,_0,_0.18)] border border-base-300 bg-base-200 p-2.5 mb-2.5" }, [
    el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: "Click a node for details." }),
  ]);
  const errorEl = el("p", { className: "merge-picker-error text-error text-[12px] mt-2 mr-0 mb-0 ml-0", hidden: true });
  // Disabled rows stay hidden unless this is on, or their pair was edited
  // since the anchor last changed (`touchedPairs`) — so a link someone
  // just unlinked stays on screen with its one-click undo.
  let showRemoved = false;
  const touchedPairs = new Set();
  const removedToggle = el("input", { type: "checkbox" });
  const removedToggleText = el("span", { text: "Show removed links" });
  removedToggle.addEventListener("change", () => {
    showRemoved = removedToggle.checked;
    resetSelection();
    if (lastData) buildGraph(lastData);
  });
  const removedLabel = el("label", { className: "graph-removed-toggle [.graph-toolbar_&[hidden]]:hidden" }, [removedToggle, removedToggleText]);

  // Icon-only button content; the words stay as tooltip and accessible name.
  function iconize(btn, label, icon) {
    if (!icon) {
      btn.textContent = label;
      return;
    }
    btn.innerHTML = svgIcon(icon, 16);
    btn.title = label;
    btn.setAttribute("aria-label", label);
  }
  function iconBtn(label, icon, onclick) {
    const b = el("button", { className: "btn btn-sm", type: "button", onclick });
    iconize(b, label, icon);
    return b;
  }

  // A row of mutually exclusive buttons (`aria-pressed`).
  function segmented(name, options, onPick) {
    const buttons = options.map(([value, text, icon]) => {
      const b = el("button", { type: "button", className: "btn btn-sm join-item graph-seg-btn", "data-value": value, onclick: () => onPick(value) });
      iconize(b, text, icon);
      return b;
    });
    const group = el("div", { className: "join graph-seg [&[hidden]]:hidden", role: "group", "aria-label": name }, buttons);
    group.sync = (current) => {
      for (const b of buttons) b.setAttribute("aria-pressed", String(b.dataset.value === current));
    };
    return group;
  }
  // Edit only adds tools and panel actions: the graph stays as drawn.
  const modeSeg = segmented("Mode", [["view", "View", "eye"], ["edit", "Edit", "pencil"]], (value) => {
    editing = value === "edit";
    tool = "select";
    resetSelection();
  });
  const viewSeg = segmented("Show", [["song", "Song", "music"], ["raw", "All relations", "network"]], (value) => {
    viewMode = value;
    resetSelection();
    if (lastData) buildGraph(lastData);
  });
  const toolSeg = segmented("Tool", [["select", "Select", "pointer"], ["connect", "Connect", "link"], ["cut", "Cut", "scissors"]], (value) => {
    tool = value;
    resetSelection();
  });
  const undoBtn = iconBtn("Undo", "undo", () => undo());
  const redoBtn = iconBtn("Redo", "redo", () => redo());
  const fitBtn = iconBtn("Fit view", "fit", () => fitToContent());
  const toolbar = el("div", { className: "graph-toolbar flex flex-wrap items-center gap-y-1.5 gap-x-3 mb-2.5 [&_label]:inline-flex [&_label]:items-center [&_label]:gap-1.5 [&_label]:mr-auto [&_label]:font-sans [&_label]:text-[11px] [&_label]:text-base-content/68 [&_label]:cursor-pointer" }, [modeSeg, viewSeg, toolSeg, undoBtn, redoBtn, fitBtn, removedLabel]);
  const stage = el("div", { className: "graph-stage [#view-graph_&]:relative [#view-graph_&]:flex [#view-graph_&]:flex-col [#view-graph_&]:flex-1 [#view-graph_&]:min-h-0" }, [graphHost, detailPanel]);
  const songLegend = buildSongLegend();
  const rawLegend = buildGraphLegend();
  // Floats over the canvas corner in the Graph tab; a plain block elsewhere.
  const controls = el("div", { className: "graph-controls" });
  section.appendChild(controls);
  controls.appendChild(labelEl);
  controls.appendChild(hintEl);
  // The key takes a line or two of height the canvas needs: fold it away.
  const legendPop = el("div", { className: "graph-legend-pop", hidden: true }, [songLegend, rawLegend]);
  const legendBtn = iconBtn("Legend", "info", () => {
    legendPop.hidden = !legendPop.hidden;
  });
  // The full hint lives in this tooltip; the Graph tab only prints it while
  // a "made from" pick is waiting for a click.
  const helpBtn = iconBtn("Help", "help");
  helpBtn.classList.add("graph-help");
  const legendBox = el("div", { className: "graph-legend-box" }, [legendBtn, legendPop]);
  toolbar.appendChild(helpBtn);
  toolbar.appendChild(legendBox);
  controls.appendChild(toolbar);

  const HINTS = {
    view: "Click a version for its details. Shift+click focuses the graph on it. Switch to Edit to change the song.",
    select:
      "Click a version to select it; Ctrl+click adds to the selection. The panel below detaches, moves or relabels " +
      "what's selected; Delete detaches. Drag an entry in from search to add it.",
    connect: "Click the version something was made from, then the version made from it.",
    cut: "Drag across lines to cut them. Middle-drag pans.",
  };
  function syncToolbar() {
    modeSeg.sync(editing ? "edit" : "view");
    viewSeg.sync(viewMode);
    toolSeg.sync(tool);
    toolSeg.hidden = !editing;
    removedLabel.hidden = viewMode !== "raw";
    songLegend.hidden = viewMode !== "song";
    rawLegend.hidden = viewMode !== "raw";
    undoBtn.disabled = !undoStack.length;
    redoBtn.disabled = !redoStack.length;
    undoBtn.title = undoStack.length ? `Undo: ${undoStack[undoStack.length - 1].label} (Ctrl+Z)` : "Nothing to undo";
    redoBtn.title = redoStack.length ? `Redo: ${redoStack[redoStack.length - 1].label} (Ctrl+Shift+Z)` : "Nothing to redo";
    let hint = editing ? HINTS[tool] : HINTS.view;
    if (editing && tool === "cut" && renderedViewMode === "song") {
      hint = "Drag across lines to detach the versions at their ends. Middle-drag pans.";
    }
    if (pickParent) hint = "Click the version they were made from. Esc cancels.";
    hintEl.textContent = hint;
    helpBtn.title = hint;
    helpBtn.setAttribute("aria-label", hint);
    controls.classList.toggle("is-picking", !!pickParent);
    controls.classList.toggle("is-editing", editing);
    graphHost.classList.toggle("tool-cut", editing && tool === "cut");
    graphHost.classList.toggle("tool-connect", editing && tool === "connect");
  }

  // ---- undo/redo ----
  // An entry is either `rows` (relation rows as an edit found them;
  // `/api/relations/rows` writes them back and answers with the rows it
  // replaced, which redo writes back the same way) or a list of identity
  // `calls` with their `inverse` (link/unlink go through the dedup
  // ledger, so they're undone by the opposite judgment).
  const undoStack = [];
  const redoStack = [];
  function record(entry) {
    undoStack.push(entry);
    if (undoStack.length > 100) undoStack.shift();
    redoStack.length = 0;
    syncToolbar();
  }
  async function replay(entry) {
    if (entry.rows) {
      const res = await postJson("/api/relations/rows", { rows: entry.rows });
      return { label: entry.label, rows: res.redo };
    }
    for (const call of entry.calls) await postJson(call.path, call.body);
    return { label: entry.label, calls: entry.inverse, inverse: entry.calls };
  }
  let replaying = false;
  async function step(from, to, verb) {
    if (replaying || !from.length) return;
    replaying = true;
    const entry = from.pop();
    try {
      to.push(await replay(entry));
      flash(`${verb}: ${entry.label}`);
    } catch (err) {
      from.push(entry);
      showError(err.message);
    } finally {
      replaying = false;
      syncToolbar();
      refreshAfterEdit(currentEntryId);
    }
  }
  const undo = () => step(undoStack, redoStack, "Undid");
  const redo = () => step(redoStack, undoStack, "Redid");

  // A short note under the toolbar for what just happened.
  const flashEl = el("p", { className: "graph-flash font-sans text-[11px] text-secondary -mt-1 mr-0 mb-2 ml-0", hidden: true });
  let flashTimer = null;
  function flash(text) {
    flashEl.textContent = text;
    flashEl.hidden = false;
    clearTimeout(flashTimer);
    flashTimer = setTimeout(() => (flashEl.hidden = true), 4000);
  }
  section.appendChild(flashEl);

  // Sends a `/api/songs/edit` operation and records its undo. A
  // `different_song` block answers 409; `onBlocked` gets its message.
  async function songEdit(label, payload, { onBlocked } = {}) {
    errorEl.hidden = true;
    const res = await fetch(Backend.url("/api/songs/edit"), {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload),
    });
    let body = {};
    try {
      body = await res.json();
    } catch {}
    if (!res.ok) {
      if (res.status === 409 && onBlocked) onBlocked(body.message || "These are marked as different songs.");
      else showError(body.message || `request failed (${res.status})`);
      return false;
    }
    // This request handles conflicts itself; report successful writes to the player.
    LibraryChanges.wrote("/api/songs/edit");
    if (body.undo?.length) record({ label, rows: body.undo });
    flash(label);
    refreshAfterEdit(currentEntryId);
    return true;
  }

  // Identity links go through the dedup ledger; undo sends the opposite.
  async function identityEdit(label, call, inverse) {
    errorEl.hidden = true;
    try {
      await postJson(call.path, call.body);
    } catch (err) {
      showError(err.message);
      return;
    }
    record({ label, calls: [call], inverse: [inverse] });
    flash(label);
    refreshAfterEdit(currentEntryId);
  }
  const linkCall = (a, b) => ({ path: "/api/relations/link", body: { a, b } });
  const unlinkCall = (a, b) => ({ path: "/api/relations/unlink", body: { a, b } });
  // Undoes a Link without keeping the two apart, as Unlink would.
  const retractCall = (a, b) => ({ path: "/api/relations/unlink", body: { a, b, retract: true } });

  document.addEventListener("keydown", (e) => {
    if (S.currentMode !== "graph" || section.hidden) return;
    const active = document.activeElement;
    const typing = active && (active.tagName === "INPUT" || active.tagName === "TEXTAREA" || active.tagName === "SELECT");
    if (typing) return;
    const mod = e.ctrlKey || e.metaKey;
    if (mod && e.key.toLowerCase() === "z") {
      e.preventDefault();
      if (e.shiftKey) redo();
      else undo();
    } else if (mod && e.key.toLowerCase() === "y") {
      e.preventDefault();
      redo();
    } else if (e.key === "Escape") {
      resetSelection();
    } else if (editing && viewMode === "song" && (e.key === "Delete" || e.key === "Backspace") && selection.size) {
      e.preventDefault();
      detachSelection();
    }
  });

  function showError(message) {
    errorEl.hidden = false;
    errorEl.textContent = message;
  }

  // What tells versions with one title apart.
  function nodeMeta(d) {
    const bits = [];
    if (d.artists?.length) bits.push(d.artists.join(", "));
    const year = d.release_date && releaseYear(d.release_date);
    if (year && year !== "—") bits.push(year);
    if (d.duration_ms) bits.push(clockTime(d.duration_ms));
    bits.push(catalogNo(d.entry_id));
    if (d.identitySize > 1) bits.push(`${d.identitySize} uploads`);
    return bits.join(" · ");
  }
  function clockTime(ms) {
    const total = Math.round(ms / 1000);
    return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, "0")}`;
  }
  // A node's name with its first artist, for pickers and role lines.
  function nodeName(n) {
    if (!n) return "?";
    const title = n.title || catalogNo(n.entry_id);
    if (!n.title) return title;
    // Versions mostly share a title: name the performer, else the entry.
    return `${title} (${n.artists?.length ? n.artists[0] : catalogNo(n.entry_id)})`;
  }
  // "cover", "instrumental", ... for a `song_kind`; null when unknown.
  function songKindText(kind) {
    if (!kind) return null;
    const text = kind.transformation || (kind.kind === "derived_from" ? null : kind.kind);
    return text ? friendlyType(text.split(" ")[0]) : null;
  }
  const capitalize = (text) => text.charAt(0).toUpperCase() + text.slice(1);
  function roleText(d) {
    if (d.detached) return "Detached from this song. It stays here, faded, until you leave this song.";
    if (!d.inSong) return viewMode === "song" ? "Not in this song." : null;
    if (d.isOriginal) return "The original.";
    const kind = songKindText(d.songKind);
    const parent = d.songParent ?? d.songOriginal;
    const what = kind ? capitalize(kind) : "A version";
    return `${what} of ${nodeName(currentNodesById.get(String(parent))) || catalogNo(parent)}.`;
  }
  const button = (text, onclick, extra = {}) => el("button", { className: "btn btn-sm", type: "button", text, onclick, ...extra });

  // The transformation select, preset to `current`.
  function kindSelect(current) {
    return el(
      "select",
      { className: "graph-detail-relate-select [.graph-detail-edition_&:first-child]:basis-[100%] [.graph-detail-edition_&:first-child]:min-h-8 [.graph-detail-fields_&]:min-w-[180px] [.graph-detail-fields_&]:min-h-7 flex-1", "aria-label": "Kind of version" },
      TRANSFORMATIONS.map(([group, opts]) =>
        el(
          "optgroup",
          { label: group },
          opts.map(([value, label]) => el("option", { value, text: label, selected: value === (current || "") }))
        )
      )
    );
  }
  const kindOf = (d) => d.songKind?.transformation?.split(" ")[0] || (d.songKind && d.songKind.kind !== "derived_from" ? d.songKind.kind : "");

  function renderDetail(data) {
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: data.title || catalogNo(data.entry_id) }));
    const meta = nodeMeta(data);
    detailPanel.appendChild(
      el("p", { className: "graph-detail-type font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0", text: [friendlyType(data.entry_type), meta].filter(Boolean).join(" · ") })
    );
    const role = roleText(data);
    if (role) detailPanel.appendChild(el("p", { className: "graph-detail-role text-[13px] mt-0 mr-0 mb-2 ml-0", text: role }));
    const sources = data.sources || [];
    if (sources.length) {
      const stamps = el("div", { className: "stamps flex flex-wrap gap-2 mb-7 [.source-section_&]:mb-0" });
      for (const s of sources) stamps.appendChild(stamp(s.source, s.identifier, s.source in PLATFORM_COLOR));
      detailPanel.appendChild(stamps);
    } else {
      detailPanel.appendChild(el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: "No sources." }));
    }
    if (data.foldsInto != null) {
      const target = currentNodesById.get(String(data.foldsInto));
      detailPanel.appendChild(
        el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: `Plays score ${target ? nodeName(target) : catalogNo(data.foldsInto)}.` })
      );
    }
    const actions = el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" });
    if (viewMode === "song" && data.identitySize > 1) {
      const open = expanded.has(data.identity);
      actions.appendChild(
        button(open ? "Collapse uploads" : `Show ${data.identitySize} uploads`, () => {
          if (open) expanded.delete(data.identity);
          else expanded.add(data.identity);
          if (lastData) buildGraph(lastData);
        })
      );
    }
    if (data.entry_id !== currentEntryId) {
      actions.appendChild(button("Focus graph here", () => viewGraph(data.entry_id)));
    }
    if (actions.children.length) detailPanel.appendChild(actions);
    if (data.detached) {
      const parent = currentNodesById.get(String(data.formerParent));
      detailPanel.appendChild(
        el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [
          button(editing ? "Put back" : "Put back (switch to Edit)", () => {
            if (!editing) return;
            songEdit(`Put back ${nodeName(data)}`, {
              op: "set_parent",
              entries: [data.entry_id],
              parent: parent ? data.formerParent : anchorOriginal(),
              transformation: data.formerKind || null,
              unblock: true,
            });
          }),
        ])
      );
      return;
    }
    if (editing && viewMode === "song") detailPanel.appendChild(songActions([data]));
  }

  // Edit actions for one or more versions in song view.
  function songActions(nodes) {
    const box = el("div", { className: "graph-detail-edition mt-2.5 pt-2.5 border-t border-t-base-300" });
    const inSong = nodes.filter((n) => n.inSong);
    const outside = nodes.filter((n) => !n.inSong);
    const ids = (list) => list.map((n) => n.entry_id);
    if (outside.length) {
      box.appendChild(
        el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: "Attach to this song: pick what it was made from." })
      );
      const kind = kindSelect("cover");
      box.appendChild(
        el("div", { className: "graph-detail-relate flex gap-1.5 mt-2.5 pt-2.5 border-t border-t-base-300 [.graph-detail-edition_&]:flex-wrap [.graph-detail-edition_&]:mt-1 [.graph-detail-edition_&]:pt-0 [.graph-detail-edition_&]:border-t-0" }, [
          kind,
          button("Attach under…", () => startPickParent(outside, kind.value)),
        ])
      );
    }
    if (!inSong.length) return box;
    const single = inSong.length === 1 ? inSong[0] : null;
    const kind = kindSelect(single ? kindOf(single) : "");
    const relabel = button(single ? "Save kind" : "Apply kind", async () => {
      // Each version keeps what it was made from; only the kind changes.
      const byParent = new Map();
      for (const n of inSong) {
        const parent = n.songParent ?? n.songOriginal;
        if (parent == null || n.isOriginal) continue;
        if (!byParent.has(parent)) byParent.set(parent, []);
        byParent.get(parent).push(n.entry_id);
      }
      if (!byParent.size) {
        showError("The original isn't made from anything: pick a version to give it a kind.");
        return;
      }
      const rows = [];
      const label = `Mark ${inSong.length > 1 ? `${inSong.length} versions` : nodeName(single)} as ${friendlyType(kind.value || "other version")}`;
      for (const [parent, entries] of byParent) {
        const res = await rawSongEdit({ op: "set_parent", entries, parent, transformation: kind.value || null });
        if (!res) break;
        rows.push(...res);
      }
      if (rows.length) record({ label, rows });
      flash(label);
      refreshAfterEdit(currentEntryId);
    });
    box.appendChild(el("div", { className: "graph-detail-relate flex gap-1.5 mt-2.5 pt-2.5 border-t border-t-base-300 [.graph-detail-edition_&]:flex-wrap [.graph-detail-edition_&]:mt-1 [.graph-detail-edition_&]:pt-0 [.graph-detail-edition_&]:border-t-0" }, [kind, relabel]));
    const actions = el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" });
    if (single && !single.isOriginal) {
      actions.appendChild(
        button("Set as original", () =>
          songEdit(`Make ${nodeName(single)} the original`, { op: "set_original", entry: single.entry_id })
        )
      );
    }
    actions.appendChild(button("Move under…", () => startPickParent(inSong, kind.value)));
    actions.appendChild(
      button(inSong.length > 1 ? `Detach ${inSong.length} versions` : "Detach from song", () => detachNodes(inSong), {
        title: "Take it out of this song for good (Delete)",
      })
    );
    box.appendChild(actions);
    return box;
  }

  // `songEdit` without the bookkeeping, for an action that sends several
  // operations and records them as one undo step. Returns the undo rows,
  // or null after showing the error.
  async function rawSongEdit(payload) {
    try {
      return (await postJson("/api/songs/edit", payload)).undo || [];
    } catch (err) {
      showError(err.message);
      return null;
    }
  }

  function detachNodes(nodes) {
    const leaving = nodes.filter((n) => n.inSong && !n.detached);
    const entries = leaving.map((n) => n.entry_id);
    if (!entries.length) return;
    for (const n of leaving) {
      detachedHere.set(n.identity ?? n.entry_id, {
        ...n,
        formerParent: n.songParent ?? n.songOriginal,
        formerKind: kindOf(n),
      });
    }
    const label = entries.length > 1 ? `Detach ${entries.length} versions` : `Detach ${nodeName(leaving[0])}`;
    songEdit(label, { op: "detach", entries }).then((ok) => {
      if (!ok) for (const n of leaving) detachedHere.delete(n.identity ?? n.entry_id);
    });
  }
  // Versions an edit took out of the anchor's song, from whichever view
  // (a Cut in All relations, an unlinked upload): kept as ghosts too, the
  // same as a detach from song view. An upload leaving a recording that
  // stays gets a ghost of its own.
  function noteDetached(prev, next) {
    const before = songMembers(prev);
    if (!before) return;
    const after = new Set((songMembers(next) || []).map((n) => n.entry_id));
    const byIdentity = new Map();
    for (const n of before) {
      const identity = n.identity ?? n.entry_id;
      if (!byIdentity.has(identity)) byIdentity.set(identity, []);
      byIdentity.get(identity).push(n);
    }
    const ghost = (key, rep, uploads) => {
      if (detachedHere.has(key)) return;
      const fields = nodeFields(rep);
      detachedHere.set(key, {
        ...fields,
        subtitle: rep.artists?.[0],
        sources: uploads.flatMap((n) => n.sources || []),
        formerParent: rep.song_parent ?? rep.song_original,
        formerKind: kindOf(fields),
      });
    };
    for (const [identity, uploads] of byIdentity) {
      const gone = uploads.filter((n) => !after.has(n.entry_id));
      if (gone.length === uploads.length) {
        ghost(identity, uploads.find((n) => n.entry_id === identity) || uploads[0], uploads);
      } else {
        for (const n of gone) ghost(n.entry_id, n, [n]);
      }
    }
  }
  function detachSelection() {
    detachNodes([...selection].map((id) => currentNodesById.get(id)).filter(Boolean));
  }

  function renderSelection() {
    const nodes = [...selection].map((id) => currentNodesById.get(id)).filter(Boolean);
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: `${nodes.length} selected` }));
    const list = el("ul", { className: "graph-selection-list mt-0 mr-0 mb-1 ml-0 pl-4.5 text-[12px] max-h-[9em] overflow-y-auto" });
    for (const n of nodes) list.appendChild(el("li", { text: `${nodeName(n)} · ${catalogNo(n.entry_id)}` }));
    detailPanel.appendChild(list);
    if (editing && viewMode === "song") detailPanel.appendChild(songActions(nodes));
  }

  function startPickParent(nodes, transformation) {
    pickParent = { nodes, transformation };
    syncToolbar();
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: "Move under…" }));
    detailPanel.appendChild(
      el("p", {
        className: "graph-detail-empty text-base-content/48 text-[12px] m-0",
        text: `Click the version ${nodes.length > 1 ? "these were" : `${nodeName(nodes[0])} was`} made from. Esc cancels.`,
      })
    );
    detailPanel.appendChild(el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [button("Cancel", () => resetSelection())]));
  }

  // The second half of "Move under…" (and of Connect in song view):
  // `nodes` were made from `parent`.
  function chooseParent({ nodes, transformation }, parent) {
    pickParent = null;
    syncToolbar();
    const entries = nodes.map((n) => n.entry_id).filter((id) => id !== parent.entry_id);
    if (!entries.length) return;
    const who = entries.length > 1 ? `${entries.length} versions` : nodeName(nodes.find((n) => n.entry_id === entries[0]));
    const kind = transformation ? friendlyType(transformation) : "version";
    const label = `Put ${who} under ${nodeName(parent)} as ${kind}`;
    const payload = { op: "set_parent", entries, parent: parent.entry_id, transformation: transformation || null };
    const blocked = (message) => showBlocked(message, () => songEdit(label, { ...payload, unblock: true }));
    const sameSong = parent.inSong && nodes.every((n) => n.inSong);
    if (sameSong || nodes.every((n) => n.inSong || n.alone)) {
      songEdit(label, payload, { onBlocked: blocked });
      return;
    }
    // Across songs: either take just these versions over, or merge the
    // songs they're in.
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: label }));
    detailPanel.appendChild(
      el("p", {
        className: "graph-detail-empty text-base-content/48 text-[12px] m-0",
        text: "These belong to another song. Move only them, or merge their whole song into this one?",
      })
    );
    detailPanel.appendChild(
      el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [
        button("Move only these", () =>
          songEdit(label, { op: "move", entries, parent: parent.entry_id, transformation: transformation || null })
        ),
        button("Merge the songs", () => songEdit(`Merge songs: ${label}`, payload, { onBlocked: blocked })),
        button("Cancel", () => resetSelection()),
      ])
    );
  }

  function showBlocked(message, retry) {
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: "Marked as different songs" }));
    detailPanel.appendChild(
      el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: `${message}. Someone detached one from the other earlier.` })
    );
    detailPanel.appendChild(
      el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [
        button("Attach anyway", retry, { title: "Lifts the block between the two songs" }),
        button("Cancel", () => resetSelection()),
      ])
    );
  }

  // ---- SVG skeleton, built once — renderGraph()/update() below only
  // touch the node/edge data joins inside it from here on. ----
  const svg = svgEl("svg", {
    class: "graph-svg",
    viewBox: `0 0 ${GRAPH_CANVAS_WIDTH} ${GRAPH_CANVAS_HEIGHT}`,
  });
  // A single persistent graph editor only ever needs one id per marker —
  // no per-entry suffix needed now that this SVG isn't rebuilt per entry.
  const defs = svgEl("defs");
  for (const [id, cls] of [
    [EDITION_MARKER_ID, "graph-arrowhead edition"],
  ]) {
    const marker = svgEl("marker", {
      id,
      viewBox: "0 0 10 10",
      refX: 9,
      refY: 5,
      // Fixed size: in the default stroke-width units an edition arrow
      // would grow with its confidence-scaled stroke (`edgeStrokeWidth`).
      markerUnits: "userSpaceOnUse",
      markerWidth: 9,
      markerHeight: 9,
      orient: "auto-start-reverse",
      class: cls,
    });
    marker.appendChild(svgEl("path", { d: "M0,0 L10,5 L0,10 Z" }));
    defs.appendChild(marker);
  }
  const viewport = svgEl("g", { class: "viewport" });
  // Edition-group blobs, painted under everything else (see `updateHulls`).
  const hullLayer = svgEl("g", { class: "hulls" });
  const edgeLayer = svgEl("g", { class: "edges" });
  const nodeLayer = svgEl("g", { class: "nodes" });
  // Labels live in their own layer, stacked above every node — SVG paints
  // in document order, so a label nested inside its own node's <g> (as it
  // used to be) could still end up underneath a *different*, later node's
  // shape wherever the two overlap. Splitting it out means every label
  // paints over every node shape regardless of who's on top of whom
  // otherwise. It's a separate, non-interactive tree: labels already had
  // `pointer-events: none` (see .node-label), so nothing about
  // drag/click/hover handling changes by moving them out of the
  // draggable node <g>.
  const labelLayer = svgEl("g", { class: "labels" });
  // The in-progress "creating a link" line — one node picked, the other
  // end trails the pointer until a second node is clicked (or the
  // gesture is cancelled). Lives in `viewport` (not its own top-level
  // layer) so it shares the same world coordinate space as node
  // positions/zoom-pan; appended last so it always paints over every
  // node/edge it crosses. See `updatePendingLine`.
  const pendingLine = svgEl("line", { class: "pending-link-line" });
  // The Cut tool's stroke, in world coordinates like the edges it cuts.
  const cutPath = svgEl("polyline", { class: "cut-path" });
  viewport.appendChild(hullLayer);
  viewport.appendChild(edgeLayer);
  viewport.appendChild(nodeLayer);
  viewport.appendChild(labelLayer);
  viewport.appendChild(pendingLine);
  viewport.appendChild(cutPath);
  svg.appendChild(defs);
  svg.appendChild(viewport);
  graphHost.appendChild(svg);
  const hoverLabel = el("div", { className: "graph-hover-label absolute z-5 pointer-events-none bg-base-content text-base-100 font-sans text-[11px] py-[3px] px-1.5 max-w-[220px] whitespace-nowrap overflow-hidden text-ellipsis [transform:translate(-50%,_-130%)]", hidden: true });
  graphHost.appendChild(hoverLabel);

  // Labels stay a fixed screen size/offset regardless of zoom, the same
  // way map labels don't grow with the terrain: each label's own
  // `translate(x,y) scale(1/k)` places it at its node's position (same
  // as the node <g>'s own translate) but then cancels the viewport's
  // `scale(k)` for that element alone, leaving everything else's size —
  // the node shapes, the edges — scaling normally. Recomputed on every
  // zoom/pan since the *cancellation factor* depends on the current k,
  // not on anything about the node; recomputed on every tick since the
  // translate half depends on the node's (possibly still-moving)
  // position.
  let currentZoomK = 1;
  // Set once the user pans or zooms; until then a resize of the canvas
  // (the page laying out after the first fit) re-frames the graph.
  let cameraMovedByUser = false;
  function labelTransform(d) {
    return `translate(${d.x},${d.y}) scale(${1 / currentZoomK})`;
  }
  const zoomBehavior = d3
    .zoom()
    .scaleExtent([0.15, 3])
    // The middle button always pans. The Cut tool's left drag cuts, so
    // only the wheel and the middle button move the camera then.
    .filter((event) => event.type === "wheel" || event.button === 1 || !(editing && tool === "cut"))
    .on("zoom", (event) => {
      if (event.sourceEvent) cameraMovedByUser = true;
      viewport.setAttribute("transform", event.transform.toString());
      currentZoomK = event.transform.k;
      d3.select(labelLayer).selectAll(".node-label").attr("transform", labelTransform);
      updateLabelVisibility();
    })
    .on("end", () => rememberLayout());
  d3.select(svg).call(zoomBehavior);
  // No autoscroll on a middle-button pan. Capture phase: d3-zoom stops
  // other listeners from seeing the mousedown.
  svg.addEventListener("mousedown", (event) => event.button === 1 && event.preventDefault(), true);

  // Cytoscape's `cy.fit()` used to re-center/re-scale the camera onto
  // whatever the layout actually produced — seeding node positions inside
  // the container bounds only keeps the *starting* layout framed; once
  // the force simulation's repulsion pushes nodes outward from there,
  // nothing else re-frames the view, so content silently drifts past the
  // visible edges. This is the same idea via d3-zoom's own programmatic
  // transform instead: compute a bounding box over the current node
  // positions and pan/scale to fit it, with a mild zoom-in cap so a
  // single-node graph doesn't fill the container edge-to-edge.
  function fitToContent() {
    cameraMovedByUser = false;
    const nodes = Array.from(currentNodesById.values());
    if (!nodes.length) return;
    const minX = Math.min(...nodes.map((n) => n.x));
    const maxX = Math.max(...nodes.map((n) => n.x));
    const minY = Math.min(...nodes.map((n) => n.y));
    const maxY = Math.max(...nodes.map((n) => n.y));
    const rect = graphHost.getBoundingClientRect();
    const w = Math.max(rect.width, 200);
    // The detail panel floats over the canvas bottom in Graph mode: fit
    // the graph into what it leaves visible.
    const panelCover = detailPanel.parentElement === stage ? detailPanel.offsetHeight : 0;
    const h = Math.max(rect.height - panelCover, 200);
    // Labels keep their screen size at any zoom, so their room is
    // reserved in screen pixels: half a label's width beside the
    // outermost nodes, two lines below the lowest.
    const sidePad = 22 * LABEL_CHAR_WIDTH * 0.5 + 8;
    const floating = graphHost.closest("#view-graph") ? controls.offsetHeight + 12 : 0;
    const topPad = GRAPH_NODE_RADIUS + 12 + floating;
    const bottomPad = LABEL_OFFSET_Y + LABEL_LINE_HEIGHT * 2 + 8;
    // A few close nodes should fill the canvas (cap 2); a lone node
    // keeps the mild cap so it isn't blown up edge to edge.
    const scale = Math.min(
      nodes.length > 1 ? 2 : 1.5,
      Math.max(w - 2 * sidePad, 50) / Math.max(maxX - minX, 1),
      Math.max(h - topPad - bottomPad, 50) / Math.max(maxY - minY, 1)
    );
    const tx = w / 2 - (scale * (minX + maxX)) / 2;
    const ty = topPad + (h - topPad - bottomPad) / 2 - (scale * (minY + maxY)) / 2;
    d3.select(svg)
      .transition()
      .duration(300)
      .call(zoomBehavior.transform, d3.zoomIdentity.translate(tx, ty).scale(scale));
  }

  // The controls float over the canvas: re-frame when they change height.
  new ResizeObserver(() => {
    if (!cameraMovedByUser && graphHost.offsetParent) fitToContent();
  }).observe(controls);

  let observedSize = "";
  new ResizeObserver(() => {
    const r = graphHost.getBoundingClientRect();
    const size = `${Math.round(r.width)}x${Math.round(r.height)}`;
    if (size === observedSize || r.width < 50 || cameraMovedByUser) return;
    observedSize = size;
    fitToContent();
  }).observe(graphHost);

  function showHoverLabel(d) {
    const t = d3.zoomTransform(svg);
    const [x, y] = t.apply([d.x, d.y]);
    hoverLabel.textContent = nodeName(d);
    hoverLabel.style.left = `${x}px`;
    hoverLabel.style.top = `${y}px`;
    hoverLabel.hidden = false;
  }
  function hideHoverLabel() {
    hoverLabel.hidden = true;
  }

  // Edges carry real, otherwise-invisible data (kind/origin/confidence
  // for a dedup edge) that
  // color/dash-pattern alone only hints at. Surfaced on hover rather than
  // click since click is already spoken for (link/unlink/force-block —
  // see the hint text above the graph), the same split as a node's own
  // hover-for-title vs. click-for-select/link.
  function edgeHoverText(d) {
    if (d.edgeType === "tree") {
      return `${capitalize(d.kindText || "version")} of ${truncateLabel(nodeName(d.source), 40)}`;
    }
    if (d.edgeType === "identity") return "same recording, another upload";
    const parts = [edgeKindLabel(d)];
    if (d.directed) parts[0] += ` of ${truncateLabel(endpointLabel(d.source), 28)}`;
    else if (EDITION_KIND_SET.has(d.kind)) parts.push("original unknown");
    parts.push(d.origin, EDGE_STATE_LABEL[d.state]);
    if (typeof d.confidence === "number") parts.push(`${Math.round(d.confidence * 100)}% confidence`);
    return parts.filter(Boolean).join(" · ");
  }
  // What an edge says, most specific first: the edition's transformation
  // ("instrumental"), else its kind.
  function edgeKindLabel(d) {
    if (d.transformation) return friendlyType(d.transformation);
    return d.kind === "derived_from" ? "other version" : friendlyType(d.kind);
  }
  // Only the states that change what an edge means; an edition or a
  // relation is just that.
  const EDGE_STATE_LABEL = { active: "linked", blocked: "blocked", removed: "removed" };
  function showEdgeHoverLabel(event, d) {
    const [x, y] = d3.pointer(event, graphHost);
    hoverLabel.textContent = edgeHoverText(d);
    hoverLabel.style.left = `${x}px`;
    hoverLabel.style.top = `${y}px`;
    hoverLabel.hidden = false;
  }

  let selected = null;
  // True while the "pick a kind" panel from a completed node-pair click
  // is showing (see `showCreateLinkPicker`) — distinct from `selected`,
  // which is already back to null by then (the *node*-picking half of the
  // gesture is done; only the kind choice is still pending). Tracked so a
  // background click or a third node click knows there's still an
  // in-progress gesture to cancel/replace even though `selected` alone
  // wouldn't show it.
  let pickerOpen = false;
  // Last known pointer position, in the same world coordinate space as
  // node `x`/`y` (see `updatePendingLine`) — updated on every `mousemove`
  // over the graph, read from both that handler and `ticked()` so the
  // dangling line keeps tracking the pointer even while only the
  // selected node itself is drifting (simulation still settling) and
  // vice versa.
  let pendingMouseX = 0;
  let pendingMouseY = 0;
  // The current node/link datum objects, keyed by id — the single source
  // of truth for both the simulation and the DOM. Kept across renderGraph
  // calls (rather than rebuilt from scratch) so a re-fetch after a click
  // or edit carries over each existing node's placement
  // instead of visibly resetting it.
  let currentNodesById = new Map();
  let currentLinks = [];
  const layoutMemory = createGraphLayoutMemory();
  let renderedViewMode = null;
  let renderedEntryId = null;
  function rememberLayout() {
    if (!currentNodesById.size || renderedEntryId === null) return;
    layoutMemory.remember(renderedViewMode, currentNodesById.values(), renderedEntryId, d3.zoomTransform(svg));
  }
  window.addEventListener("pagehide", () => {
    rememberLayout();
    layoutMemory.flush();
  });
  // True for the ~300ms window right after `update()` plays the
  // old-position -> new-position morph transition (see `update()`'s end)
  // — `ticked()` skips repositioning while this is set, since the physics
  // has *already* fully settled by then (the fixed-tick-count settle
  // below runs synchronously before any of this). A drag during the
  // transition must not snap every node straight to its final spot.
  let morphing = false;
  // Bumped every time `update()` starts a new morph — its `.end()`
  // handler only clears `morphing` if it's still the most recent one, so
  // a morph interrupted by a rapid second re-anchor (its transitions
  // literally cancelled by the new ones landing on the same elements)
  // doesn't clear the flag out from under the newer morph that's still
  // running.
  let morphGeneration = 0;
  // Bumped on every `load()`/`refresh()` call; a fetch that resolves after
  // a newer one started (e.g. a slow relations fetch for an entry the user
  // has since navigated away from) checks this before touching the DOM, so
  // it can't clobber a more recent render with stale data.
  let loadToken = 0;
  // The last relations response, rebuilt without a refetch when "Show
  // removed links" is toggled.
  let lastData = null;

  // Positions/hides the dangling "creating a link" line every frame it
  // could plausibly need to move: on `mousemove` (pointer moved, node
  // stationary) and from `ticked()` (node still settling, pointer
  // stationary). Reads `selected`'s *live* position from
  // `currentNodesById` rather than the stale datum captured at click time
  // — the node keeps moving under the simulation right after it's picked.
  function updatePendingLine() {
    if (selected === null) {
      pendingLine.classList.remove("visible");
      return;
    }
    const node = currentNodesById.get(String(selected));
    if (!node) return;
    pendingLine.classList.add("visible");
    pendingLine.setAttribute("x1", node.x);
    pendingLine.setAttribute("y1", node.y);
    pendingLine.setAttribute("x2", pendingMouseX);
    pendingLine.setAttribute("y2", pendingMouseY);
  }
  svg.addEventListener("mousemove", (event) => {
    if (selected === null) return;
    [pendingMouseX, pendingMouseY] = d3.pointer(event, viewport);
    updatePendingLine();
  });
  // A click that lands on neither a node nor an edge — i.e. empty canvas
  // (or a pan-drag's synthetic click, which d3-zoom itself suppresses
  // before it ever reaches here) — cancels whichever half of the
  // create-a-link gesture is still in progress. Left alone when nothing
  // is pending so an ordinary background click doesn't also blow away an
  // already-open node detail panel.
  svg.addEventListener("click", (event) => {
    if (selected === null && !pickerOpen) return;
    if (event.target.closest(".node") || event.target.closest(".edge-item")) return;
    resetSelection();
  });

  // `distance`/`strength` vary per dedup edge by `d.confidence` (see
  // `edgeLinkDistance`/`edgeLinkStrength` below) — a manual/high-confidence
  // link pulls its pair in tight, a weak automatic suggestion sits looser.
  // For a hub with many same-kind neighbors this turns the uniform
  // charge/link equilibrium (which otherwise settles into an
  // undifferentiated ring, since every spoke has identical distance and
  // strength) into a radial gradient that actually encodes something,
  // instead of only being visible as a stroke-width difference.
  const linkForce = d3
    .forceLink()
    .id((d) => d.id)
    .distance(edgeLinkDistance)
    .strength(edgeLinkStrength);
  // A gentle pull toward the viewport center replaces the old hack of
  // hard-pinning the anchor node (`fx`/`fy` fixed forever) to keep the
  // graph from drifting off-center: that pin froze one node in place while
  // charge/link forces kept moving everything else around it, which reads
  // as an obviously fake "everything orbits a nailed-down point" layout.
  // A low-strength forceX/forceY has no privileged node — it nudges the
  // whole graph's center of mass back toward the middle without ever
  // fully overriding what charge/link settle on, so the layout still
  // looks like one physical system. Target is recomputed in `update()`
  // (the container can resize) and read fresh on every `simulation.nodes()`
  // re-initialization via the closure.
  let centerX = 0;
  let centerY = 0;
  const simulation = d3
    .forceSimulation()
    .randomSource(mulberry32(0x9e3779b9))
    .force("charge", d3.forceManyBody().strength(-60).distanceMin(15).distanceMax(300))
    .force("link", linkForce)
    .force("x", d3.forceX(() => centerX).strength(0.03))
    .force("y", d3.forceY(() => centerY).strength(0.03))
    // Distance/strength jitter alone spreads edges apart, but nothing
    // stopped two nodes from landing on top of each other regardless —
    // that needs actual collision resolution. `randomSource` above exists
    // specifically to make forceCollide's own internal tie-breaking
    // (nudging exactly-coincident nodes apart) deterministic, so this was
    // always meant to be paired with it. Full strength (the default, 1)
    // snaps overlaps back apart hard enough that dragging one node through
    // a dense cluster reads as everything else jiggling rather than
    // settling — softened strength plus a couple of resolution passes
    // spreads that correction out more smoothly instead of overshooting
    // and correcting every tick.
    .force("collide", d3.forceCollide(GRAPH_LABEL_RADIUS).strength(0.6).iterations(2))
    .velocityDecay(0.75)
    .on("tick", ticked)
    .on("end", rememberLayout)
    .stop();
  // Reheating this hot during a drag is what feeds the collide jiggle
  // above: alpha scales every force's per-tick impulse, so a high sustained
  // alphaTarget makes neighbors overreact to the dragged node shoving
  // through their collision radius. Lower keeps the drag visibly live
  // (link tension still follows immediately) without amplifying every
  // nearby collision into a visible shudder.
  const ALPHA_DRAG = 0.2;

  // Shared by `ticked()` and `update()`'s morph transition (see
  // `morphing`) — both need the exact same source/target -> line-endpoint
  // math, just fed live simulation positions vs. a transition's
  // interpolated ones, so it takes plain `{x,y}` points rather than
  // reading `d.source`/`d.target` itself.
  function edgeLineCoords(d, source, target) {
    if (d.edgeType === "tree" || d.directed) {
      // Shorten the line short of the target node's edge so the
      // arrowhead is visible instead of hiding under the node shape.
      const dx = target.x - source.x;
      const dy = target.y - source.y;
      const dist = Math.hypot(dx, dy) || 1;
      const r = GRAPH_NODE_RADIUS + 2;
      return { x1: source.x, y1: source.y, x2: target.x - (dx / dist) * r, y2: target.y - (dy / dist) * r };
    }
    return { x1: source.x, y1: source.y, x2: target.x, y2: target.y };
  }

  function ticked() {
    if (morphing) return;
    d3.select(nodeLayer)
      .selectAll(".node")
      .attr("transform", (d) => `translate(${d.x},${d.y})`);
    d3.select(labelLayer).selectAll(".node-label").attr("transform", labelTransform);
    d3.select(edgeLayer)
      .selectAll(".edge-item")
      .each(function (d) {
        // Both the visible line and its wider invisible hitbox sibling
        // (see the edge join in `update()`) share one path — position
        // both at once rather than picking them apart here.
        const { x1, y1, x2, y2 } = edgeLineCoords(d, d.source, d.target);
        d3.select(this).selectAll("line").attr("x1", x1).attr("y1", y1).attr("x2", x2).attr("y2", y2);
        d3.select(this)
          .select(".edge-label")
          .attr("x", (x1 + x2) / 2)
          .attr("y", (y1 + y2) / 2);
      });
    updateHulls();
    updateLabelVisibility();
    updatePendingLine();
  }

  // One blob per edition group with two or more nodes on screen (see
  // `.edition-hull`); a group's nodes all carry its `editionGroup`.
  function updateHulls() {
    const groups = new Map();
    for (const n of viewMode === "raw" ? currentNodesById.values() : []) {
      if (n.editionGroup == null || !(n.editionSize > 1)) continue;
      if (!groups.has(n.editionGroup)) groups.set(n.editionGroup, []);
      groups.get(n.editionGroup).push([n.x, n.y]);
    }
    const hulls = Array.from(groups, ([group, points]) => ({ group, points })).filter((h) => h.points.length > 1);
    d3.select(hullLayer)
      .selectAll(".edition-hull")
      .data(hulls, (h) => h.group)
      .join("path")
      .attr("class", "edition-hull")
      .attr("d", (h) => {
        const ring = (h.points.length > 2 && d3.polygonHull(h.points)) || h.points;
        return `M${ring.map((point) => point.join(",")).join("L")}Z`;
      });
  }

  // Greedy priority-based label culling — the same idea map apps use:
  // place the highest-priority labels first, then skip any lower-
  // priority one whose screen-space box would overlap an already-placed
  // label, rather than letting them pile into unreadable noise. The node
  // shape itself stays visible either way (only `.node-label` is hidden
  // via CSS), and the hover label (showHoverLabel) is what surfaces a
  // culled title on demand, so nothing actually becomes undiscoverable.
  // Recomputed on every tick and every zoom/pan: node *screen* spacing
  // changes with both (zooming in spreads nodes apart in screen space
  // even though each label's own screen size stays fixed), so what's
  // droppable changes too — zooming in should reveal previously-hidden
  // labels once there's room, exactly like a map.
  // A node's label: its title, then (song view) who performs it, since
  // a song's versions mostly share one title.
  function labelLines(n) {
    const lines = [truncateLabel(n.title, 22) || catalogNo(n.entry_id)];
    if (n.subtitle) lines.push(truncateLabel(n.subtitle, 22));
    return lines;
  }
  function updateLabelVisibility() {
    const t = d3.zoomTransform(svg);
    const boxes = Array.from(currentNodesById.values()).map((n) => {
      const [sx, sy] = t.apply([n.x, n.y]);
      const lines = labelLines(n);
      const halfWidth = (Math.max(...lines.map((l) => Array.from(l).length)) * LABEL_CHAR_WIDTH) / 2;
      return {
        id: n.id,
        priority: GRAPH_LABEL_PRIORITY[n.kind] ?? 3,
        left: sx - halfWidth,
        right: sx + halfWidth,
        top: sy + LABEL_OFFSET_Y,
        bottom: sy + LABEL_OFFSET_Y + LABEL_LINE_HEIGHT * lines.length,
      };
    });
    boxes.sort((a, b) => a.priority - b.priority);
    const placed = [];
    const visible = new Set();
    for (const box of boxes) {
      const overlaps = placed.some(
        (p) => box.left < p.right && box.right > p.left && box.top < p.bottom && box.bottom > p.top
      );
      if (!overlaps) {
        placed.push(box);
        visible.add(box.id);
      }
    }
    d3.select(labelLayer)
      .selectAll(".node-label")
      .classed("label-hidden", (d) => !visible.has(d.id));
  }

  function nodeClass(d) {
    return [
      "node",
      d.kind,
      `type-${d.entry_type || "unknown"}`,
      d.entry_id === selected ? "selected-for-link" : "",
      selection.has(d.id) ? "selected" : "",
      d.editionSize > 1 && d.defaultEdition && viewMode === "raw" ? "edition-default" : "",
      d.foldsInto != null ? "edition-folded" : "",
      d.isOriginal ? "song-original" : "",
      d.detached ? "detached" : "",
      d.identitySize > 1 && !expanded.has(d.identity) ? "stacked" : "",
      d.conflict ? "conflict" : "",
    ]
      .filter(Boolean)
      .join(" ");
  }
  function edgeClass(d) {
    if (d.edgeType === "tree") return "edge tree";
    if (d.edgeType === "identity") return "edge identity-link";
    return [
      "edge",
      "dedup",
      d.state,
      d.state === "active" ? (d.origin === "manual" ? "active-manual" : "active-heuristic") : "",
    ]
      .filter(Boolean)
      .join(" ");
  }

  // Dedup edges carry a real confidence value (manual links are 1.0;
  // automatic RELATE-tier links carry the model's probability) — using it
  // for stroke width means a hub with many same-kind neighbors (identical
  // color/dash pattern otherwise) still reads as "some of these are more
  // certain than others" instead of forty identical spokes. `null` leaves
  // the CSS class's own stroke-width alone (tree/identity edges, or any
  // dedup edge missing a confidence value).
  function edgeMarker(d) {
    if (d.edgeType === "tree") return `url(#${EDITION_MARKER_ID})`;
    return d.directed && d.enabled ? `url(#${EDITION_MARKER_ID})` : null;
  }
  function edgeStrokeWidth(d) {
    if (d.edgeType !== "dedup" || typeof d.confidence !== "number") return null;
    return `${(1 + d.confidence * 2.5).toFixed(2)}px`;
  }
  // Confidence alone doesn't actually vary in practice — a component's
  // members are overwhelmingly manual/RELATE-confirmed links that all sit
  // at confidence 1.0 — so scaling distance by confidence collapsed to the
  // same constant for every edge and a hub with many members still settled
  // into one perfectly uniform ring (identical distance *and* identical
  // mutual repulsion is exactly the equilibrium that produces a circle).
  //
  // What actually breaks the circle is giving each edge its own
  // distance/strength at all. `hashUnit`
  // (already used to seed node starting positions, see above) gives a
  // per-edge offset that's random-*looking* but stable across reloads —
  // same graph, same jitter, same layout — rather than reintroducing the
  // "different shape every reload" problem the deterministic tick count
  // and seeded random source above exist to avoid.
  function edgeLinkDistance(d) {
    const conf = typeof d.confidence === "number" ? d.confidence : 0.5;
    const base = 110 - conf * 40; // 70 (confident dedup) .. 110 (weak dedup)
    const jitter = (hashUnit(d.id, "link-dist") - 0.5) * 60; // ±30px, stable per edge
    return Math.max(30, base + jitter);
  }
  function edgeLinkStrength(d) {
    const conf = typeof d.confidence === "number" ? d.confidence : 0.5;
    return 0.35 + conf * 0.25 + hashUnit(d.id, "link-strength") * 0.15;
  }

  // Click vs. drag disambiguation: d3-drag fires start/drag/end for every
  // pointer-down, including a plain click with no movement, and a native
  // `click` listener on the same element would double up with it. Track
  // the *pointer's* total displacement (not the node's) and treat
  // anything under a few pixels as a click — the same "select, then click
  // a target to link" flow as before, just driven by dragend rather than
  // a separate tap event. This has to be the pointer's own movement,
  // specifically not `d.x`/`d.y`: those are also being driven by the
  // simulation independently of the user's input (e.g. residual motion
  // left over from another node's drag-reheat), so comparing the node's
  // position at drag-start vs drag-end could measure the simulation's
  // motion instead of the click and misfire as a drag.
  function dragStarted(event, d) {
    d.__dragStartEventX = event.x;
    d.__dragStartEventY = event.y;
    d.__dragStartPlacement = { x: d.x, y: d.y, fx: d.fx, fy: d.fy, userPinned: d.userPinned };
    d.__dragMoved = false;
    // Reheating here (on mousedown, before any movement) used to mean a
    // plain press-and-hold with the pointer never moving still kept the
    // whole simulation "hot" for as long as the button stayed down —
    // every neighboring node visibly jiggling even though nothing was
    // actually being dragged anywhere. The reheat now happens in
    // `dragged()` instead, which only fires on real pointer movement, so
    // a stationary hold does nothing and the graph only comes alive once
    // there's an actual drag to respond to.
  }
  function dragged(event, d) {
    if (!d.__dragMoved && Math.hypot(event.x - d.__dragStartEventX, event.y - d.__dragStartEventY) < 5) return;
    d.__dragMoved = true;
    // `alphaTarget` alone only *aims* the simulation at that temperature
    // — alpha itself still has to climb there tick by tick (an
    // exponential approach at the default decay rate takes roughly a
    // second to become visible), so a quick drag could release before
    // neighbors ever felt a meaningfully strong pull. Setting `.alpha()`
    // directly jumps the temperature up on the very next tick;
    // `alphaTarget` still sustains it for as long as the drag continues.
    // Cheap to call on every drag event — `restart()` is a no-op if the
    // simulation's timer is already running.
    simulation.alphaTarget(ALPHA_DRAG).alpha(Math.max(simulation.alpha(), ALPHA_DRAG)).restart();
    d.x = d.fx = event.x;
    d.y = d.fy = event.y;
    d.userPinned = true;
    ticked();
  }
  function dragEnded(event, d) {
    simulation.alphaTarget(0);
    const moved = d.__dragMoved;
    const start = d.__dragStartPlacement;
    delete d.__dragStartPlacement;
    delete d.__dragMoved;
    if (moved) {
      rememberLayout();
      return;
    }
    // A click (including a slight wobble) keeps the previous placement,
    // whether it came from the layout or an earlier deliberate drag.
    Object.assign(d, start);
    ticked();
    rememberLayout();
    // Shift-click re-anchors the graph on that entry (a real navigation —
    // pushes history, morphs onto its relations, same as clicking it in
    // the rail search while Graph mode is open) rather than the plain
    // click's link-selection, so the two gestures can't be confused for
    // each other on the same node. Only Library mode's `viewEntry` leaves
    // the graph behind entirely; nothing here should do that.
    if (event.sourceEvent?.shiftKey) {
      if (S.currentMode === "graph") viewGraph(d.entry_id);
      else viewEntry(d.entry_id);
      return;
    }
    handleNodeClick(event.sourceEvent || {}, d);
  }

  // View mode inspects; Edit mode's Select tool selects (Ctrl+click
  // adds), Connect picks two versions, and a pending "Move under…" takes
  // the clicked node as the parent.
  function handleNodeClick(source, d) {
    errorEl.hidden = true;
    if (pickParent) {
      chooseParent(pickParent, d);
      return;
    }
    if (editing && tool === "connect") {
      onNodeClick(d.entry_id);
      return;
    }
    if (editing && (source.ctrlKey || source.metaKey)) {
      if (selection.has(d.id)) selection.delete(d.id);
      else selection.add(d.id);
    } else {
      selection.clear();
      selection.add(d.id);
    }
    d3.select(nodeLayer).selectAll(".node").attr("class", nodeClass);
    if (selection.size > 1) renderSelection();
    else if (selection.size === 1) renderDetail(currentNodesById.get([...selection][0]));
    else resetSelection();
  }
  const dragBehavior = d3.drag().on("start", dragStarted).on("drag", dragged).on("end", dragEnded);

  // Restore known placements before settling only the unfamiliar nodes.
  function restoreNodePositions(nodes, layoutMode, w, h) {
    const sameLayout = layoutMode === renderedViewMode;
    const anchorId = String(currentEntryId);
    // Where each persisting node/label/edge-endpoint is sitting on screen
    // *before* this update's settle moves it — the morph transition below
    // animates from here to the freshly-computed `n.x`/`n.y`, instead of
    // the plain snap `ticked()` would otherwise produce (see `morphing`).
    // Genuinely new nodes have no entry and just appear at their final
    // spot — nothing to morph from.
    const fromPositions = new Map();
    const releaseAfterSettle = [];

    for (const n of nodes) {
      const prev = currentNodesById.get(n.id);
      if (prev) fromPositions.set(n.id, { x: prev.x, y: prev.y });
      const remembered = sameLayout && prev ? prev : layoutMemory.position(layoutMode, n.id);
      // Explicit placement on a newly dropped node takes precedence over
      // its cached location. Existing nodes stay fixed during the settle
      // so an added/removed connection only lays out unfamiliar nodes.
      const placement = n.userPinned ? n : remembered;
      n.userPinned = Boolean(placement?.userPinned);
      n.vx = n.vy = 0;
      n.fx = n.fy = null;
      if (placement) {
        n.x = n.fx = placement.x;
        n.y = n.fy = placement.y;
        if (layoutMode === "raw" && !n.userPinned) releaseAfterSettle.push(n);
      } else if (n.treeX != null) {
        n.x = n.fx = centerX + n.treeX;
        n.y = n.fy = centerY + n.treeY;
      } else if (n.id === anchorId) {
        // Seed (not pin) the anchor at the container's center so the
        // first layout starts from a sensible spot — it's still fully
        // free to move once the simulation runs.
        n.x = centerX;
        n.y = centerY;
      } else {
        n.x = hashUnit(n.id, "x") * w;
        n.y = hashUnit(n.id, "y") * h;
      }
    }

    return { fromPositions, releaseAfterSettle };
  }

  // Join a fresh projection onto the existing graph. Keep
  // known nodes and the camera in place, settling only new raw nodes.
  function update(nodes, links, layoutMode = renderedViewMode || viewMode) {
    d3.select(svg).interrupt();
    rememberLayout();
    const sameLayout = layoutMode === renderedViewMode;
    const keepCamera = sameLayout && nodes.some((n) => currentNodesById.has(n.id));
    const savedCamera = layoutMemory.camera(layoutMode, currentEntryId);
    const nodeById = new Map(nodes.map((n) => [n.id, n]));
    const rect = graphHost.getBoundingClientRect();
    const w = Math.max(rect.width, 200);
    const h = Math.max(rect.height, 200);
    svg.setAttribute("viewBox", `0 0 ${w} ${h}`);
    centerX = w / 2;
    centerY = h / 2;

    const { fromPositions, releaseAfterSettle } = restoreNodePositions(nodes, layoutMode, w, h);

    // Every projection builds fresh links with string ids.
    for (const l of links) {
      l.source = nodeById.get(l.source);
      l.target = nodeById.get(l.target);
    }

    currentNodesById = nodeById;
    currentLinks = links;
    renderedViewMode = layoutMode;
    renderedEntryId = currentEntryId;

    // Each join below is given an explicit `exit` (fade out, then
    // detach — `.remove()` chained onto a transition is d3's idiom for
    // "once this finishes", not an immediate removal) instead of the
    // default instant-`.remove()`, and entering elements start at
    // `opacity: 0` rather than their normal opacity. The fade-*in* half
    // happens later, folded into the same transition that morphs
    // position (see `morphing` below) — one transition per element
    // covers both, since a second, separate `.transition()` call on the
    // same element would just cancel the first outright (unnamed
    // transitions replace each other, they don't run concurrently).
    // Each join's return value — enter merged with update, exit excluded
    // — is kept (`nodeJoinSel`/`labelJoinSel`/`edgeJoinSel`) so that
    // later code, including the position-morph, only ever touches
    // elements that are actually staying, never ones already mid-fade-out.
    const nodeJoinSel = d3
      .select(nodeLayer)
      .selectAll(".node")
      .data(nodes, (d) => d.id)
      .join(
        (enter) => {
          const g = enter
            .append("g")
            .attr("class", nodeClass)
            .attr("data-node-id", (d) => d.id)
            .attr("opacity", 0)
            .call(dragBehavior);
          g.append(() => svgEl("circle", { r: GRAPH_NODE_RADIUS }));
          g.append(() => svgEl("circle", { class: "edition-badge", cx: 8, cy: -8, r: 4 }));
          g.on("mouseenter", (event, d) => showHoverLabel(d));
          g.on("mouseleave", hideHoverLabel);
          return g;
        },
        (update) => update,
        (exit) => exit.transition().duration(200).attr("opacity", 0).remove()
      )
      .attr("class", nodeClass);

    // A separate data join (not nested inside the node <g> above) —
    // see labelLayer's own comment for why labels need their own layer.
    const labelJoinSel = d3
      .select(labelLayer)
      .selectAll(".node-label")
      .data(nodes, (d) => d.id)
      .join(
        (enter) =>
          enter
            .append("text")
            .attr("class", "node-label")
            .attr("text-anchor", "middle")
            .attr("dy", LABEL_OFFSET_Y)
            .attr("opacity", 0),
        (update) => update,
        (exit) => exit.transition().duration(200).attr("opacity", 0).remove()
      )
      .attr("transform", labelTransform)
      .classed("detached-label", (d) => Boolean(d.detached))
      .each(function (d) {
        const text = d3.select(this);
        text.selectAll("tspan").remove();
        labelLines(d).forEach((line, i) =>
          text
            .append("tspan")
            // Only later lines set x/dy: the first keeps the text's own
            // offset below the node.
            .attr("x", i ? 0 : null)
            .attr("dy", i ? LABEL_LINE_HEIGHT : null)
            .attr("class", i ? "node-sublabel" : null)
            .text(line)
        );
      });

    const edgeJoinSel = d3
      .select(edgeLayer)
      .selectAll(".edge-item")
      .data(links, (d) => d.id)
      .join(
        (enter) => {
          const g = enter.append("g").attr("class", "edge-item").attr("opacity", 0);
          // A dedup edge's visible stroke is 1–4px (see `edgeStrokeWidth`) — far too thin to reliably click
          // or hover. The standard SVG fix: a second, wider, fully
          // transparent line stacked on the exact same path. It alone
          // receives pointer events (`.edge-hit` is `pointer-events:
          // stroke` in CSS; the visible line underneath/above it is
          // `pointer-events: none`), so every edge gets a generous hitbox
          // without changing how anything actually looks. Both lines get
          // identical coordinates every tick — see `ticked()`.
          g.append("line").attr("class", "edge-hit");
          g.append("line").attr("class", edgeClass);
          g.append("text").attr("class", "edge-label").attr("text-anchor", "middle").attr("dy", -3);
          // Click used to act immediately on a dedup edge (unlink, or
          // force-block on shift-click) — with only two outcomes that was
          // fine, but RELATE_KINDS adds a whole taxonomy of possible
          // connections, and a raw click can't safely disambiguate "unlink"
          // from "remove the cover relation" from "this is actually a
          // same_artist edge, add that too" without either guessing or
          // losing the shift-click gesture entirely. Click now always opens
          // the same detail panel a node's click does, with explicit
          // buttons for whatever's actually possible on that edge's kind —
          // see `showEdgeDetail`.
          g.on("click", (event, d) => showEdgeDetail(d));
          g.on("mouseenter", showEdgeHoverLabel)
            .on("mousemove", showEdgeHoverLabel)
            .on("mouseleave", hideHoverLabel);
          return g;
        },
        (update) => update,
        (exit) => exit.transition().duration(200).attr("opacity", 0).remove()
      );
    // Set on every update, not just on enter: a refetch can give an
    // existing edge a direction (derive) or take it away (removed).
    edgeJoinSel.select(".edge-label").text((d) => (d.edgeType === "tree" ? d.kindText || "" : ""));
    edgeJoinSel
      .select("line:nth-of-type(2)")
      .attr("class", edgeClass)
      .attr("marker-end", edgeMarker)
      .style("stroke-width", edgeStrokeWidth);
    updateHulls();

    simulation.stop();
    // Clear the old links before initializing nodes: a previous fetch's
    // endpoints may no longer be in this join.
    linkForce.links([]);
    simulation.nodes(nodes);
    linkForce.links(links);
    simulation.alpha(Math.max(simulation.alpha(), 0.4));
    // The settle runs as a fixed, synchronous number of `.tick()` calls
    // rather than letting the browser's live frame timer animate it —
    // "animate live until alpha decays past alphaMin" sounds equivalent
    // but isn't: the *number of ticks* that actually execute before that
    // point depends on however many animation frames the browser
    // delivered in that stretch of wall-clock time, which varies slightly
    // run to run. For a handful of nodes that never mattered (everything
    // converges to the same equilibrium regardless of a few ticks either
    // way), but for a few hundred mutually-repelling nodes it was enough
    // to tip the whole layout into a genuinely different stable
    // arrangement on reload — not cosmetic jitter, an actually different
    // graph shape (the same class of chaotic sensitivity Cytoscape's cose
    // layout turned out to have, just resurfacing here instead).
    // Ticking a fixed count synchronously has no such dependency: same
    // inputs, same iteration count, same output, always. Dragging restarts
    // the timer itself; keeping it stopped here also prevents an extra
    // live tick from moving the nodes we just preserved. With every node
    // pinned (song view's tree, or an edit that only took nodes away)
    // there's nothing to settle.
    if (nodes.some((n) => n.fx == null)) for (let i = 0; i < 300; i++) simulation.tick();
    for (const n of releaseAfterSettle) n.fx = n.fy = null;
    rememberLayout();
    if (!keepCamera) {
      if (savedCamera) {
        const saved = d3.zoomIdentity.translate(savedCamera.x, savedCamera.y).scale(savedCamera.k);
        d3.select(svg).call(zoomBehavior.transform, saved);
        // A camera saved under another canvas size can leave nodes
        // off-screen; keep it only when everything is still in view.
        const box = graphHost.getBoundingClientRect();
        const cover = detailPanel.parentElement === stage ? detailPanel.offsetHeight : 0;
        const inView = nodes.every((n) => {
          const [x, y] = saved.apply([n.x, n.y]);
          // The controls float over the top of the canvas in the Graph tab.
          const under = graphHost.closest("#view-graph") ? (controls.offsetHeight || 60) + 16 : 0;
          return x > 0 && y > under && x < box.width && y < box.height - cover;
        });
        if (box.width > 50 && !inView) fitToContent();
        else cameraMovedByUser = true;
      } else {
        fitToContent();
      }
    }

    // Play the visual move from each persisting element's prior spot
    // (`fromPositions`) to the position the settle above just computed,
    // fading entering ones in (opacity 0 -> 1, set on creation above) at
    // the same time — one transition per element covers both position and
    // opacity together (see the join comment above for why it can't be
    // two separate `.transition()` calls). `ticked()` is suppressed for
    // the duration (`morphing`) so the live timer's next tick event
    // doesn't snap everything straight there first. Elements with no
    // `fromPositions` entry (brand new) just get set directly to their
    // final spot — a same-to-same *position* transition (only opacity
    // actually moves), which is what a new node/edge should do anyway.
    // Exiting elements fade out entirely inside their own join's `exit`
    // callback above and never reach here — `nodeJoinSel`/`labelJoinSel`/
    // `edgeJoinSel` are enter+update only.
    morphing = true;
    const myMorphGeneration = ++morphGeneration;

    nodeJoinSel.each(function (d) {
      const from = fromPositions.get(d.id) || d;
      d3.select(this).attr("transform", `translate(${from.x},${from.y})`);
    });
    const nodeTransition = nodeJoinSel
      .transition()
      .duration(300)
      .ease(d3.easeCubicOut)
      .attr("transform", (d) => `translate(${d.x},${d.y})`)
      .attr("opacity", 1);

    labelJoinSel.each(function (d) {
      const from = fromPositions.get(d.id) || d;
      d3.select(this).attr("transform", labelTransform(from));
    });
    labelJoinSel
      .transition()
      .duration(300)
      .ease(d3.easeCubicOut)
      .attr("transform", labelTransform)
      .attr("opacity", 1);

    edgeJoinSel.each(function (d) {
      const from = edgeLineCoords(d, fromPositions.get(d.source.id) || d.source, fromPositions.get(d.target.id) || d.target);
      d3.select(this).selectAll("line").attr("x1", from.x1).attr("y1", from.y1).attr("x2", from.x2).attr("y2", from.y2);
    });
    // Opacity lives on the `.edge-item` group, position on its `<line>`
    // children — different elements, so these are two independent
    // transitions rather than a conflict.
    edgeJoinSel.transition().duration(300).ease(d3.easeCubicOut).attr("opacity", 1);
    edgeJoinSel
      .selectAll("line")
      .transition()
      .duration(300)
      .ease(d3.easeCubicOut)
      .attr("x1", (d) => edgeLineCoords(d, d.source, d.target).x1)
      .attr("y1", (d) => edgeLineCoords(d, d.source, d.target).y1)
      .attr("x2", (d) => edgeLineCoords(d, d.source, d.target).x2)
      .attr("y2", (d) => edgeLineCoords(d, d.source, d.target).y2);

    // One element's `.end()` stands in for "the morph is done" — every
    // transition above shares the same duration and started together.
    // Rejects if interrupted (e.g. a rapid second re-anchor landing new
    // transitions on the same elements) — that's fine, it just means a
    // newer morph is already driving; only clear `morphing` if this is
    // still the most recent one.
    nodeTransition
      .end()
      .catch(() => {})
      .finally(() => {
        if (myMorphGeneration !== morphGeneration) return;
        morphing = false;
        ticked();
      });
  }

  async function renderGraph() {
    const myToken = ++loadToken;
    let data;
    try {
      data = await api(`/api/entries/${currentEntryId}/relations`);
    } catch (err) {
      if (myToken !== loadToken) return;
      showError(err.message);
      return;
    }
    if (myToken !== loadToken) return;
    if (lastData?.entry_id === data.entry_id) noteDetached(lastData, data);
    lastData = data;
    buildGraph(data);
  }

  // Turns a relations response into nodes and links and joins them in.
  // Disabled rows are left out unless `showRemoved` is on or this session
  // edited the pair, and so is everything no longer connected to the
  // anchor without them. An edition row with a known direction runs
  // original → derived (`directed`).
  function buildGraph(data) {
    syncToolbar();
    const members = viewMode === "song" ? songMembers(data) : null;
    if (members) {
      buildSongGraph(data, members);
      return;
    }
    buildRawGraph(data);
  }

  const anchorOriginal = () => lastData?.nodes.find((n) => n.entry_id === currentEntryId)?.song_original ?? null;

  // The anchor's song: every track node in its edition group. Null when
  // the anchor isn't a track (song view then shows all relations).
  function songMembers(data) {
    const anchor = data.nodes.find((n) => n.entry_id === currentEntryId);
    if (!anchor || anchor.entry_type !== "track") return null;
    return data.nodes.filter((n) => n.entry_type === "track" && n.edition_group === anchor.edition_group);
  }

  // The fields every node datum carries, from a relations-response node.
  function nodeFields(n) {
    return {
      id: String(n.entry_id),
      entry_id: n.entry_id,
      title: n.title,
      entry_type: n.entry_type,
      sources: n.sources,
      artists: n.artists || [],
      release_date: n.release_date,
      duration_ms: n.duration_ms,
      identity: n.identity,
      identitySize: n.identity_size || 1,
      editionGroup: n.edition_group,
      editionSize: n.edition_size,
      defaultEdition: n.default_edition,
      foldsInto: n.folds_into,
      songOriginal: n.song_original,
      songParent: n.song_parent,
      songKind: n.song_kind,
    };
  }

  // One node per recording (its uploads collapsed unless `expanded`),
  // each version under what it was made from, else under the original
  // (the server names one for every song).
  function buildSongGraph(data, members) {
    removedToggleText.textContent = "Show removed links";
    const anchor = members.find((n) => n.entry_id === currentEntryId);
    const original = anchor.song_original;
    const identityOf = new Map(data.nodes.map((n) => [n.entry_id, n.identity ?? n.entry_id]));
    // An edition row inside one recording's uploads contradicts itself
    // (a cover of its own upload): flag that recording.
    const conflicted = new Set(
      data.edges
        .filter((e) => e.enabled && EDITION_KIND_SET.has(e.kind))
        .filter((e) => identityOf.get(e.entry_a) === identityOf.get(e.entry_b))
        .map((e) => identityOf.get(e.entry_a))
    );
    const byIdentity = new Map();
    for (const n of members) {
      if (!byIdentity.has(n.identity)) byIdentity.set(n.identity, []);
      byIdentity.get(n.identity).push(n);
    }
    const nodes = [];
    const links = [];
    for (const [identity, uploads] of byIdentity) {
      const rep = uploads.find((n) => n.entry_id === identity) || uploads[0];
      const open = expanded.has(identity) && uploads.length > 1;
      const base = {
        ...nodeFields(rep),
        id: String(identity),
        entry_id: identity,
        subtitle: rep.artists?.[0],
        sources: open ? rep.sources : uploads.flatMap((n) => n.sources || []),
        inSong: true,
        isOriginal: identity === original,
        conflict: conflicted.has(identity),
        kind: uploads.some((n) => n.entry_id === currentEntryId) && !open ? "self" : "member",
      };
      if (open && rep.entry_id === currentEntryId) base.kind = "self";
      nodes.push(base);
      if (!open) continue;
      for (const upload of uploads) {
        if (upload === rep) continue;
        nodes.push({
          ...nodeFields(upload),
          subtitle: upload.artists?.[0],
          inSong: true,
          uploadOf: identity,
          kind: upload.entry_id === currentEntryId ? "self" : "member",
        });
        links.push({
          id: `upload-${upload.entry_id}`,
          source: String(identity),
          target: String(upload.entry_id),
          edgeType: "identity",
          entry_a: identity,
          entry_b: upload.entry_id,
        });
      }
    }
    // A member's uploads collapse into its recording's node.
    const inSong = new Set(members.map((n) => n.entry_id));
    for (const [identity, ghost] of detachedHere) {
      if (byIdentity.has(identity) || inSong.has(identity)) continue; // put back since
      nodes.push({ ...ghost, id: String(identity), entry_id: identity, inSong: false, detached: true, kind: "member" });
    }
    addDropped(nodes, (id) => inSong.has(id) || nodes.some((n) => n.entry_id === id));
    for (const [identity, uploads] of byIdentity) {
      if (identity === original) continue;
      const rep = uploads.find((n) => n.entry_id === identity) || uploads[0];
      const parent = rep.song_parent ?? original;
      links.push({
        id: `tree-${identity}`,
        source: String(parent),
        target: String(identity),
        edgeType: "tree",
        kindText: songKindText(rep.song_kind),
        child: identity,
        parent,
      });
    }
    layoutSongTree(nodes, links, String(original));
    update(nodes, links, "song");
  }

  // Rings by depth around the root: the original's versions on the
  // first, versions made from those further out, spaced by leaf count so
  // a 50-version song still has room. Uploads sit beside their recording.
  function layoutSongTree(nodes, links, rootId) {
    const children = new Map();
    for (const l of links) {
      if (l.edgeType !== "tree") continue;
      if (!children.has(l.source)) children.set(l.source, []);
      children.get(l.source).push(l.target);
    }
    for (const list of children.values()) list.sort((a, b) => Number(a) - Number(b));
    const root = d3.hierarchy(rootId, (id) => children.get(id));
    const leaves = root.leaves().length;
    const radius = Math.max(130, (leaves * 74) / (2 * Math.PI));
    d3.tree()
      .size([2 * Math.PI, 1])
      .separation((a, b) => (a.parent === b.parent ? 1 : 2) / a.depth)(root);
    const byId = new Map(nodes.map((n) => [n.id, n]));
    for (const h of root.descendants()) {
      const node = byId.get(h.data);
      if (!node) continue;
      const r = h.depth === 0 ? 0 : radius + (h.depth - 1) * 120;
      node.treeX = r * Math.sin(h.x);
      node.treeY = -r * Math.cos(h.x);
    }
    const ghosts = nodes.filter((n) => n.detached);
    const outer = radius + Math.max((root.height || 1) - 1, 0) * 120 + 90;
    ghosts.forEach((n, i) => {
      const angle = (2 * Math.PI * (i + 0.5)) / Math.max(ghosts.length, 8) - Math.PI / 2;
      n.treeX = outer * Math.cos(angle);
      n.treeY = outer * Math.sin(angle);
    });
    const uploadsOf = new Map();
    for (const n of nodes) {
      if (n.uploadOf == null) continue;
      if (!uploadsOf.has(n.uploadOf)) uploadsOf.set(n.uploadOf, []);
      uploadsOf.get(n.uploadOf).push(n);
    }
    for (const [identity, uploads] of uploadsOf) {
      const owner = byId.get(String(identity));
      if (owner?.treeX == null) continue;
      uploads.forEach((n, i) => {
        const angle = (2 * Math.PI * (i + 0.5)) / uploads.length;
        n.treeX = owner.treeX + 56 * Math.cos(angle);
        n.treeY = owner.treeY + 56 * Math.sin(angle);
      });
    }
  }

  function buildRawGraph(data) {
    const removedCount = data.edges.filter((e) => !e.enabled).length;
    removedToggleText.textContent = removedCount ? `Show removed links (${removedCount})` : "Show removed links";
    const shownEdges = data.edges.filter(
      (e) => e.enabled || showRemoved || touchedPairs.has(pairKey(e.entry_a, e.entry_b))
    );
    const neighbors = new Map();
    const connect = (a, b) => {
      if (!neighbors.has(a)) neighbors.set(a, []);
      if (!neighbors.has(b)) neighbors.set(b, []);
      neighbors.get(a).push(b);
      neighbors.get(b).push(a);
    };
    for (const e of shownEdges) connect(e.entry_a, e.entry_b);
    const reachable = new Set([currentEntryId]);
    const queue = [currentEntryId];
    while (queue.length) {
      for (const next of neighbors.get(queue.pop()) || []) {
        if (!reachable.has(next)) {
          reachable.add(next);
          queue.push(next);
        }
      }
    }
    const dedupEdges = shownEdges.filter((e) => reachable.has(e.entry_a) && reachable.has(e.entry_b));
    const nodes = data.nodes
      .filter((n) => reachable.has(n.entry_id))
      .map((n) => ({
        ...nodeFields(n),
        kind: n.entry_id === currentEntryId ? "self" : "member",
      }));
    addDropped(nodes, (id) => reachable.has(id));
    const links = [];
    for (const e of dedupEdges) {
      const direction = editionDirection(e);
      links.push({
        id: `dedup-${e.entry_a}-${e.entry_b}-${e.kind}`,
        source: String(direction ? direction.original : e.entry_a),
        target: String(direction ? direction.derived : e.entry_b),
        directed: Boolean(direction),
        edgeType: "dedup",
        entry_a: e.entry_a,
        entry_b: e.entry_b,
        kind: e.kind,
        origin: e.origin,
        enabled: e.enabled,
        confidence: e.confidence,
        extra: e.extra,
        transformation: transformationOf(e.extra),
        state: dedupEdgeState(e),
      });
    }
    update(nodes, links, "raw");
  }

  // Every dedup edit (link/unlink/relate/unrelate/force-block/…) lands
  // here — refresh just the graph and the card fields that can actually
  // change as a result (title/date/stamps are a union across soft-linked
  // members, see `refreshAfterEdit`), never the whole detail view.
  //
  // `a`/`b` is the pair edited: it stays drawn even once disabled (see
  // `touchedPairs`), so the edit can be undone from the same edge.
  // Keeps an edited pair drawn in All relations even once disabled, so
  // the edit can be undone from the same edge.
  function touch(a, b) {
    touchedPairs.add(pairKey(a, b));
  }

  // The node-picking half of "create a link": first click arms `selected`
  // (and the dangling `pendingLine`, see `updatePendingLine`); a second,
  // different node hands the pair to `showCreateLinkPicker` to choose
  // *what kind* of connection it should be, rather than assuming
  // same-identity the way a bare click used to. Clicking the same node
  // again cancels. A stray click on a node while the kind picker from a
  // previous pair is still open (`pickerOpen`) abandons that pair first —
  // `resetSelection()` — and starts fresh from the node just clicked,
  // rather than leaving an orphaned picker no longer reachable from any
  // visible selection.
  function onNodeClick(id) {
    if (pickerOpen) resetSelection();
    if (selected === null) {
      selected = id;
      pendingMouseX = currentNodesById.get(String(id))?.x ?? 0;
      pendingMouseY = currentNodesById.get(String(id))?.y ?? 0;
      updatePendingLine();
    } else if (selected === id) {
      selected = null;
      updatePendingLine();
    } else {
      const a = selected;
      selected = null;
      updatePendingLine();
      showCreateLinkPicker(a, id);
    }
    // A pure selection-highlight change needs no re-fetch — the node set
    // is unchanged, only which one carries `.selected-for-link` is.
    d3.select(nodeLayer).selectAll(".node").attr("class", nodeClass);
  }

  // The kind-picking half: both endpoints are already fixed, so this is
  // just "what is this connection" — same identity, an edition (with
  // which side is the original), or another relation kind — shown in the
  // same detail panel an existing node/edge click would use. See
  // `connectionControls`.
  function showCreateLinkPicker(a, b) {
    pickerOpen = true;
    const nodeA = currentNodesById.get(String(a));
    const nodeB = currentNodesById.get(String(b));
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: "New connection" }));
    if (viewMode === "song") {
      // First click: what it was made from; second: the version.
      let [from, to] = [nodeA, nodeB];
      const line = el("p", { className: "graph-detail-type font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0" });
      const sync = () => (line.textContent = `${nodeName(to)} was made from ${nodeName(from)}`);
      sync();
      detailPanel.appendChild(line);
      const kind = kindSelect("cover");
      detailPanel.appendChild(el("div", { className: "graph-detail-fields flex flex-wrap gap-1.5" }, [kind]));
      detailPanel.appendChild(
        el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [
          button("Save", () => chooseParent({ nodes: [to], transformation: kind.value }, from)),
          button("Swap", () => {
            [from, to] = [to, from];
            sync();
          }),
          button("Same recording instead", () => {
            touch(a, b);
            identityEdit(`Link ${nodeName(nodeA)} and ${nodeName(nodeB)} as one recording`, linkCall(a, b), retractCall(a, b));
          }),
          button("Cancel", () => resetSelection()),
        ])
      );
      return;
    }
    detailPanel.appendChild(
      el("p", { className: "graph-detail-type font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0", text: `${nodeName(nodeA)} ↔ ${nodeName(nodeB)}` })
    );
    const connection = connectionControls(
      (side) => `${truncateLabel(nodeName(side === "a" ? nodeA : nodeB), 40)} (${catalogNo(side === "a" ? a : b)})`,
      { identity: true }
    );
    detailPanel.appendChild(el("div", { className: "graph-detail-fields flex flex-wrap gap-1.5" }, connection.elements));
    const [kindEl, originalEl] = connection.elements;
    const create = () => {
      touch(a, b);
      const value = kindEl.value;
      if (value === "identity") {
        identityEdit(`Link ${nodeName(nodeA)} and ${nodeName(nodeB)}`, linkCall(a, b), retractCall(a, b));
      } else if (value.startsWith("edition:")) {
        if (!originalEl.value) {
          showError("Pick which entry is the original.");
          return;
        }
        const [original, derived] = originalEl.value === "a" ? [a, b] : [b, a];
        const transformation = value.slice("edition:".length) || null;
        songEdit(`Mark ${nodeName(currentNodesById.get(String(derived)))} as ${friendlyType(transformation || "version")}`, {
          op: "derive",
          original,
          derived,
          transformation,
        });
      } else {
        songEdit(`Relate as ${friendlyType(value)}`, { op: "relate", a, b, kind: value });
      }
    };
    detailPanel.appendChild(
      el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [button("Create", create), button("Cancel", () => resetSelection())])
    );
  }

  // Buttons for whatever the server accepts on this edge's kind: the
  // identity ledger's link/unlink for
  // same_identity/variant/different_identity; remove or restore for a
  // `derived_from` row (`TOGGLE_KINDS`) or a `RELATE_KINDS` row; nothing
  // for any other kind (provider `arrangement`, pipeline-only rows).
  function edgeDetailActions(d) {
    const actions = el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" });
    const { entry_a: a, entry_b: b } = d;
    const names = `${nodeName(currentNodesById.get(String(a)))} and ${nodeName(currentNodesById.get(String(b)))}`;
    const rows = [{ a, b, kind: d.kind }];
    const toggle = (enable, label) =>
      button(label, () => {
        touch(a, b);
        songEdit(`${label}: ${names}`, { op: enable ? "enable" : "disable", rows });
      });
    if (IDENTITY_KIND_SET.has(d.kind) || d.kind === "different_identity") {
      const linked = d.state === "active";
      const blocked = d.state === "blocked";
      const identity = (label, call, inverse) =>
        button(label, () => {
          touch(a, b);
          identityEdit(`${label}: ${names}`, call, inverse);
        });
      if (!linked) {
        actions.appendChild(
          identity(
            blocked ? "Link anyway (same identity)" : "Link (same identity)",
            linkCall(a, b),
            blocked ? unlinkCall(a, b) : retractCall(a, b)
          )
        );
      }
      // Unlink keeps them apart for good; on a suggestion it says so up front.
      if (!blocked) {
        actions.appendChild(identity(linked ? "Unlink" : "Keep apart", unlinkCall(a, b), linked ? linkCall(a, b) : retractCall(a, b)));
      }
    } else if (d.kind === "different_song") {
      actions.appendChild(d.enabled ? toggle(false, "Lift block") : toggle(true, "Restore block"));
    } else if (TOGGLE_RELATION_KIND_SET.has(d.kind) || RELATE_KIND_SET.has(d.kind)) {
      actions.appendChild(d.enabled ? toggle(false, "Remove relation") : toggle(true, "Restore relation"));
    }
    return actions;
  }

  function isEditableKind(kind) {
    return (
      kind === "different_song" ||
      IDENTITY_KIND_SET.has(kind) ||
      kind === "different_identity" ||
      TOGGLE_RELATION_KIND_SET.has(kind) ||
      RELATE_KIND_SET.has(kind)
    );
  }

  // Tags the pair with an additional non-edition relation (medley,
  // same_artist, ...) on top of whatever it already has. Edition kinds
  // live in `editionEditor`, which records a direction.
  function otherRelationPicker(entryA, entryB) {
    if (!OTHER_RELATE_KINDS.length) return null;
    const select = el(
      "select",
      { className: "graph-detail-relate-select [.graph-detail-edition_&:first-child]:basis-[100%] [.graph-detail-edition_&:first-child]:min-h-8 [.graph-detail-fields_&]:min-w-[180px] [.graph-detail-fields_&]:min-h-7 flex-1", "aria-label": "Other relation" },
      OTHER_RELATE_KINDS.map((kind) => el("option", { value: kind, text: friendlyType(kind) }))
    );
    return el("div", { className: "graph-detail-relate flex gap-1.5 mt-2.5 pt-2.5 border-t border-t-base-300 [.graph-detail-edition_&]:flex-wrap [.graph-detail-edition_&]:mt-1 [.graph-detail-edition_&]:pt-0 [.graph-detail-edition_&]:border-t-0" }, [
      select,
      el("button", {
        className: "btn btn-sm",
        type: "button",
        text: "Add relation",
        onclick: () => {
          touch(entryA, entryB);
          songEdit(`Relate as ${friendlyType(select.value)}`, { op: "relate", a: entryA, b: entryB, kind: select.value });
        },
      }),
    ]);
  }

  // Rewrites an edition edge as "the other side is a <kind> of <original>"
  // through `/api/relations/derive`, the now-playing drawer's fix for any
  // pair. Saving replaces the pair's `derived_from` row (manual, full
  // confidence) and tombstones its other non-provider edition rows, so
  // it also turns a mislabeled `cover` guess into the right kind.
  // Provider rows (MusicBrainz covers, remixes) aren't offered: derive
  // leaves those as they are.
  function editionEditor(d) {
    const extra = d.extra && typeof d.extra === "object" ? d.extra : {};
    const known = TRANSFORMATIONS.flatMap(([, opts]) => opts.map(([v]) => v));
    const marker = [extra.transformation].flat()[0];
    const currentKind = known.includes(marker) ? marker : known.includes(d.kind) ? d.kind : "";
    const kind = el(
      "select",
      { className: "graph-detail-relate-select [.graph-detail-edition_&:first-child]:basis-[100%] [.graph-detail-edition_&:first-child]:min-h-8 [.graph-detail-fields_&]:min-w-[180px] [.graph-detail-fields_&]:min-h-7 flex-1", "aria-label": "Edition kind" },
      TRANSFORMATIONS.map(([group, opts]) =>
        el(
          "optgroup",
          { label: group },
          opts.map(([v, label]) => el("option", { value: v, text: label, selected: v === currentKind }))
        )
      )
    );
    // Which side is the original, when the row records it; otherwise
    // the user has to say, rather than the editor guessing a direction.
    const sourceId = [d.entry_a, d.entry_b].includes(extra.source_entry) ? extra.source_entry : null;
    const nameOf = (id) => `${endpointLabel(currentNodesById.get(String(id)))} (${catalogNo(id)})`;
    const original = el("select", { className: "graph-detail-relate-select [.graph-detail-edition_&:first-child]:basis-[100%] [.graph-detail-edition_&:first-child]:min-h-8 [.graph-detail-fields_&]:min-w-[180px] [.graph-detail-fields_&]:min-h-7 flex-1", "aria-label": "Original" }, [
      sourceId == null ? el("option", { value: "", text: "Which is the original?", selected: true, disabled: true }) : null,
      ...[d.entry_a, d.entry_b].map((id) =>
        el("option", { value: String(id), text: `${nameOf(id)} is the original`, selected: id === sourceId })
      ),
    ]);
    const save = () => {
      const from = Number(original.value);
      if (!from) {
        showError("Pick which entry is the original.");
        return;
      }
      const derived = from === d.entry_a ? d.entry_b : d.entry_a;
      touch(d.entry_a, d.entry_b);
      songEdit(`Mark ${nodeName(currentNodesById.get(String(derived)))} as ${friendlyType(kind.value || "version")}`, {
        op: "derive",
        original: from,
        derived,
        transformation: kind.value || null,
      });
    };
    return el("div", { className: "graph-detail-edition mt-2.5 pt-2.5 border-t border-t-base-300" }, [
      el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: d.enabled ? "Edit as an edition:" : "Accept as an edition:" }),
      el("div", { className: "graph-detail-relate flex gap-1.5 mt-2.5 pt-2.5 border-t border-t-base-300 [.graph-detail-edition_&]:flex-wrap [.graph-detail-edition_&]:mt-1 [.graph-detail-edition_&]:pt-0 [.graph-detail-edition_&]:border-t-0" }, [
        original,
        kind,
        el("button", { className: "btn btn-sm", type: "button", text: "Save", onclick: save }),
      ]),
    ]);
  }

  function endpointLabel(node) {
    return node ? node.title || catalogNo(node.entry_id) : "?";
  }

  function showEdgeDetail(d) {
    detailPanel.innerHTML = "";
    errorEl.hidden = true;
    if (d.edgeType === "tree") {
      const child = d.target;
      const kindText = d.kindText || "version";
      detailPanel.appendChild(
        el("p", {
          className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0",
          text: `${capitalize(kindText)} of ${nodeName(d.source)}`,
        })
      );
      detailPanel.appendChild(el("p", { className: "graph-detail-type font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0", text: `${nodeName(child)} · ${nodeMeta(child)}` }));
      if (!editing) {
        detailPanel.appendChild(el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: "Switch to Edit to change it." }));
        return;
      }
      detailPanel.appendChild(songActions([child]));
      return;
    }
    if (d.edgeType === "identity") {
      detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: "Same recording" }));
      detailPanel.appendChild(
        el("p", { className: "graph-detail-type font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0", text: `${nodeName(d.target)} is another upload of ${nodeName(d.source)}` })
      );
      if (editing) {
        detailPanel.appendChild(
          el("div", { className: "graph-detail-actions flex flex-wrap gap-1.5 mt-2" }, [button("Separate this upload", () => separateUpload(d.target.entry_id))])
        );
      }
      return;
    }
    detailPanel.appendChild(el("p", { className: "graph-detail-title text-[14px] mt-0 mr-0 mb-1 ml-0", text: edgeKindLabel(d) }));
    // `d.source` is the original for a directed edge (see `buildGraph`).
    const ends = d.directed
      ? `${endpointLabel(d.source)} (original) → ${endpointLabel(d.target)}`
      : `${endpointLabel(d.source)} ↔ ${endpointLabel(d.target)}`;
    const bits = [ends, EDITION_KIND_SET.has(d.kind) && !d.directed ? "original unknown" : null];
    if (d.transformation) bits.push(friendlyType(d.kind));
    bits.push(d.origin, EDGE_STATE_LABEL[d.state]);
    if (typeof d.confidence === "number") bits.push(`${Math.round(d.confidence * 100)}% confidence`);
    detailPanel.appendChild(el("p", { className: "graph-detail-type font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0", text: bits.filter(Boolean).join(" · ") }));
    // `extra` (entry_relation.extra) carries the RELATE reason and the
    // script's metadata map. `reason` goes first; the direction and
    // transformation fields are already in the lines above.
    if (d.extra && typeof d.extra === "object") {
      const { reason, source_entry, derived_entry, transformation, ...rest } = d.extra;
      const lines = [];
      if (reason) lines.push(reason);
      for (const [k, v] of Object.entries(rest)) lines.push(`${friendlyType(k)}: ${v}`);
      for (const line of lines) {
        detailPanel.appendChild(el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: line }));
      }
    }
    if (!isEditableKind(d.kind)) {
      detailPanel.appendChild(
        el("p", {
          className: "graph-detail-empty text-base-content/48 text-[12px] m-0",
          text:
            d.origin === "provider"
              ? "Asserted by a provider (e.g. MusicBrainz) — not editable here."
              : "Asserted by the dedup pipeline — not editable here.",
        })
      );
    }
    if (!editing) {
      if (isEditableKind(d.kind)) {
        detailPanel.appendChild(el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: "Switch to Edit to change it." }));
      }
      return;
    }
    detailPanel.appendChild(edgeDetailActions(d));
    if (EDITION_KIND_SET.has(d.kind) && d.origin !== "provider") {
      detailPanel.appendChild(editionEditor(d));
    }
    const other = otherRelationPicker(d.entry_a, d.entry_b);
    if (other) detailPanel.appendChild(other);
  }

  // Unlinks every `same_identity` row on `entryId`, so that upload stands
  // as its own recording; undo links them again.
  function separateUpload(entryId) {
    const rows = (lastData?.edges || []).filter(
      (e) => e.enabled && IDENTITY_KIND_SET.has(e.kind) && (e.entry_a === entryId || e.entry_b === entryId)
    );
    if (!rows.length) {
      showError("No direct link on this upload: it's joined through another one. Use All relations to unlink it there.");
      return;
    }
    identityEditMany(
      `Separate ${catalogNo(entryId)} from its recording`,
      rows.map((r) => unlinkCall(r.entry_a, r.entry_b)),
      rows.map((r) => linkCall(r.entry_a, r.entry_b))
    );
  }
  async function identityEditMany(label, calls, inverse) {
    errorEl.hidden = true;
    try {
      for (const call of calls) await postJson(call.path, call.body);
    } catch (err) {
      showError(err.message);
      refreshAfterEdit(currentEntryId);
      return;
    }
    record({ label, calls, inverse });
    flash(label);
    refreshAfterEdit(currentEntryId);
  }

  // ---- the Cut tool: drag a stroke across lines to cut them ----
  let cutting = null;
  function drawCut() {
    cutPath.setAttribute("points", (cutting || []).map((p) => p.join(",")).join(" "));
    cutPath.classList.toggle("visible", Boolean(cutting));
  }
  svg.addEventListener("pointerdown", (event) => {
    if (!(editing && tool === "cut") || event.button !== 0 || event.target.closest(".node")) return;
    cutting = [d3.pointer(event, viewport)];
    svg.setPointerCapture(event.pointerId);
    drawCut();
  });
  svg.addEventListener("pointermove", (event) => {
    if (!cutting) return;
    cutting.push(d3.pointer(event, viewport));
    drawCut();
  });
  svg.addEventListener("pointerup", () => {
    if (!cutting) return;
    const stroke = cutting;
    cutting = null;
    drawCut();
    if (stroke.length > 1) cutEdges(edgesCrossing(stroke));
  });
  function edgesCrossing(stroke) {
    return currentLinks.filter((l) => strokeCrosses(stroke, l));
  }
  function cutEdges(edges) {
    if (!edges.length) {
      flash("The stroke didn't cross any line.");
      return;
    }
    const identityRows = [];
    // `viewMode` is the toggle; what's drawn is raw whenever the entry has no song.
    if (renderedViewMode === "song") {
      const children = [...new Set(edges.filter((e) => e.edgeType === "tree").map((e) => e.child))];
      if (children.length) {
        detachNodes(children.map((id) => currentNodesById.get(String(id))).filter(Boolean));
      }
      for (const e of edges.filter((e) => e.edgeType === "identity")) separateUpload(e.target.entry_id);
      if (!children.length && !edges.some((e) => e.edgeType === "identity")) flash("Nothing editable on those lines.");
      return;
    }
    const rows = [];
    for (const e of edges) {
      if (e.edgeType !== "dedup" || !e.enabled) continue;
      touch(e.entry_a, e.entry_b);
      if (IDENTITY_KIND_SET.has(e.kind)) identityRows.push(e);
      else if (e.kind !== "different_identity") rows.push({ a: e.entry_a, b: e.entry_b, kind: e.kind });
    }
    if (rows.length) songEdit(`Cut ${rows.length} relation${rows.length > 1 ? "s" : ""}`, { op: "disable", rows });
    if (identityRows.length) {
      identityEditMany(
        `Unlink ${identityRows.length} identity link${identityRows.length > 1 ? "s" : ""}`,
        identityRows.map((e) => unlinkCall(e.entry_a, e.entry_b)),
        identityRows.map((e) => linkCall(e.entry_a, e.entry_b))
      );
    }
    if (!rows.length && !identityRows.length) flash("Nothing editable on those lines.");
  }

  graphHost.addEventListener("dragover", (e) => {
    e.preventDefault();
    e.dataTransfer.dropEffect = "copy";
    graphHost.classList.add("drag-over");
  });
  graphHost.addEventListener("dragleave", () => graphHost.classList.remove("drag-over"));
  // Puts an entry on the graph as a loose node: dropped there from a search
  // list (`at`, in graph coordinates) or added from the "Add to graph"
  // panel (no point: it appears beside the anchor).
  async function addNodeById(droppedId, at = null) {
    if (!lastData || !Number.isInteger(droppedId) || currentNodesById.has(String(droppedId))) return;
    let dropped;
    try {
      dropped = await api(`/api/entries/${droppedId}`);
    } catch (err) {
      showError(err.message);
      return;
    }
    const ownMember = (dropped.members || []).find((m) => m.entry_id === dropped.entry_id);
    const anchor = currentNodesById.get(String(currentEntryId));
    const base = anchor && Number.isFinite(anchor.x) ? [anchor.x, anchor.y] : [GRAPH_CANVAS_WIDTH / 2, GRAPH_CANVAS_HEIGHT / 2];
    const [x, y] = at || [base[0] + (Math.random() - 0.5) * 260, base[1] + 90 + Math.random() * 70];
    const fields = {
      id: String(dropped.entry_id),
      entry_id: dropped.entry_id,
      // This node's own title, not the soft-dedup-merged `dropped.title`
      // — see the same fix in the relations graph's node builder.
      title: ownMember?.title,
      entry_type: dropped.entry_type,
      sources: ownMember?.sources || [],
      kind: "member",
      inSong: false,
      // No other versions: attaching it can't split anything.
      alone: (dropped.editions || []).length <= 1,
    };
    // Pinned where it was put for this build only; later builds
    // keep wherever it's been dragged since.
    droppedHere.set(fields.id, { ...fields, x, y, userPinned: true });
    buildGraph(lastData);
    droppedHere.set(fields.id, fields);
    selection.clear();
    selection.add(fields.id);
    d3.select(nodeLayer).selectAll(".node").attr("class", nodeClass);
    renderDetail(currentNodesById.get(fields.id));
  }

  graphHost.addEventListener("drop", (e) => {
    e.preventDefault();
    graphHost.classList.remove("drag-over");
    addNodeById(Number(e.dataTransfer.getData("text/plain")), d3.pointer(e, viewport));
  });

  // "Add to graph": search the library here and drag a result onto the
  // graph, or click it to drop it in beside the anchor.
  const addBtn = iconBtn("Add to graph…", "plus");
  const addPanel = el("div", { className: "graph-add relative z-30 my-2.5 mx-0 p-3 border border-base-300 rounded-box bg-base-200 [&_input]:w-full", hidden: true });
  const addInput = el("input", { type: "search", placeholder: "Search the library to add an entry", "aria-label": "Search the library to add an entry", autocomplete: "off" });
  const addStatus = el("p", { className: "graph-add-status mt-2 mr-0.5 mb-0 ml-0.5 text-base-content/68", hidden: true });
  const addList = el("ul", { className: "menu results graph-add-results", role: "listbox" });
  addPanel.append(addInput, addStatus, addList);
  let addToken = 0;
  let addTimer;
  addInput.addEventListener("input", () => {
    clearTimeout(addTimer);
    addTimer = setTimeout(async () => {
      const q = addInput.value.trim();
      const mine = ++addToken;
      addList.innerHTML = "";
      addStatus.hidden = true;
      if (!q) return;
      try {
        const data = await api(`/api/library/search?q=${encodeURIComponent(q)}`);
        if (mine !== addToken) return;
        if (!data.results.length) {
          addStatus.textContent = `No matches for "${q}".`;
          addStatus.hidden = false;
          return;
        }
        renderSearchResults(data, addList, (id) => addNodeById(Number(id)));
      } catch (err) {
        if (mine === addToken) showError(err.message);
      }
    }, 200);
  });
  addBtn.addEventListener("click", () => {
    addPanel.hidden = !addPanel.hidden;
    addBtn.setAttribute("aria-pressed", String(!addPanel.hidden));
    if (!addPanel.hidden) addInput.focus();
  });
  toolbar.appendChild(addBtn);
  controls.appendChild(addPanel);

  const mergeBtn = iconBtn("Merge with…", "merge");
  const pickerHost = el("div", { className: "merge-picker mt-2.5 border border-base-300 bg-base-200 p-2.5", hidden: true });
  mergeBtn.addEventListener("click", () => {
    pickerHost.hidden = !pickerHost.hidden;
    if (!pickerHost.hidden) {
      mountMergePicker(pickerHost, currentEntryId, currentEntryType, new Set(currentSoftLinkedIds), showError);
    }
  });
  toolbar.appendChild(mergeBtn);
  controls.appendChild(pickerHost);

  const relateBtn = iconBtn("Relate as…", "relate");
  const relatePickerHost = el("div", { className: "merge-picker mt-2.5 border border-base-300 bg-base-200 p-2.5", hidden: true });
  relateBtn.addEventListener("click", () => {
    relatePickerHost.hidden = !relatePickerHost.hidden;
    if (!relatePickerHost.hidden) {
      mountRelatePicker(relatePickerHost, currentEntryId, currentEntryType, showError);
    }
  });
  toolbar.appendChild(relateBtn);
  controls.appendChild(relatePickerHost);

  section.appendChild(errorEl);
  section.appendChild(stage);

  // Back to the placeholder state and a clean selection — used when
  // switching to a different anchor entry, after an edit settles, and to
  // cancel an in-progress create-a-link gesture (a background click, its
  // own node clicked a second time, or the kind picker's Cancel button),
  // so a stale "click a node for details" panel never lingers on a
  // node/edge that edit may have just removed, and a half-finished link
  // never survives a navigation or an unrelated click.
  function resetSelection() {
    selected = null;
    pickerOpen = false;
    pickParent = null;
    selection.clear();
    cutting = null;
    drawCut();
    syncToolbar();
    updatePendingLine();
    d3.select(nodeLayer).selectAll(".node").attr("class", nodeClass);
    detailPanel.innerHTML = "";
    detailPanel.appendChild(el("p", { className: "graph-detail-empty text-base-content/48 text-[12px] m-0", text: "Click a version for its details." }));
    errorEl.hidden = true;
  }

  // Called by `viewGraph` on every Graph-mode navigation, including to the
  // entry already showing (e.g. the initial mount) — re-anchors the graph
  // on `entryId` and re-fetches/re-joins onto the live node/link data,
  // which is what produces the morph described above.
  function load(entryId, entryType, softLinkedIds) {
    if (entryId !== currentEntryId) {
      touchedPairs.clear();
      detachedHere.clear();
      droppedHere.clear();
    }
    currentEntryId = entryId;
    currentEntryType = entryType;
    currentSoftLinkedIds = softLinkedIds || [];
    resetSelection();
    renderGraph();
  }

  // Called after a dedup edit on the entry already showing — same
  // re-fetch/re-join as `load()`, just without touching which entry is
  // anchored.
  function refresh() {
    if (currentEntryId === null) return;
    resetSelection();
    renderGraph();
  }

  return { section, load, refresh };
}

// Built once for the app's lifetime and mounted permanently in `#view-graph`
// (see `setMode`'s sibling-view comment above) — Graph mode is now its own
// screen, so nothing ever wholesale-replaces the container it lives in the
// way `viewEntry`/`renderError`/`showInvite` used to when the graph was
// nested inside the entry-detail card. No parking spot needed anymore.
export const graphEditor = createGraphEditor();

export const graphEmptyEl = el("div", { className: "graph-empty max-w-[520px] mt-[12vh] mr-auto mb-0 ml-auto py-0 px-4 text-center text-base-content/68" }, [
  el("p", { className: "lede", text: "Nothing to show yet." }),
  el("p", { className: "sub", text: "Search your library, then open an entry's Graph tab to inspect an entry's relations." }),
]);

// Graph mode's own router entry point (mirrors `viewEntry` for Library
// mode) — anchors the persistent graph editor on `entryId` and shows it
// full-screen instead of inside a card.
export async function viewGraph(entryId, opts = {}) {
  S.graphActiveId = entryId;
  S.activeId = entryId;
  for (const btn of resultsEl.querySelectorAll(".result")) {
    btn.setAttribute("aria-selected", String(btn.dataset.entryId === String(entryId)));
  }
  let entry;
  try {
    entry = await api(`/api/entries/${entryId}`);
  } catch (err) {
    if (S.graphActiveId !== entryId) return;
    graphEditor.section.hidden = true;
    graphEmptyEl.hidden = false;
    graphEmptyEl.innerHTML = "";
    graphEmptyEl.appendChild(el("p", { className: "lede", text: "Something went wrong." }));
    graphEmptyEl.appendChild(el("p", { className: "sub", text: err.message }));
    setMode("graph");
    return;
  }
  if (S.graphActiveId !== entryId) return;
  const url = `/entry/${entryId}/graph`;
  if (opts.push !== false && location.pathname !== url) {
    history.pushState({ graphEntryId: entryId }, "", url);
  } else {
    history.replaceState({ graphEntryId: entryId }, "", url);
  }
  graphEmptyEl.hidden = true;
  graphEditor.section.hidden = false;
  graphEditor.load(entryId, entry.entry_type, entry.soft_linked_ids || []);
  setMode("graph");
}
