// @ts-check
import { S } from "./state.js";
import { modeSwitcherEl, playerStageMountEl, viewGraphEl, viewImportEl, viewJobsEl, viewLibraryEl, viewPlayerEl, viewPlaylistsEl, viewSettingsEl } from "./dom.js";
import { viewEntry } from "./entry-view.js";
import { viewGraph } from "./graph.js";
import { Jobs } from "./jobs.js";
import { Player, refreshPlayerStageVisibility } from "./player.js";
import { Playlists } from "./playlists.js";

export function setMode(mode) {
  S.currentMode = mode;
  viewLibraryEl.hidden = mode !== "library";
  viewGraphEl.hidden = mode !== "graph";
  viewPlayerEl.hidden = mode !== "player";
  viewImportEl.hidden = mode !== "import";
  viewJobsEl.hidden = mode !== "jobs";
  if (mode === "jobs") Jobs.render();
  viewSettingsEl.hidden = mode !== "settings";
  viewPlaylistsEl.hidden = mode !== "playlists";
  for (const btn of modeSwitcherEl.querySelectorAll("button[data-mode]")) {
    btn.setAttribute("aria-pressed", String(btn.dataset.mode === mode));
  }
  Player.setStageMode(mode === "player", playerStageMountEl);
  if (mode === "player") refreshPlayerStageVisibility();
}

export function goToMode(mode) {
  if (mode === "library") {
    const entryId = (S.currentMode === "graph" && S.graphActiveId) || S.activeId;
    if (entryId) viewEntry(entryId);
    else {
      history.pushState({}, "", "/");
      setMode("library");
    }
  } else if (mode === "graph") {
    if (S.graphActiveId) viewGraph(S.graphActiveId);
    else {
      history.pushState({}, "", "/graph");
      setMode("graph");
    }
  } else if (mode === "player") {
    history.pushState({}, "", "/player");
    setMode("player");
  } else if (mode === "playlists") {
    Playlists.open();
  } else if (mode === "import") {
    history.pushState({}, "", "/import");
    setMode("import");
  } else if (mode === "jobs") {
    history.pushState({}, "", "/jobs");
    setMode("jobs");
  } else if (mode === "settings") {
    history.pushState({}, "", "/settings");
    setMode("settings");
  }
}
