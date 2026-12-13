// @ts-check
import { S } from "./state.js";
import { api } from "./api.js";
import { coverUrl } from "./art.js";
import { modeSwitcherEl, resultsEl, searchEl, shuffleLibraryBtn, shuffleMixBtn, viewGraphEl } from "./dom.js";
import { graphEditor, graphEmptyEl } from "./graph.js";
import { Ingest } from "./ingest.js";
import { Jobs } from "./jobs.js";
import { LibraryChanges } from "./library-changes.js";
import { goToMode } from "./modes.js";
import { NowPlaying } from "./now-playing.js";
import { Player, refreshPlayIndicators, refreshPlayerStageVisibility } from "./player.js";
import { queueItem, shuffleLibrary } from "./queue.js";
import { RECOMMEND_BATCH, RECOMMEND_RETRY_MS, Recommend } from "./recommend.js";
import { Remote } from "./remote.js";
import { routeFromUrl } from "./routing.js";
import { RAIL_COLLAPSED_KEY, appEl, railToggle, runSearch, setRailCollapsed } from "./search.js";
import { Settings } from "./settings.js";
import { Spotify } from "./spotify.js";

modeSwitcherEl.addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-mode]");
  if (!btn) return;
  goToMode(btn.dataset.mode);
});

Player.onChange(() => {
  refreshPlayIndicators();
  refreshPlayerStageVisibility();
});

Remote.subscribe(async (s) => {
  if (!s.wants_recommend || s.active_device !== Remote.deviceId) return;
  if (S.recommendInFlight || performance.now() - S.recommendFailedAt < RECOMMEND_RETRY_MS) return;
  S.recommendInFlight = true;
  try {
    const d = await Recommend.load();
    const skip = s.queue.map((r) => r.entry_id);
    const tracks = await Recommend.generate(d.auto, RECOMMEND_BATCH, { s, skip, use: "Auto-recommend" });
    if (!tracks.length) throw new Error("nothing to recommend");
    await Remote.command({ type: "recommend", items: tracks.map(queueItem) });
  } catch (err) {
    console.warn("Auto-recommend failed", err);
    S.recommendFailedAt = performance.now();
  } finally {
    S.recommendInFlight = false;
  }
});

// The now-playing drawer follows the session's current track on every
// device, so a remote can score what another device is playing.
Remote.subscribe((s) => {
  if (s.current) NowPlaying.track(s.current.entry_id, s.current.release_id ?? null);
});

Remote.connect();

// ---------- search ----------

shuffleLibraryBtn.addEventListener("click", shuffleLibrary);

shuffleMixBtn.addEventListener("click", () => {
  goToMode("settings");
  document.getElementById("recommend-settings")?.scrollIntoView({ block: "start" });
});

try { if (localStorage.getItem(RAIL_COLLAPSED_KEY) === "1") setRailCollapsed(true); } catch {}

railToggle.addEventListener("click", () => {
  setRailCollapsed(!appEl.classList.contains("rail-collapsed"));
});

searchEl.addEventListener("input", () => {
  clearTimeout(S.debounceHandle);
  S.debounceHandle = setTimeout(runSearch, 200);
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
    if (appEl.classList.contains("rail-collapsed")) setRailCollapsed(false);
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
