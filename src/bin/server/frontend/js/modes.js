// @ts-check
import { S } from "./state.js";
import { playerStageMountEl, searchEl, viewAddEl, viewEntryEl, viewGraphEl, viewLibraryEl, viewPlayerEl, viewPlaylistsEl, viewSearchEl, viewSettingsEl } from "./dom.js";
import { viewEntry } from "./entry-view.js";
import { viewGraph } from "./graph.js";
import { Jobs } from "./jobs.js";
import { Player, refreshPlayerStageVisibility } from "./player.js";
import { Playlists } from "./playlists.js";

// The pages. An entry is one page with two tabs, so "library" (its
// details) and "graph" are modes of the `entry` page, not pages of their own.
const PAGES = {
  search: viewSearchEl,
  entry: viewEntryEl,
  player: viewPlayerEl,
  playlists: viewPlaylistsEl,
  add: viewAddEl,
  settings: viewSettingsEl,
};

export function pageOf(mode) {
  return mode === "library" || mode === "graph" ? "entry" : mode;
}

/** A short fade on the page that just appeared (skipped for reduced motion).
 *  Opacity only: no movement, so nothing shifts while content renders. */
function enter(page) {
  if (matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  const el = PAGES[page];
  if (el.classList.contains("page-enter")) return; // already fading in
  el.classList.add("page-enter");
  el.addEventListener("animationend", () => el.classList.remove("page-enter"), { once: true });
}

let shownPage = null;

export function setMode(mode) {
  const page = pageOf(mode);
  const from = shownPage;
  shownPage = page;
  S.currentMode = mode;
  for (const [name, el] of Object.entries(PAGES)) el.hidden = name !== page;
  viewLibraryEl.hidden = mode === "graph";
  viewGraphEl.hidden = mode !== "graph";
  for (const tab of viewEntryEl.querySelectorAll("[data-entry-tab]")) {
    const on = tab.dataset.entryTab === (mode === "graph" ? "graph" : "details");
    tab.setAttribute("aria-selected", String(on));
  }
  // An entry belongs to the section you found it through.
  const section = page === "entry" ? "search" : page;
  for (const btn of document.querySelectorAll("[data-mode]")) {
    btn.setAttribute("aria-pressed", String(btn.dataset.mode === section));
  }
  document.body.dataset.page = page;
  document.body.dataset.tab = mode === "graph" ? "graph" : "details";
  if (page === "add") Jobs.render();
  Player.setStageMode(page === "player", playerStageMountEl);
  if (page === "player") refreshPlayerStageVisibility();
  if (page !== "entry" || !S.keepScroll) window.scrollTo(0, 0);
  if (from !== null && from !== page) enter(page);
}

/** The entry page's Details tab: reuses what's rendered when it's current. */
export function showDetails() {
  const id = S.activeId;
  if (id == null) return;
  if (S.detailsId === id) {
    history.pushState({ entryId: id }, "", `/entry/${id}`);
    setMode("library");
  } else {
    viewEntry(id);
  }
}

/** The entry page's Graph tab. */
export function showGraph() {
  const id = S.activeId;
  if (id == null) return;
  if (S.graphActiveId === id) {
    history.pushState({ graphEntryId: id }, "", `/entry/${id}/graph`);
    setMode("graph");
  } else {
    viewGraph(id);
  }
}

export function goToMode(mode) {
  if (mode === "search") {
    const q = searchEl.value.trim();
    history.pushState({}, "", q ? `/search?q=${encodeURIComponent(q)}` : "/search");
    setMode("search");
    // On a phone, focusing would pop the keyboard over the page on every
    // visit to Search; the user taps the field when they want to type.
    if (!matchMedia("(max-width: 760px), (pointer: coarse)").matches) searchEl.focus();
  } else if (mode === "player") {
    history.pushState({}, "", "/player");
    setMode("player");
  } else if (mode === "playlists") {
    Playlists.open();
  } else if (mode === "add") {
    history.pushState({}, "", "/add");
    setMode("add");
  } else if (mode === "settings") {
    history.pushState({}, "", "/settings");
    setMode("settings");
  }
}
