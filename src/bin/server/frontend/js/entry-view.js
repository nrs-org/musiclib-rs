// @ts-check
import { S } from "./state.js";
import { api, catalogNo, friendlyType, postJson } from "./api.js";
import { artBox } from "./art.js";
import { fillAppearances, fillArtistPage } from "./artist.js";
import { mainEl, resultsEl } from "./dom.js";
import { fillEditionList } from "./editions.js";
import { buildFindCta, buildPlayCta, loadCredits, nameEditor, releasedText } from "./entry-edit.js";
import { entryImportActions, fillSources } from "./entry-sources.js";
import { viewGraph } from "./graph.js";
import { svgIcon } from "./icons.js";
import { setMode } from "./modes.js";
import { loadNrsDuplicates } from "./nrs-duplicates.js";
import { Player } from "./player.js";
import { Playlists } from "./playlists.js";
import { queueTrack, startQueue } from "./queue.js";
import { refreshSearchIfActive } from "./search.js";
import { mountUnmerge } from "./unmerge.js";
import { el } from "./util.js";

// `push` (default true): whether this navigation gets its own history
// entry. A genuine navigation (search result, tracklist row, the player
// bar's title) should; re-rendering the entry you're already on after a
// dedup edit shouldn't pile up a redundant back-stack entry — those calls
// pass `{ push: false }`, which still updates the URL (so a refresh
// reflects any edit) but replaces the current history entry instead.
export async function viewEntry(entryId, opts = {}) {
  S.activeId = entryId;
  setMode("library");
  for (const btn of resultsEl.querySelectorAll(".result")) {
    btn.setAttribute("aria-selected", "false");
  }

  let entry;
  try {
    entry = await api(`/api/entries/${entryId}`);
  } catch (err) {
    renderError(err.message);
    return;
  }

  const url = `/entry/${entryId}`;
  if (opts.push !== false && location.pathname !== url) {
    history.pushState({ entryId }, "", url);
  } else {
    history.replaceState({ entryId }, "", url);
  }

  const detail = el("div", { className: "detail enter", id: "card" });

  detail.appendChild(
    el("div", { className: "card-kicker" }, [
      el("span", { text: catalogNo(entry.entry_id) }),
      el("span", { text: friendlyType(entry.entry_type) }),
    ])
  );
  const titleEl = el("h1", { className: "card-title", text: entry.title || "(untitled)" });
  const headingEl = el("div", { className: "entry-heading" }, [titleEl]);
  headingEl.appendChild(
    nameEditor({
      label: "rename",
      className: "card-rename",
      value: entry.title || "",
      aliases: entry.aliases || [],
      renamed: entry.renamed,
      resetLabel: "Use the sources' name",
      onSave: async (name) => {
        const next = await postJson(`/api/entries/${entryId}/display-name`, { name });
        titleEl.textContent = next.title || "(untitled)";
        refreshSearchIfActive();
        return { value: next.title || "", aliases: next.aliases || [], renamed: next.renamed };
      },
    })
  );

  // A track's releases: its "from" link, its fallback release date, and
  // the "Appears on" grid at the bottom. Fetched alongside the rest.
  const appearancesReq =
    entry.entry_type === "track"
      ? api(`/api/entries/${entryId}/appearances`).catch(() => ({ releases: [] }))
      : null;

  // "by <credits> · from <release> · Released <date>" — the credits and
  // the release fill in once loaded.
  const bylineEl = el("span", { className: "card-byline" });
  const fromEl = el("span", { className: "card-from" });
  // Artists have no release date; don't announce its absence.
  const dateEl = el("span", {
    className: "card-date",
    text: entry.entry_type === "artist" && !entry.release_date ? "" : releasedText(entry.release_date),
  });
  headingEl.appendChild(el("p", { className: "card-meta" }, [bylineEl, fromEl, dateEl]));
  const importActions = entryImportActions(entry.root_sources);
  if (importActions) headingEl.appendChild(importActions);
  // Every entry shows its picture beside the heading (see `cover.rs` for
  // where it comes from — a track's is usually its release's).
  detail.appendChild(
    el("div", { className: "entry-hero", "data-type": entry.entry_type }, [
      artBox(entry.entry_id, "hero-art", entry.title),
      headingEl,
    ])
  );

  const dupesEl = el("section", { className: "nrs-dupes-warning", hidden: true, "data-kind": friendlyType(entry.entry_type).toLowerCase() });
  detail.appendChild(dupesEl);
  loadNrsDuplicates(entryId, dupesEl);

  let roleCreditsEl = null;
  if (entry.entry_type !== "artist") {
    const creditsEl = el("div", { className: "credits", hidden: true });
    detail.appendChild(creditsEl);
    roleCreditsEl = el("section", { className: "role-credits", hidden: true });
    loadCredits(entryId, creditsEl, bylineEl, roleCreditsEl);
  }

  // A track and its instrumental (or other `EDITION_KINDS` relation, see
  // `musicdb::EDITION_KINDS`) are distinct identities, unlike `members`
  // — the library list already collapsed them into this one row
  // (`dedupe_by_edition`), so picking one here just navigates to the other
  // identity's own entry page instead of merging anything. Editions and
  // sources are always mounted (just hidden when empty) so
  // `refreshAfterEdit` has stable elements to refill in place when a
  // relate or dedup edit changes them.
  const editionsEl = el("section", { className: "edition-list" });
  fillEditionList(editionsEl, entry.editions);
  const sourcesEl = el("section", { className: "sources" });
  fillSources(sourcesEl, entry);
  S.cardEls = { title: titleEl, date: dateEl, sources: sourcesEl, editions: editionsEl };

  if (entry.entry_type === "artist") {
    const others = (entry.aliases || []).filter((a) => a !== entry.title);
    if (others.length) {
      titleEl.after(el("p", { className: "artist-aliases", text: others.join(" · ") }));
    }
    // The discography is the slow request: mount the page without it and
    // fill it in when it arrives, unless the page has moved on by then.
    const discoEl = el("div", {}, [el("p", { className: "note", text: "Loading discography…" })]);
    detail.appendChild(discoEl);
    api(`/api/entries/${entryId}/discography`)
      .catch(() => null)
      .then((disco) => {
        if (S.activeId !== entryId || !discoEl.isConnected) return;
        discoEl.replaceChildren();
        if (disco) {
          fillArtistPage(discoEl, dateEl, disco, entryId);
        } else {
          discoEl.appendChild(el("p", { className: "note", text: "Couldn't load this artist's discography." }));
        }
      });
  } else {
    const playable = await api(`/api/entries/${entryId}/playable-sources`).catch(() => ({ sources: [] }));
    if (playable.sources.length) {
      const cta = buildPlayCta(entryId, entry.title, playable.sources);
      if (entry.entry_type === "track") {
        cta.querySelector(".queue-cta").after(
          Playlists.addButton("ghost-btn queue-cta", "Add to playlist", () => [entryId], "Playlist")
        );
      }
      detail.appendChild(cta);
    } else if (entry.entry_type === "track") {
      detail.appendChild(buildFindCta(entry));
    }
  }

  detail.appendChild(editionsEl);
  if (roleCreditsEl) detail.appendChild(roleCreditsEl);
  detail.appendChild(sourcesEl);
  const unmergeEl = el("section", { className: "unmerge" });
  mountUnmerge(unmergeEl, entry);
  detail.appendChild(unmergeEl);

  // Relations/dedup calibration lives in its own full-screen mode now
  // (see `viewGraph`) rather than embedded here — just a way in.
  detail.appendChild(
    el("button", {
      className: "ghost-btn relations-link",
      type: "button",
      text: "View relations →",
      onclick: () => viewGraph(entryId),
    })
  );

  if (appearancesReq) {
    const { releases } = await appearancesReq;
    if (releases.length) fillAppearances(detail, releases, entry, fromEl, dateEl);
  }

  if (entry.entry_type === "release" || entry.entry_type === "release_group") {
    const tracks = await api(`/api/releases/${entryId}/tracks`).catch(() => ({ tracks: [] }));
    if (tracks.tracks.length) {
      // Only playable tracks enter the queue — the rest are still shown
      // (so the tracklist reads as the complete release) but their play
      // button is disabled, per their own `playable` flag from the
      // server. The row itself always navigates to the track's page.
      // `release_id` tells the now-playing drawer which album a track
      // is being played from; `release_pos` is its place in the full
      // tracklist, so an unplayable track between two ends a run.
      const playableTracks = tracks.tracks
        .map((t, i) => ({ t, i }))
        .filter(({ t }) => t.playable)
        .map(({ t, i }) => ({ entry_id: t.entry_id, title: t.title, release_id: entryId, release_pos: i }));

      detail.appendChild(
        el("p", { className: "manifest-label has-action" }, [
          el("span", { text: "Tracklist" }),
          Playlists.addButton("manifest-label-action", "Add the tracklist to a playlist", () =>
            tracks.tracks.map((t) => t.entry_id)
          ),
        ])
      );
      const list = el("ul", { className: "manifest" });
      // Track numbers restart on each disc, so a multi-disc release gets
      // a heading per disc.
      const multiDisc = tracks.tracks.some((t) => t.disc_no > 1);
      let disc;
      for (const t of tracks.tracks) {
        if (multiDisc && t.disc_no !== disc) {
          disc = t.disc_no;
          list.appendChild(el("li", { className: "manifest-disc", text: disc != null ? `Disc ${disc}` : "No disc" }));
        }
        const queuePos = playableTracks.findIndex((pt) => pt.entry_id === t.entry_id);
        const playIcon = el("span", { className: "manifest-play-icon" });
        playIcon.innerHTML = svgIcon(Player.isPlayingEntry(t.entry_id) ? "pause" : "play", 12);
        const queueIcon = el("span", { className: "manifest-play-icon" });
        queueIcon.innerHTML = svgIcon("plus", 12);
        list.appendChild(
          el("li", {}, [
            el(
              "div",
              {
                className: "manifest-row" + (Player.isPlayingEntry(t.entry_id) ? " is-playing" : ""),
                "data-entry-id": String(t.entry_id),
              },
              [
                el("span", { className: "manifest-no", text: t.track_no != null ? String(t.track_no) : "—" }),
                el("button", {
                  className: "manifest-play",
                  type: "button",
                  disabled: !t.playable,
                  "aria-label": Player.isPlayingEntry(t.entry_id) ? "Pause" : "Play",
                  onclick: t.playable
                    ? (ev) => {
                        ev.stopPropagation();
                        if (Player.isPlayingEntry(t.entry_id)) {
                          Player.togglePlay();
                        } else {
                          startQueue(playableTracks, queuePos);
                        }
                      }
                    : null,
                }, [playIcon]),
                el("button", {
                  className: "manifest-title",
                  type: "button",
                  text: t.title || "(untitled)",
                  onclick: () => viewEntry(t.entry_id),
                }),
                el("button", {
                  className: "manifest-queue",
                  type: "button",
                  disabled: !t.playable,
                  "aria-label": "Add to queue",
                  onclick: t.playable
                    ? (ev) => {
                        ev.stopPropagation();
                        queueTrack(t.entry_id, t.title);
                      }
                    : null,
                }, [queueIcon]),
                Playlists.addButton("manifest-queue", `Add ${t.title || "track"} to a playlist`, () => [t.entry_id]),
              ]
            ),
          ])
        );
      }
      detail.appendChild(list);
    }
  }

  // A later navigation already owns the page.
  if (S.activeId !== entryId) return;
  mainEl.innerHTML = "";
  mainEl.appendChild(detail);

  for (const btn of resultsEl.querySelectorAll(".result")) {
    if (btn.dataset.entryId === String(entryId)) btn.setAttribute("aria-selected", "true");
  }
}

export function renderError(message) {
  S.cardEls = null;
  mainEl.innerHTML = "";
  mainEl.appendChild(
    el("div", { className: "invite error" }, [
      el("p", { className: "lede", text: "Something went wrong." }),
      el("p", { className: "sub", text: message }),
    ])
  );
}

export function showInvite() {
  S.activeId = null;
  S.cardEls = null;
  setMode("library");
  for (const btn of resultsEl.querySelectorAll(".result")) {
    btn.setAttribute("aria-selected", "false");
  }
  mainEl.innerHTML = "";
  mainEl.appendChild(
    el("div", { className: "invite", id: "invite" }, [
      el("p", { className: "lede", text: "Find something to play." }),
      el("p", { className: "sub" }, [
        document.createTextNode("Search across every source you've catalogued — press "),
        el("kbd", { text: "/" }),
        document.createTextNode(" to jump to search."),
      ]),
    ])
  );
}
