// @ts-check
import { MaybeSame } from "./maybe-same.js";
import { S } from "./state.js";
import { api, catalogNo, friendlyType, postJson } from "./api.js";
import { artBox } from "./art.js";
import { fillAppearances, fillArtistPage } from "./artist.js";
import { mainEl, resultsEl } from "./dom.js";
import { fillEditionList } from "./editions.js";
import { buildFindCta, buildPlayCta, loadCredits, nameEditor, releasedText } from "./entry-edit.js";
import { entryImportActions, fillSources } from "./entry-sources.js";
import { fullInfoMenu } from "./full-info.js";
import { viewGraph } from "./graph.js";
import { svgIcon } from "./icons.js";
import { afterDelay, skeletonPage } from "./skeleton.js";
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

  // Another entry's page is on screen: replace it at once, so it never shows
  // (and then swaps) while this one loads. Re-rendering the entry already
  // shown (after an edit) keeps the old page up unless the server is slow.
  const showSkeleton = () => {
    if (S.activeId !== entryId) return;
    S.cardEls = null;
    mainEl.replaceChildren(skeletonPage());
  };
  let cancelSkeleton;
  if (S.detailsId !== entryId) {
    showSkeleton();
    cancelSkeleton = () => {};
  } else {
    cancelSkeleton = afterDelay(showSkeleton);
  }
  let entry;
  try {
    entry = await api(`/api/entries/${entryId}`);
  } catch (err) {
    cancelSkeleton();
    renderError(err.message);
    return;
  }
  cancelSkeleton();
  // What the page needs besides the entry is independent of each other:
  // ask for it all now rather than one answer after another (each costs a
  // full round trip on a distant server).
  const playableReq =
    entry.entry_type === "artist" ? null : api(`/api/entries/${entryId}/playable-sources`).catch(() => ({ sources: [] }));
  const tracksReq =
    entry.entry_type === "release" || entry.entry_type === "release_group"
      ? api(`/api/releases/${entryId}/tracks`).catch(() => ({ tracks: [] }))
      : null;

  S.detailsId = entryId;
  const url = `/entry/${entryId}`;
  if (opts.push !== false && location.pathname !== url) {
    history.pushState({ entryId }, "", url);
  } else {
    history.replaceState({ entryId }, "", url);
  }

  const detail = el("div", { className: "detail enter max-w-[760px] my-0 mx-auto pt-11 pr-7 pb-10 pl-7 [&.enter]:[animation:rise_260ms_ease-out] [#view-library_&]:max-w-none [#view-library_&]:m-0 [#view-library_&]:pt-2 [#view-library_&]:pr-0 [#view-library_&]:pb-0 [#view-library_&]:pl-0 max-[760px]:pt-1 max-[760px]:pr-0 max-[760px]:pb-0 max-[760px]:pl-0 [.page_&]:max-w-none [.page_&]:m-0 [.page_&]:p-0", id: "card" });

  detail.appendChild(
    el("div", { className: "card-kicker flex items-baseline justify-between font-sans text-[12px] text-base-content/68 mb-4.5 [.add-grid_&]:hidden" }, [
      el("span", { text: catalogNo(entry.entry_id) }),
      el("span", { text: friendlyType(entry.entry_type) }),
    ])
  );
  const titleEl = el("h1", { className: "card-title", text: entry.title || "(untitled)" });
  const headingEl = el("div", { className: "entry-heading flex-1 min-w-0" }, [titleEl]);
  headingEl.appendChild(
    nameEditor({
      label: "rename",
      className: "card-rename -mt-1 mr-0 mb-3.5 ml-0",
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
  headingEl.appendChild(el("p", { className: "card-meta text-base-content/68 mt-0 mr-0 mb-5 ml-0 text-[13.5px] leading-[1.5]" }, [bylineEl, fromEl, dateEl]));
  // One button bar under the hero: listening actions on the left, library
  // maintenance (reimport, add as root) on the right.
  const actionsEl = el("div", { className: "entry-actions flex items-center flex-wrap gap-2.5 min-w-0 [&:empty]:hidden" });
  const importActions = entryImportActions(entry.root_sources);
  const barEl = el("div", { className: "entry-bar flex items-center justify-between flex-wrap gap-y-2.5 gap-x-6 mt-0 mr-0 mb-6 ml-0 py-3.5 px-0 [border-block:1px_solid_var(--color-base-300)]" }, [actionsEl, importActions]);
  // Every entry shows its picture beside the heading (see `cover.rs` for
  // where it comes from — a track's is usually its release's).
  detail.appendChild(
    el("div", { className: "entry-hero flex items-end gap-6.5 max-[560px]:items-center max-[560px]:gap-4 max-[760px]:flex-col max-[760px]:items-stretch max-[760px]:gap-3.5", "data-type": entry.entry_type }, [
      artBox(entry.entry_id, "hero-art w-[168px] h-[168px] mb-5 [box-shadow:0_10px_24px_-14px_rgb(0_0_0_/_0.6)] [.entry-hero[data-type=artist]_&]:rounded-[50%] max-[560px]:w-23 max-[560px]:h-23 max-[760px]:w-[min(100%,_260px)] max-[760px]:h-auto max-[760px]:aspect-square max-[760px]:my-0 max-[760px]:mx-auto max-[760px]:rounded-[10px]", entry.title),
      headingEl,
    ])
  );
  detail.appendChild(barEl);

  const dupesEl = el("section", { className: "nrs-dupes-warning border-l-[3px] border-l-error bg-base-200 py-2.5 px-3.5 mt-0 mr-0 mb-6 ml-0", hidden: true, "data-kind": friendlyType(entry.entry_type).toLowerCase() });
  detail.appendChild(dupesEl);
  loadNrsDuplicates(entryId, dupesEl);

  let roleCreditsEl = null;
  if (entry.entry_type !== "artist") {
    const creditsEl = el("div", { className: "credits mb-5 [&[hidden]]:hidden", hidden: true });
    detail.appendChild(creditsEl);
    roleCreditsEl = el("section", { className: "role-credits mb-6 [&[hidden]]:hidden", hidden: true });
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
  const editionsEl = el("section", { className: "edition-list mb-7 [&[hidden]]:hidden" });
  fillEditionList(editionsEl, entry.editions);
  const sourcesEl = el("section", { className: "sources mb-5 [&[hidden]]:hidden" });
  fillSources(sourcesEl, entry);
  S.cardEls = { title: titleEl, date: dateEl, sources: sourcesEl, editions: editionsEl };

  if (entry.entry_type === "artist") {
    const others = (entry.aliases || []).filter((a) => a !== entry.title);
    if (others.length) {
      titleEl.after(el("p", { className: "artist-aliases text-[13px] text-base-content/48 -mt-1.5 mr-0 mb-1.5 ml-0 [overflow-wrap:anywhere]", text: others.join(" · ") }));
    }
    const hintEl = el("div", { className: "mb-4", hidden: true });
    detail.appendChild(hintEl);
    MaybeSame.hint(entryId, hintEl);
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
    const playable = await playableReq;
    if (playable.sources.length) {
      const cta = buildPlayCta(entryId, entry.title, playable.sources);
      if (entry.entry_type === "track") {
        cta.querySelector(".queue-cta").after(
          Playlists.addButton("btn btn-sm queue-cta", "Add to playlist", () => [entryId], "Playlist")
        );
      }
      actionsEl.appendChild(cta);
    } else if (entry.entry_type === "track") {
      actionsEl.appendChild(buildFindCta(entry));
    }
  }

  detail.appendChild(editionsEl);
  if (roleCreditsEl) detail.appendChild(roleCreditsEl);
  detail.appendChild(sourcesEl);
  const unmergeEl = el("section", { className: "unmerge mb-5" });
  mountUnmerge(unmergeEl, entry);
  detail.appendChild(unmergeEl);

  // Relations/dedup calibration lives in its own full-screen mode now
  // (see `viewGraph`) rather than embedded here — just a way in.
  detail.appendChild(
    el("button", {
      className: "btn btn-sm relations-link inline-block mb-7",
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
    const tracks = await tracksReq;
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
        el("p", { className: "manifest-label has-action [&.manifest-label]:flex [&.manifest-label]:items-center [&.manifest-label]:justify-between [.roots-head_&]:flex-1 font-sans text-[13px] text-base-content mt-4.5 mr-0 mb-1.5 ml-0 pt-2.5 border-t border-t-base-300 font-semibold" }, [
          el("span", { text: "Tracklist" }),
          Playlists.addButton("manifest-label-action flex py-0.5 px-1 bg-transparent border-0 text-base-content/68 cursor-pointer aria-expanded:text-(color:--brass-ink) hover:text-(color:--brass-ink)", "Add the tracklist to a playlist", () =>
            tracks.tracks.map((t) => t.entry_id)
          ),
        ])
      );
      const list = el("ul", { className: "manifest list-none m-0 p-0" });
      // Track numbers restart on each disc, so a multi-disc release gets
      // a heading per disc.
      const multiDisc = tracks.tracks.some((t) => t.disc_no > 1);
      let disc;
      for (const t of tracks.tracks) {
        if (multiDisc && t.disc_no !== disc) {
          disc = t.disc_no;
          list.appendChild(el("li", { className: "manifest-disc font-sans text-[11px] text-base-content/68 pt-3 pr-1 pb-1 pl-1 border-b border-b-base-300 first:pt-0", text: disc != null ? `Disc ${disc}` : "No disc" }));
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
                el("span", { className: "manifest-no font-sans text-[12px] text-base-content/48 flex-none w-[2em] text-right [.manifest-row.is-playing_&]:text-secondary max-[760px]:[.playlist-row_&]:hidden", text: t.track_no != null ? String(t.track_no) : "—" }),
                el("button", {
                  className: "manifest-play flex-none flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:bg-(--paper-deeper) hover:text-base-content [&[disabled]]:text-base-content/48 [&[disabled]]:cursor-default [&[disabled]:hover]:bg-transparent [.manifest-row.is-playing_&]:text-secondary active:[transform:scale(.94)] pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:hidden",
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
                  className: "manifest-title flex-1 text-left bg-transparent border-0 p-1 -m-1 [font:inherit] text-inherit cursor-pointer [overflow-wrap:anywhere] hover:underline [.manifest-row.is-playing_&]:text-secondary [.manifest-row[data-dim]_&]:text-base-content/48 [.playlist-row-text_&]:flex-none [.playlist-row-text_&]:max-w-full [.manifest-row.is-playing_&]:font-medium max-[760px]:[.playlist-row_&]:text-[17px] max-[760px]:[.playlist-row_&]:leading-[1.25] max-[760px]:[.playlist-row_&]:font-[550] max-[760px]:[.playlist-row_&]:p-0.5 max-[760px]:[.playlist-row_&]:-m-0.5",
                  type: "button",
                  text: t.title || "(untitled)",
                  onclick: () => viewEntry(t.entry_id),
                }),
                el("button", {
                  className: "manifest-queue flex-none flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:bg-(--paper-deeper) hover:text-base-content [&[disabled]]:text-base-content/48 [&[disabled]]:cursor-default [&[disabled]:hover]:bg-transparent aria-expanded:bg-(--paper-deeper) aria-expanded:text-base-content active:[transform:scale(.94)] pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:w-9 max-[760px]:[.playlist-row_&]:min-w-9 max-[760px]:[.playlist-row_&]:h-11 max-[760px]:[.playlist-row_&]:min-h-11 max-[760px]:[.playlist-row_&]:-mr-1.5",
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
                Playlists.addButton("manifest-queue flex-none flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:bg-(--paper-deeper) hover:text-base-content [&[disabled]]:text-base-content/48 [&[disabled]]:cursor-default [&[disabled]:hover]:bg-transparent aria-expanded:bg-(--paper-deeper) aria-expanded:text-base-content active:[transform:scale(.94)] pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:w-9 max-[760px]:[.playlist-row_&]:min-w-9 max-[760px]:[.playlist-row_&]:h-11 max-[760px]:[.playlist-row_&]:min-h-11 max-[760px]:[.playlist-row_&]:-mr-1.5", `Add ${t.title || "track"} to a playlist`, () => [t.entry_id]),
                fullInfoMenu(t),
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
    el("div", { className: "invite error max-w-[520px] mt-[12vh] mr-auto mb-0 ml-auto py-0 px-4 text-center max-[760px]:mt-[8vh] [#view-search_.results:not(:empty)~&]:hidden [&_kbd]:font-sans [&_kbd]:bg-base-200 [&_kbd]:border [&_kbd]:border-base-300 [&_kbd]:py-px [&_kbd]:px-[5px] [&_kbd]:text-[12px]" }, [
      el("p", { className: "lede", text: "Something went wrong." }),
      el("p", { className: "sub", text: message }),
    ])
  );
}

export function showInvite() {
  S.activeId = null;
  S.detailsId = null;
  S.cardEls = null;
  setMode("search");
  for (const btn of resultsEl.querySelectorAll(".result")) {
    btn.setAttribute("aria-selected", "false");
  }
  mainEl.innerHTML = "";
}
