// @ts-check
import { S } from "./state.js";
import { api, catalogNo, friendlyDate } from "./api.js";
import { artBox } from "./art.js";
import { PLATFORM_COLOR, providerLabel } from "./consts.js";
import { entryLink, releasedText } from "./entry-edit.js";
import { viewEntry } from "./entry-view.js";
import { fullInfoItem, offersFullInfo } from "./full-info.js";
import { svgIcon } from "./icons.js";
import { Player } from "./player.js";
import { Playlists } from "./playlists.js";
import { queueTrack, startQueue } from "./queue.js";
import { rowMenuButton } from "./row-menu.js";
import { el } from "./util.js";

// ---------- an artist's page: what `GET /api/entries/{id}/discography`
// (discography.rs) ties to the artist, as a release grid and a track
// list, each with filter chips. The server sends the counts and first
// rows; chips, search, "Show all" and Shuffle fetch the rest ----------

export const RELEASE_KIND_LABEL = {
  album: "Album",
  ep: "EP",
  single: "Single",
  compilation: "Compilation",
  broadcast: "Live",
  playlist: "Playlist",
  other: "Other",
};

export const RELEASE_PREVIEW = 12;

export const TRACK_PREVIEW = 15;

export function plural(n, one, many = one + "s") {
  return `${n} ${n === 1 ? one : many}`;
}

// Release dates come at any precision (`2022`, `2022-XX-XX`, a full
// timestamp): the year is the part every one of them has.
export function releaseYear(raw) {
  return /^\d{4}/.test(raw || "") ? raw.slice(0, 4) : "—";
}

export function sourceDots(kinds) {
  const dots = el("span", { className: "edition-dots flex gap-1 flex-none" });
  for (const kind of kinds || []) {
    if (!PLATFORM_COLOR[kind]) continue;
    const dot = el("span", { className: "dot [.rail-foot-label_&]:w-1.5 [.rail-foot-label_&]:h-1.5 [.rail-foot-label_&]:rounded-[50%] [.rail-foot-label_&]:bg-base-content/48 [.rail-foot-label_&]:flex-none [.rail-foot-label_&.on]:bg-secondary [.stamp_&]:w-[7px] [.stamp_&]:h-[7px] [.stamp_&]:rounded-[50%] [.stamp_&]:bg-base-content/48 [.stamp_&]:flex-none [.edition-dots_&]:w-[7px] [.edition-dots_&]:h-[7px] [.edition-dots_&]:rounded-[50%]", title: providerLabel(kind) });
    dot.style.background = PLATFORM_COLOR[kind];
    dots.appendChild(dot);
  }
  return dots;
}

// A row of filter chips from the server's `{key, label, count}` list;
// chips with nothing to show are left out. `onPick(key)` fires on click.
// `initial` (whose rows the caller already has) starts pressed, else the
// first chip is picked.
export function filterChips(filters, onPick, initial) {
  const host = el("div", { className: "disco-filters flex flex-wrap gap-1.5 mt-2.5 mr-0 mb-3.5 ml-0", role: "group" });
  const buttons = [];
  for (const f of filters) {
    if (!f.count) continue;
    const btn = el(
      "button",
      {
        className: "btn btn-sm disco-filter",
        type: "button",
        "aria-pressed": "false",
        onclick: () => pick(f.key, btn),
      },
      [el("span", { text: f.label }), el("span", { className: "badge badge-sm badge-ghost disco-filter-count opacity-70", text: String(f.count) })]
    );
    buttons.push([f.key, btn]);
    host.appendChild(btn);
  }
  function pick(key, btn, quiet = false) {
    for (const [, b] of buttons) b.setAttribute("aria-pressed", String(b === btn));
    if (!quiet) onPick(key);
  }
  const first = buttons.find(([key]) => key === initial) || buttons[0];
  if (first) pick(first[0], first[1], first[0] === initial);
  return host;
}

// Fills `list` with `page.items` (each through `render`), and when the
// server holds more, a "Show all" button that fetches the rest from
// `url` (a query string already started).
export function fillPagedList(list, page, render, noun, url) {
  list.replaceChildren(...page.items.map(render));
  if (list.nextElementSibling?.classList.contains("list-more")) list.nextElementSibling.remove();
  if (page.items.length >= page.total) return;
  const more = el("button", {
    className: "btn btn-sm list-more",
    type: "button",
    text: `Show all ${plural(page.total, noun)}`,
    onclick: async () => {
      more.disabled = true;
      const rest = await api(`${url}&offset=${page.items.length}`).catch(() => null);
      if (!rest || !list.isConnected || !more.isConnected) {
        more.disabled = false;
        return;
      }
      list.append(...rest.items.map(render));
      more.remove();
    },
  });
  list.after(more);
}

// Shows the first `preview` of `rows` (elements) in `list`, with a
// "Show all" button after it for the rest.
export function fillPreviewList(list, rows, preview, noun) {
  list.replaceChildren(...rows);
  if (list.nextElementSibling?.classList.contains("list-more")) list.nextElementSibling.remove();
  if (rows.length <= preview) return;
  rows.slice(preview).forEach((r) => (r.hidden = true));
  const more = el("button", {
    className: "btn btn-sm list-more",
    type: "button",
    text: `Show all ${plural(rows.length, noun)}`,
    onclick: () => {
      rows.forEach((r) => (r.hidden = false));
      more.remove();
    },
  });
  list.after(more);
}

// `position` (a track's "Track 5", see `trackPosition`) leads the tile's
// meta line. `track_count` counts every disc, so "Track 5 of 12" holds
// only on disc 1; later discs list the count on its own.
export function releaseTile(r, { position } = {}) {
  const meta = [];
  if (position && r.track_count && !(r.disc_no > 1)) meta.push(`${position} of ${r.track_count}`);
  else {
    if (position) meta.push(position);
    if (r.track_count) meta.push(plural(r.track_count, "track"));
  }
  const tile = el("li", { className: "release-tile [--kind:var(--ink-faint)] flex flex-col h-full [&[data-kind=album]]:[--kind:var(--type-release-group)] [&[data-kind=compilation]]:[--kind:var(--type-release-group)] [&[data-kind=ep]]:[--kind:var(--type-release)] [&[data-kind=single]]:[--kind:var(--type-track)] [&[data-kind=broadcast]]:[--kind:var(--verdigris)] [&[data-kind=playlist]]:[--kind:var(--brass)]", "data-kind": r.kind }, [
    el(
      "button",
      {
        className: "release-open flex-1 flex flex-col gap-1 w-full border-0 bg-none text-base-content text-left p-0 cursor-pointer",
        type: "button",
        title: `${catalogNo(r.entry_id)} — ${r.title || "(untitled)"}`,
        onclick: () => viewEntry(r.entry_id),
      },
      [
        artBox(r.entry_id, "release-cover", r.title),
        el("span", { className: "release-top flex justify-between items-baseline font-sans text-[11px] text-base-content/48" }, [
          el("span", { className: "badge badge-sm badge-ghost release-kind normal-case tracking-[0]", text: RELEASE_KIND_LABEL[r.kind] || r.kind }),
          el("span", { text: releaseYear(r.release_date) }),
        ]),
        el("span", { className: "release-title [.release-open:hover_&]:underline [font-family:var(--serif)] text-[15px] leading-[1.3] [display:-webkit-box] [-webkit-line-clamp:2] [-webkit-box-orient:vertical] overflow-hidden [overflow-wrap:anywhere]", text: r.title || "(untitled)" }),
        el("span", { className: "release-meta flex justify-between items-center text-[11px] text-base-content/68" }, [el("span", { text: meta.join(" · ") }), sourceDots(r.source_kinds)]),
      ]
    ),
  ]);
  // Same-title entries the server folded in but the library doesn't link:
  // reachable here so they can be opened (and merged) by hand.
  if (r.also?.length) {
    tile.appendChild(
      el("div", { className: "release-also flex flex-wrap gap-1 pt-0.5 pr-0 pb-0 pl-0 font-sans text-[10px] text-base-content/48 [&_button:hover]:text-(color:--brass-ink) pointer-coarse:[&_button]:min-h-11", title: "Same title, not linked in the library" }, [
        el("span", { text: "also" }),
        ...r.also.map((id) => el("button", { type: "button", text: catalogNo(id), onclick: () => viewEntry(id) })),
      ])
    );
  }
  return tile;
}

// One track row; `queue` is the list a click on its play button starts.
export function artistTrackRow(t, queue, { showDate = true } = {}) {
  const playing = Player.isPlayingEntry(t.entry_id);
  // On a phone the separate play button is dropped (a row has little width):
  // the thumbnail plays instead.
  const phoneThumb = (thumb) => {
    if (!t.playable) return thumb;
    thumb.classList.add("max-[760px]:cursor-pointer");
    thumb.addEventListener("click", () => {
      if (!matchMedia("(max-width: 760px)").matches) return;
      if (Player.isPlayingEntry(t.entry_id)) Player.togglePlay();
      else startQueue(queue, queue.findIndex((q) => q.entry_id === t.entry_id));
    });
    return thumb;
  };
  const playIcon = el("span", { className: "manifest-play-icon" });
  playIcon.innerHTML = svgIcon(playing ? "pause" : "play", 12);
  const queueIcon = el("span", { className: "manifest-play-icon" });
  queueIcon.innerHTML = svgIcon("plus", 12);
  return el("li", {}, [
    el(
      "div",
      {
        className: "manifest-row max-[760px]:grid max-[760px]:grid-cols-[40px_minmax(0,1fr)_44px] max-[760px]:gap-x-2.5 max-[760px]:gap-y-0 max-[760px]:items-center" + (playing ? " is-playing" : ""),
        "data-entry-id": String(t.entry_id),
        "data-dim": t.playable ? null : "",
      },
      [
        el("button", {
          className: "manifest-play flex-none max-[760px]:hidden flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:bg-(--paper-deeper) hover:text-base-content [&[disabled]]:text-base-content/48 [&[disabled]]:cursor-default [&[disabled]:hover]:bg-transparent [.manifest-row.is-playing_&]:text-secondary active:[transform:scale(.94)] pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:hidden",
          type: "button",
          disabled: !t.playable,
          "aria-label": playing ? "Pause" : "Play",
          onclick: t.playable
            ? () => {
                if (Player.isPlayingEntry(t.entry_id)) Player.togglePlay();
                else startQueue(queue, queue.findIndex((q) => q.entry_id === t.entry_id));
              }
            : null,
        }, [playIcon]),
        phoneThumb(artBox(t.entry_id, "track-thumb max-[760px]:col-start-1 max-[760px]:row-start-1 max-[760px]:w-10 max-[760px]:h-10 w-8.5 h-8.5 rounded-[3px] max-[760px]:[.playlist-row_&]:cursor-pointer max-[760px]:[.playlist-row_&]:w-13 max-[760px]:[.playlist-row_&]:h-13 max-[760px]:[.playlist-row_&]:rounded-[6px] max-[760px]:[.playlist-row_&]:flex-none", t.title)),
        el("button", {
          className: "manifest-title flex-1 max-[760px]:col-start-2 max-[760px]:row-start-1 max-[760px]:min-w-0 text-left bg-transparent border-0 p-1 -m-1 [font:inherit] text-inherit cursor-pointer [overflow-wrap:anywhere] hover:underline [.manifest-row.is-playing_&]:text-secondary [.manifest-row[data-dim]_&]:text-base-content/48 [.playlist-row-text_&]:flex-none [.playlist-row-text_&]:max-w-full [.manifest-row.is-playing_&]:font-medium max-[760px]:[.playlist-row_&]:text-[17px] max-[760px]:[.playlist-row_&]:leading-[1.25] max-[760px]:[.playlist-row_&]:font-[550] max-[760px]:[.playlist-row_&]:p-0.5 max-[760px]:[.playlist-row_&]:-m-0.5",
          type: "button",
          text: t.title || "(untitled)",
          onclick: () => viewEntry(t.entry_id),
        }),
        !t.main && t.roles.length ? el("span", { className: "manifest-role flex-none max-[760px]:hidden font-sans text-[10px] text-base-content/48 border border-base-300 py-0 px-[5px]", text: t.roles.join(", ") }) : null,
        showDate ? el("span", { className: "manifest-date flex-none font-sans text-[11px] text-base-content/48 text-right min-w-[10ch] max-[560px]:hidden", text: friendlyDate(t.release_date) || "—" }) : null,
        el("span", { className: "manifest-plays flex-none max-[760px]:hidden font-sans text-[11px] text-base-content/48 text-right min-w-[7ch]", text: t.plays ? plural(t.plays, "play") : "" }),
        el("button", {
          className: "manifest-queue flex-none max-[760px]:hidden flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:bg-(--paper-deeper) hover:text-base-content [&[disabled]]:text-base-content/48 [&[disabled]]:cursor-default [&[disabled]:hover]:bg-transparent aria-expanded:bg-(--paper-deeper) aria-expanded:text-base-content active:[transform:scale(.94)] pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:w-9 max-[760px]:[.playlist-row_&]:min-w-9 max-[760px]:[.playlist-row_&]:h-11 max-[760px]:[.playlist-row_&]:min-h-11 max-[760px]:[.playlist-row_&]:-mr-1.5",
          type: "button",
          disabled: !t.playable,
          "aria-label": "Add to queue",
          onclick: t.playable ? () => queueTrack(t.entry_id, t.title) : null,
        }, [queueIcon]),
        Playlists.addButton("manifest-queue flex-none max-[760px]:hidden flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:bg-(--paper-deeper) hover:text-base-content [&[disabled]]:text-base-content/48 [&[disabled]]:cursor-default [&[disabled]:hover]:bg-transparent aria-expanded:bg-(--paper-deeper) aria-expanded:text-base-content active:[transform:scale(.94)] pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:w-9 max-[760px]:[.playlist-row_&]:min-w-9 max-[760px]:[.playlist-row_&]:h-11 max-[760px]:[.playlist-row_&]:min-h-11 max-[760px]:[.playlist-row_&]:-mr-1.5", `Add ${t.title || "track"} to a playlist`, () => [t.entry_id]),
        // Phones: one menu instead of three buttons, so the title keeps the width.
        rowMenuButton(
          // Phones only, except for a name-only song's "Get full info".
          (offersFullInfo(t) ? "flex " : "hidden max-[760px]:flex ") + "manifest-more flex-none items-center justify-center max-[760px]:col-start-3 max-[760px]:row-start-1 w-11 h-11 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer active:bg-base-200",
          "More actions",
          () => [
            { label: playing ? "Pause" : "Play", disabled: !t.playable, onclick: () => (Player.isPlayingEntry(t.entry_id) ? Player.togglePlay() : startQueue(queue, queue.findIndex((q) => q.entry_id === t.entry_id))) },
            { label: "Add to queue", disabled: !t.playable, onclick: () => queueTrack(t.entry_id, t.title) },
            { label: "Add to playlist…", onclick: (opener) => Playlists.pick(opener, [t.entry_id]) },
            ...(offersFullInfo(t) ? [fullInfoItem(t)] : []),
          ]
        ),
      ]
    ),
  ]);
}

export function sectionLabel(text, aside) {
  return el("h2", { className: "section-label font-sans text-[11px] font-medium tracking-[0] normal-case text-base-content/48 mt-0 mr-0 mb-1.5 ml-0 pb-1 border-b border-b-base-300 [.artist-section_&]:flex [.artist-section_&]:justify-between [.artist-section_&]:items-baseline [.artist-section_&]:gap-3" }, [
    el("span", { text }),
    aside ? el("span", { text: aside }) : null,
  ]);
}

// Fills an artist's page: a summary into `metaEl`, then a shuffle button,
// most-played tracks, the release grid and the track list into `host`.
export function fillArtistPage(host, metaEl, disco, entryId) {
  const { counts, release_filters, track_filters, top_tracks, releases, tracks } = disco;
  const base = `/api/entries/${entryId}/discography`;
  metaEl.textContent = [
    counts.albums && plural(counts.albums, "album"),
    counts.eps && plural(counts.eps, "EP"),
    counts.singles && plural(counts.singles, "single"),
    counts.tracks && plural(counts.tracks, "track"),
    counts.plays && plural(counts.plays, "play"),
  ]
    .filter(Boolean)
    .join(" · ");

  if (!counts.releases && !counts.tracks) {
    host.appendChild(
      el("p", {
        className: "note artist-empty",
        text: "Nothing by this artist is in the library yet — import their discography from Import.",
      })
    );
    return;
  }

  if (counts.playable) {
    const icon = el("span", { className: "play-cta-icon text-[13px]" });
    icon.innerHTML = svgIcon("shuffle", 14);
    const shuffle = el(
      "button",
      {
        className: "btn btn-primary play-cta",
        type: "button",
        onclick: async () => {
          shuffle.disabled = true;
          const res = await api(`${base}/shuffle`).catch(() => null);
          shuffle.disabled = false;
          if (res?.tracks.length) startQueue(shuffleArray(res.tracks), 0);
        },
      },
      [icon, el("span", { text: "Shuffle" })]
    );
    host.appendChild(
      el("div", { className: "play-cta-row flex items-center gap-3 mt-1 mr-0 mb-7 ml-0 [.find-cta_&]:m-0 [.entry-actions_&]:m-0 [.entry-actions_&]:flex-wrap [.entry-actions_&]:gap-2.5" }, [
        shuffle,
        el("span", { className: "play-cta-hint font-sans text-[11px] text-base-content/68 [.entry-actions_&]:text-[12.5px] [.entry-actions_&]:ml-1", text: plural(counts.playable, "playable track") }),
      ])
    );
  }

  if (top_tracks.length) {
    const queue = top_tracks.filter((t) => t.playable).map((t) => ({ entry_id: t.entry_id, title: t.title }));
    host.appendChild(
      el("section", { className: "artist-section mb-8" }, [
        sectionLabel("Most played"),
        el("ul", { className: "manifest list-none m-0 p-0" }, top_tracks.map((t) => artistTrackRow(t, queue, { showDate: false }))),
      ])
    );
  }

  if (counts.releases) {
    const grid = el("ul", { className: "release-grid list-none m-0 p-0 grid grid-cols-[repeat(auto-fill,_minmax(165px,_1fr))] gap-2.5 gap-y-4.5 max-[560px]:grid-cols-[repeat(auto-fill,_minmax(140px,_1fr))] [&>li[hidden]]:hidden" });
    const show = (page) =>
      fillPagedList(grid, page, (r) => releaseTile(r), "release", `${base}/releases?filter=${page.filter}`);
    let latest = 0;
    const chips = filterChips(
      release_filters,
      async (key) => {
        const mine = ++latest;
        const page = await api(`${base}/releases?filter=${key}&limit=${RELEASE_PREVIEW}`).catch(() => null);
        if (page && mine === latest && grid.isConnected) show(page);
      },
      releases.filter
    );
    show(releases);
    host.appendChild(
      el("section", { className: "artist-section mb-8" }, [
        sectionLabel("Discography", plural(counts.releases, "release")),
        chips,
        grid,
      ])
    );
  }

  if (counts.tracks) {
    // "Main" only says something next to a non-empty "Featured".
    const featured = track_filters.find((f) => f.key === "featured")?.count;
    const filters = featured ? track_filters : track_filters.filter((f) => f.key === "all");
    const list = el("ul", { className: "manifest list-none m-0 p-0" });
    const search = el("input", {
      className: "btn btn-sm track-filter",
      type: "search",
      placeholder: "Filter tracks",
      "aria-label": "Filter tracks",
    });
    // A row's play button queues the playable rows loaded so far.
    const show = (page, q) => {
      const queue = [];
      const render = (t) => {
        if (t.playable) queue.push({ entry_id: t.entry_id, title: t.title });
        return artistTrackRow(t, queue);
      };
      const query = q ? `&q=${encodeURIComponent(q)}` : "";
      fillPagedList(list, page, render, "track", `${base}/tracks?filter=${page.filter}${query}`);
    };
    let filter = "all";
    let latest = 0;
    const load = async () => {
      const mine = ++latest;
      const q = search.value.trim();
      // A search shows every match, like the full list it narrows.
      const query = q ? `&q=${encodeURIComponent(q)}` : `&limit=${TRACK_PREVIEW}`;
      const page = await api(`${base}/tracks?filter=${filter}${query}`).catch(() => null);
      if (page && mine === latest && list.isConnected) show(page, q);
    };
    let typing;
    search.addEventListener("input", () => {
      clearTimeout(typing);
      typing = setTimeout(load, 200);
    });
    const chips = filterChips(
      filters,
      (key) => {
        filter = key;
        load();
      },
      "all"
    );
    chips.appendChild(search);
    show(tracks, "");
    host.appendChild(
      el("section", { className: "artist-section mb-8" }, [
        sectionLabel("Tracks", plural(counts.tracks, "track")),
        chips,
        list,
      ])
    );
  }
}

// Fills a track's page from `GET /api/entries/{id}/appearances`: the
// meta line's "from <release>" (the first one, the oldest by the track's
// own artists), a release date when the track carries none of its own,
// and the "Appears on" grid into `host`.
export function fillAppearances(host, releases, entry, fromEl, dateEl) {
  const home = releases[0];
  fromEl.replaceChildren(
    document.createTextNode("from "),
    entryLink(home.entry_id, home.title || "(untitled)", "credit-name")
  );
  const earliest = releases.map((r) => r.release_date).filter(Boolean).sort()[0];
  if (!entry.release_date && earliest) {
    dateEl.textContent = releasedText(earliest);
    if (S.cardEls) S.cardEls.fallbackDate = earliest;
  }
  const grid = el("ul", { className: "release-grid list-none m-0 p-0 grid grid-cols-[repeat(auto-fill,_minmax(165px,_1fr))] gap-2.5 gap-y-4.5 max-[560px]:grid-cols-[repeat(auto-fill,_minmax(140px,_1fr))] [&>li[hidden]]:hidden" });
  host.appendChild(
    el("section", { className: "artist-section appearances mb-8" }, [
      sectionLabel("Appears on", plural(releases.length, "release")),
      grid,
    ])
  );
  fillPreviewList(
    grid,
    releases.map((r) => releaseTile(r, { position: trackPosition(r) })),
    RELEASE_PREVIEW,
    "release"
  );
}

// Where a release lists the track: "Track 5", or "Disc 2 · Track 5".
export function trackPosition(r) {
  if (r.track_no == null) return "";
  return r.disc_no > 1 ? `Disc ${r.disc_no} · Track ${r.track_no}` : `Track ${r.track_no}`;
}

export function shuffleArray(items) {
  const a = items.slice();
  for (let i = a.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [a[i], a[j]] = [a[j], a[i]];
  }
  return a;
}
