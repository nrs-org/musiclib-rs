// @ts-check

export const railStatus = document.getElementById("rail-status");

export const resultsEl = document.getElementById("results");

export const searchEl = document.getElementById("search");

// `mainEl` is the Library-mode content area specifically — Graph and
// Player each got their own permanent sibling view once the app grew
// dedicated modes (see `setMode` below); Library-mode functions
// (`viewEntry`/`renderError`/`showInvite`) still just wholesale-replace
// this one, same as before.
export const mainEl = document.getElementById("view-library");

export const modeSwitcherEl = document.getElementById("mode-switcher");

export const viewLibraryEl = mainEl;

export const viewSearchEl = document.getElementById("view-search");
export const viewEntryEl = document.getElementById("view-entry");
export const viewAddEl = document.getElementById("view-add");
export const viewGraphEl = document.getElementById("view-graph");

export const viewPlayerEl = document.getElementById("view-player");

export const viewImportEl = document.getElementById("view-import");

export const viewJobsEl = document.getElementById("view-jobs");

export const viewSettingsEl = document.getElementById("view-settings");
export const viewMaybeSameEl = document.getElementById("view-maybe-same");

export const viewPlaylistsEl = document.getElementById("view-playlists");

export const playerStageWrapEl = document.getElementById("player-stage-wrap");

export const playerStageMountEl = document.getElementById("player-stage-mount");

export const playerStageEmptyEl = document.getElementById("player-stage-empty");

export const shuffleLibraryBtn = document.getElementById("shuffle-library");

export const shuffleMixBtn = document.getElementById("shuffle-mix");
