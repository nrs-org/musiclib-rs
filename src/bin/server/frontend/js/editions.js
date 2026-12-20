// @ts-check
import { catalogNo, friendlyDate, friendlyType } from "./api.js";
import { PLATFORM_COLOR, providerLabel } from "./consts.js";
import { viewEntry } from "./entry-view.js";
import { el } from "./util.js";

// What kind of edition `ed` is: the `derived_from` edge's transformation
// (cover, instrumental, ...), else the relation kind itself — the importer
// files a cover either way (`kind: "cover"`, or `derived_from` with
// `transformation: "cover"`), and both must read and group the same.
// `transformation` may carry extra `key:value` markers after the kind.
// An edition related only transitively (through a third one) has neither.
export function editionKind(ed) {
  if (ed.is_default) return "original";
  const marker = (ed.transformation || "").split(/\s+/).find((t) => t && !t.includes(":"));
  if (marker) return marker;
  if (ed.kind && ed.kind !== "derived_from") return ed.kind;
  return "version";
}

export const EDITION_GROUP_LABEL = {
  original: "Original",
  cover: "Covers",
  remix: "Remixes",
  arrangement: "Arrangements",
  live: "Live",
  edit: "Edits",
  medley: "Medleys",
  alt_version: "Alternate versions",
  instrumental: "Instrumentals",
  short_ver: "Short versions",
  tv_size: "TV size",
  game_ver: "Game versions",
  version: "Other versions",
};

// Groups with more rows than this show only the first few (and the
// current edition) behind a "show all".
export const EDITION_GROUP_PREVIEW = 5;

// The dock's compact edition strip (`EntrySummary.editions`, see
// `musicdb::EDITION_KINDS`) for the playing track, or empty/hidden for a
// solo entry. Each pill names its performer, so a strip of covers isn't
// just "cover" over and over.
//
// With `prefs` (`{ editing, setWeight, toggle }`), each pill also carries
// its preference weight (`preferPill`) and the strip ends in the ★ toggle.
// Hover notes for the dock's editions that have nothing to play
// (`EditionRef::playability`).
export const PLAYABILITY_NOTE = {
  unlinked: "No playable source yet",
  unavailable: "Only a local file — nothing to play",
};

export function editionArtistLine(ed) {
  return ed?.artist_credit ?? (ed?.artists || []).join(", ");
}

export function fillEditions(host, editionsList, onPick = (ed) => viewEntry(ed.entry_id), prefs = null) {
  host.innerHTML = "";
  const list = editionsList || [];
  host.hidden = list.length <= 1;
  for (const ed of list) {
    const artist = editionArtistLine(ed);
    const who = artist ? ` · ${artist}` : "";
    const label = friendlyType(editionKind(ed)) + who;
    if (prefs) {
      const playability = ed.is_current ? null : ed.playability;
      const note = PLAYABILITY_NOTE[playability];
      host.appendChild(
        preferPill({
          className: "btn btn-sm edition-btn",
          label,
          title: [ed.title, note].filter(Boolean).join(" — ") || null,
          current: !!ed.is_current,
          playability: note ? playability : null,
          weight: ed.preferred_weight || 0,
          editing: prefs.editing,
          onPick: ed.is_current || playability === "unavailable" ? null : () => onPick(ed),
          setWeight: (w) => prefs.setWeight(ed, w),
        })
      );
      continue;
    }
    host.appendChild(
      el("button", {
        className: "btn btn-sm edition-btn",
        type: "button",
        "aria-current": String(!!ed.is_current),
        disabled: ed.is_current,
        text: label,
        title: ed.title || null,
        onclick: ed.is_current ? null : () => onPick(ed),
      })
    );
  }
  if (prefs && list.length > 1) host.appendChild(preferToggle(prefs.editing, prefs.toggle));
}

// Preference weights cap (`preferences::MAX_WEIGHT`).
export const MAX_PREFER_WEIGHT = 99;

// One option (an edition, a source) of the dock's strips with its
// preference weight: a ★ marks a preferred one (with its weight when
// above 1) and picking it does what the strip does. While editing, the
// name toggles it preferred and −/+ set its weight instead. Whatever is
// preferred plays when the track comes up; several take turns at random,
// in proportion to their weights (`preferences::resolve`).
export function preferPill({ className, label, title, current, playability = null, weight, editing, onPick, setWeight }) {
  const star = weight > 0 ? el("span", { className: "prefer-star text-primary mr-1.5 leading-none", text: weight > 1 ? `★${weight}` : "★" }) : null;
  if (!editing) {
    return el(
      "button",
      {
        className,
        type: "button",
        // Editions mark the playing one as current, sources as pressed
        // (see their strips' styles).
        [className.endsWith("edition-btn") ? "aria-current" : "aria-pressed"]: String(current),
        disabled: !onPick,
        "data-playability": playability,
        title: title || null,
        onclick: onPick,
      },
      [el("span", { className: "inline-flex items-center" }, [star, label instanceof Node ? label : el("span", { text: label })])]
    );
  }
  const step = (delta) => setWeight(Math.max(0, Math.min(MAX_PREFER_WEIGHT, weight + delta)));
  return el("span", { className: "prefer-edit inline-flex items-stretch border border-base-300 bg-base-100 font-sans text-[11px] [&.is-preferred]:border-primary [&_button]:border-0 [&_button]:bg-transparent [&_button]:text-base-content/68 [&_button]:[font:inherit] [&_button]:py-1 [&_button]:px-2 [&_button]:cursor-pointer" + (weight > 0 ? " is-preferred" : "") }, [
    el(
      "button",
      {
        className: "prefer-name [.prefer-edit.is-preferred_&]:text-(color:--brass-ink)",
        type: "button",
        "aria-pressed": String(weight > 0),
        title: weight > 0 ? "Stop preferring" : "Prefer",
        onclick: () => setWeight(weight > 0 ? 0 : 1),
      },
      [el("span", { className: "inline-flex items-center" }, [star, label instanceof Node ? label : el("span", { text: label })])]
    ),
    el("button", {
      className: "btn btn-xs btn-square btn-ghost prefer-step [.player-dock-switch_.prefer-edit_&]:py-1 [.player-dock-switch_.prefer-edit_&]:px-[7px] [.player-dock-switch_.prefer-edit_&]:border-l [.player-dock-switch_.prefer-edit_&]:border-l-base-300 [.prefer-edit_&]:py-1 [.prefer-edit_&]:px-[7px] [.prefer-edit_&]:border-l [.prefer-edit_&]:border-l-base-300 [.prefer-edit_&:disabled]:opacity-35 [.prefer-edit_&:disabled]:cursor-default",
      type: "button",
      text: "−",
      "aria-label": "Lower weight",
      disabled: weight === 0,
      onclick: () => step(-1),
    }),
    el("span", { className: "prefer-weight min-w-[2.2ch] py-1 px-0.5 text-center border-l border-l-base-300 text-base-content", text: String(weight), title: "Weight" }),
    el("button", {
      className: "btn btn-xs btn-square btn-ghost prefer-step [.player-dock-switch_.prefer-edit_&]:py-1 [.player-dock-switch_.prefer-edit_&]:px-[7px] [.player-dock-switch_.prefer-edit_&]:border-l [.player-dock-switch_.prefer-edit_&]:border-l-base-300 [.prefer-edit_&]:py-1 [.prefer-edit_&]:px-[7px] [.prefer-edit_&]:border-l [.prefer-edit_&]:border-l-base-300 [.prefer-edit_&:disabled]:opacity-35 [.prefer-edit_&:disabled]:cursor-default",
      type: "button",
      text: "+",
      "aria-label": "Raise weight",
      disabled: weight >= MAX_PREFER_WEIGHT,
      onclick: () => step(1),
    }),
  ]);
}

export function preferToggle(editing, toggle) {
  return el("button", {
    className: "btn btn-xs prefer-toggle [.player-dock-switch_.find-btn+&]:ml-0 [.player-dock-switch_&]:ml-auto [.player-dock-switch_&]:border [.player-dock-switch_&]:border-dashed [.player-dock-switch_&]:border-base-300 [.player-dock-switch_&]:bg-transparent [.player-dock-switch_&]:text-base-content/68 [.player-dock-switch_&]:font-sans [.player-dock-switch_&]:text-[11px] [.player-dock-switch_&]:py-1 [.player-dock-switch_&]:px-2.5 [.player-dock-switch_&]:cursor-pointer [.player-dock-editions_&]:ml-auto [.player-dock-editions_&]:border [.player-dock-editions_&]:border-dashed [.player-dock-editions_&]:border-base-300 [.player-dock-editions_&]:bg-transparent [.player-dock-editions_&]:text-base-content/68 [.player-dock-editions_&]:font-sans [.player-dock-editions_&]:text-[11px] [.player-dock-editions_&]:py-1 [.player-dock-editions_&]:px-2.5 [.player-dock-editions_&]:cursor-pointer [.player-dock-switch_&[aria-pressed=true]]:border-solid [.player-dock-switch_&[aria-pressed=true]]:border-primary [.player-dock-switch_&[aria-pressed=true]]:text-(color:--brass-ink) [.player-dock-editions_&[aria-pressed=true]]:border-solid [.player-dock-editions_&[aria-pressed=true]]:border-primary [.player-dock-editions_&[aria-pressed=true]]:text-(color:--brass-ink)",
    type: "button",
    "aria-pressed": String(editing),
    text: editing ? "Done" : "★ Prefer",
    title: editing
      ? null
      : "Choose what plays when this track comes up. Several preferred ones take turns at random, by weight.",
    onclick: toggle,
  });
}

// The entry page's edition list: editions grouped by kind (in the
// server's order — original, full versions, then degenerate ones), each
// group by release date, each row led by who performs it. Shared by
// `viewEntry` and `refreshAfterEdit` (a relate/unrelate edit can change
// the edition set without a full card reload).
export function fillEditionList(host, editionsList) {
  host.replaceChildren();
  const list = editionsList || [];
  host.hidden = list.length <= 1;
  if (list.length <= 1) return;
  host.appendChild(el("h2", { className: "section-label font-sans text-[11px] font-medium tracking-[0] normal-case text-base-content/48 mt-0 mr-0 mb-1.5 ml-0 pb-1 border-b border-b-base-300 [.artist-section_&]:flex [.artist-section_&]:justify-between [.artist-section_&]:items-baseline [.artist-section_&]:gap-3", text: `Editions · ${list.length}` }));

  const original = list.find((ed) => ed.is_default);
  const originalTitle = (original?.title || "").trim().toLowerCase();
  // Performers only tell editions apart when they differ — the same
  // artist's remix and instrumental read better by title.
  const originalArtists = editionArtistLine(original);
  const showArtists = list.some((ed) => editionArtistLine(ed) !== originalArtists);
  const groups = new Map();
  for (const ed of list) {
    const kind = editionKind(ed);
    if (!groups.has(kind)) groups.set(kind, []);
    groups.get(kind).push(ed);
  }
  for (const [kind, eds] of groups) {
    eds.sort(
      (a, b) =>
        (a.release_date || "￿").localeCompare(b.release_date || "￿") || a.entry_id - b.entry_id
    );
    const rows = el("ul", { className: "edition-rows list-none m-0 p-0 [&_li[hidden]]:hidden" });
    const collapse = eds.length > EDITION_GROUP_PREVIEW + 1;
    const hiddenRows = [];
    eds.forEach((ed, i) => {
      const row = editionRow(ed, originalTitle, showArtists);
      if (collapse && i >= EDITION_GROUP_PREVIEW && !ed.is_current) {
        row.hidden = true;
        hiddenRows.push(row);
      }
      rows.appendChild(row);
    });
    const group = el("div", { className: "edition-group [.edition-group+&]:mt-2.5" }, [
      el("h3", { className: "edition-group-label flex gap-1.5 items-baseline font-sans text-[11px] font-medium text-base-content/68 mt-2 mr-0 mb-0.5 ml-0" }, [
        el("span", { text: EDITION_GROUP_LABEL[kind] || friendlyType(kind) }),
        eds.length > 1 ? el("span", { className: "edition-group-count text-base-content/48", text: String(eds.length) }) : null,
      ]),
      rows,
    ]);
    if (hiddenRows.length) {
      const more = el("button", {
        className: "edition-more bg-none border-0 py-1 px-2 font-sans text-[11px] text-base-content/68 cursor-pointer focus-visible:text-base-content focus-visible:underline hover:text-base-content hover:underline",
        type: "button",
        text: `Show ${hiddenRows.length} more`,
        onclick: () => {
          for (const row of hiddenRows) row.hidden = false;
          more.remove();
        },
      });
      group.appendChild(more);
    }
    host.appendChild(group);
  }
}

// One edition row: its performers (the thing that tells covers apart)
// when `showArtists`, its own title when that says more than the
// original's, the platforms it plays on, and its date.
export function editionRow(ed, originalTitle, showArtists) {
  const who = showArtists ? editionArtistLine(ed) || null : null;
  const title = ed.title || "(untitled)";
  const titleSaysMore = title.trim().toLowerCase() !== originalTitle;
  const dots = el("span", { className: "edition-dots flex gap-1 flex-none" });
  for (const kind of ed.source_kinds || []) {
    if (!PLATFORM_COLOR[kind]) continue;
    const dot = el("span", { className: "dot [.rail-foot-label_&]:w-1.5 [.rail-foot-label_&]:h-1.5 [.rail-foot-label_&]:rounded-[50%] [.rail-foot-label_&]:bg-base-content/48 [.rail-foot-label_&]:flex-none [.rail-foot-label_&.on]:bg-secondary [.stamp_&]:w-[7px] [.stamp_&]:h-[7px] [.stamp_&]:rounded-[50%] [.stamp_&]:bg-base-content/48 [.stamp_&]:flex-none [.edition-dots_&]:w-[7px] [.edition-dots_&]:h-[7px] [.edition-dots_&]:rounded-[50%]", title: providerLabel(kind) });
    dot.style.background = PLATFORM_COLOR[kind];
    dots.appendChild(dot);
  }
  const preferred = ed.preferred_weight > 0;
  const body = el("span", { className: "edition-body flex-auto min-w-0 flex flex-wrap items-baseline gap-y-0.5 gap-x-2.5" }, [
    el("span", { className: "edition-who [overflow-wrap:anywhere] [.edition-row[aria-current=true]_&]:text-secondary" }, [
      preferred
        ? el("span", {
            className: "prefer-star text-primary mr-1.5 leading-none",
            text: ed.preferred_weight > 1 ? `★${ed.preferred_weight}` : "★",
            title: "Preferred: plays when this track comes up",
          })
        : null,
      el("span", { text: who || title }),
    ]),
    who && titleSaysMore ? el("span", { className: "edition-title text-[12px] text-base-content/68 [overflow-wrap:anywhere]", text: title }) : null,
  ]);
  return el("li", {}, [
    el(
      "button",
      {
        className: "edition-row",
        type: "button",
        "aria-current": String(!!ed.is_current),
        disabled: ed.is_current,
        title: `${catalogNo(ed.entry_id)} — ${title}`,
        onclick: ed.is_current ? null : () => viewEntry(ed.entry_id),
      },
      [
        body,
        dots,
        el("span", { className: "edition-date flex-none font-sans text-[11px] text-base-content/48 min-w-[10ch] text-right", text: friendlyDate(ed.release_date) || "—" }),
      ]
    ),
  ]);
}
