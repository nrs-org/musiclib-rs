// @ts-check
import { S, setRecommendState } from "./state.js";
import { api } from "./api.js";
import { coverUrl } from "./art.js";
import { resultsEl, searchEl, shuffleLibraryBtn, shuffleMixBtn, viewGraphEl } from "./dom.js";
import { graphEditor, graphEmptyEl } from "./graph.js";
import { Ingest } from "./ingest.js";
import { Jobs } from "./jobs.js";
import { LibraryChanges } from "./library-changes.js";
import { goToMode, showDetails, showGraph } from "./modes.js";
import { NowPlaying } from "./now-playing.js";
import { Player, refreshPlayIndicators, refreshPlayerStageVisibility } from "./player.js";
import { queueItem, shuffleLibrary } from "./queue.js";
import { RECOMMEND_BATCH, RECOMMEND_RETRY_MS, Recommend } from "./recommend.js";
import { Remote } from "./remote.js";
import { routeFromUrl } from "./routing.js";
import { runSearch } from "./search.js";
import { Settings } from "./settings.js";
import { Spotify } from "./spotify.js";

document.addEventListener("click", (e) => {
  if (!(e.target instanceof Element)) return;
  const btn = e.target.closest("button[data-mode]");
  if (btn instanceof HTMLElement) {
    goToMode(btn.dataset.mode);
    return;
  }
  const go = e.target.closest("[data-goto]");
  if (go instanceof HTMLElement) {
    goToMode(go.dataset.goto);
    return;
  }
  if (e.target.closest("#player-empty-shuffle")) {
    shuffleLibrary();
    return;
  }
  const tab = e.target.closest("[data-entry-tab]");
  if (tab instanceof HTMLElement) {
    if (tab.dataset.entryTab === "graph") showGraph();
    else showDetails();
    return;
  }
  // The wordmark goes home (what's playing) without a reload.
  const brand = e.target.closest("a.brand");
  if (brand && !e.metaKey && !e.ctrlKey && !e.shiftKey) {
    e.preventDefault();
    goToMode("player");
  }
});

Player.onChange(() => {
  refreshPlayIndicators();
  refreshPlayerStageVisibility();
});

Remote.subscribe(async (s) => {
  if (!s.wants_recommend || s.active_device !== Remote.playHereId) return;
  if (S.recommendInFlight || performance.now() - S.recommendFailedAt < RECOMMEND_RETRY_MS) return;
  setRecommendState({ recommendInFlight: true, recommendFailed: false });
  let failed = false;
  try {
    const d = await Recommend.load();
    const skip = s.queue.map((r) => r.entry_id);
    const tracks = await Recommend.generate(d.auto, RECOMMEND_BATCH, { s, skip, use: "Auto-recommend" });
    if (!tracks.length) throw new Error("nothing to recommend");
    await Remote.command({ type: "recommend", items: tracks.map(queueItem) });
  } catch (err) {
    console.warn("Auto-recommend failed", err);
    failed = true;
  } finally {
    setRecommendState({
      recommendInFlight: false,
      recommendFailed: failed,
      ...(failed ? { recommendFailedAt: performance.now() } : {}),
    });
  }
});

// The now-playing drawer follows the session's current track on every
// device, so a remote can score what another device is playing.
Remote.subscribe((s) => {
  if (s.current) NowPlaying.track(s.current.entry_id, s.current.release_id ?? null);
});

Remote.connect();
// A few mix tracks set aside, so "Shuffle all" has something to play at once.
setTimeout(() => Recommend.warm(), 3000);

// ---------- search ----------

shuffleLibraryBtn.addEventListener("click", shuffleLibrary);

shuffleMixBtn.addEventListener("click", () => {
  goToMode("settings");
  document.getElementById("recommend-settings")?.scrollIntoView({ block: "start" });
});

searchEl.addEventListener("input", () => {
  clearTimeout(S.debounceHandle);
  S.debounceHandle = setTimeout(() => {
    const q = searchEl.value.trim();
    if (S.currentMode === "search" || location.pathname === "/search" || location.pathname === "/") {
      history.replaceState({}, "", q ? `/search?q=${encodeURIComponent(q)}` : "/search");
    }
    runSearch();
  }, 200);
});

document.addEventListener("keydown", (e) => {
  // Only steal "/" as the jump-to-search shortcut when focus isn't already
  // in some other text field — originally just excluded `searchEl` itself,
  // which meant typing a literal "/" (as in a pasted-by-hand URL) into any
  // other input, e.g. the ingest panel's URL field or the Spotify Client ID
  // field, got hijacked mid-keystroke.
  const active = document.activeElement;
  const inTextField = active && (active.tagName === "INPUT" || active.tagName === "TEXTAREA");
  if (e.key === "/" && active !== searchEl && !inTextField) {
    e.preventDefault();
    if (S.currentMode !== "search") goToMode("search");
    searchEl.focus();
    searchEl.select();
  }
});

resultsEl.addEventListener("keydown", (e) => {
  if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
  const rows = Array.from(resultsEl.querySelectorAll(".result"));
  const i = rows.indexOf(document.activeElement);
  if (i === -1) return;
  e.preventDefault();
  const next = e.key === "ArrowDown" ? rows[i + 1] : rows[i - 1];
  if (next) next.focus();
});

viewGraphEl.appendChild(graphEmptyEl);

viewGraphEl.appendChild(graphEditor.section);

graphEditor.section.hidden = true;

LibraryChanges.subscribe(() => {
  S.coverRev = Date.now().toString(36);
  for (const img of document.querySelectorAll('img[src*="/cover?rev="]')) {
    const id = new URL(img.src).pathname.match(/^\/api\/entries\/(\d+)\/cover$/)?.[1];
    if (id) img.src = coverUrl(id);
  }
});

window.addEventListener("popstate", () => routeFromUrl(false));

routeFromUrl(false);

Jobs.init();

Ingest.render();

Settings.render();

Spotify.render();

Spotify.handleRedirect();

// On a phone the mini player opens the Now playing page instead of the
// floating dock.
document.addEventListener(
  "click",
  (e) => {
    if (!(e.target instanceof Element) || !matchMedia("(max-width: 760px)").matches) return;
    if (!e.target.closest("#player-bar-art, #player-bar-title, #player-bar-sub")) return;
    e.stopImmediatePropagation();
    e.preventDefault();
    goToMode("player");
  },
  true
);
