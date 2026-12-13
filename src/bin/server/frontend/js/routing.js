// @ts-check
import { searchEl } from "./dom.js";
import { showInvite, viewEntry } from "./entry-view.js";
import { viewGraph } from "./graph.js";
import { setMode } from "./modes.js";
import { Playlists } from "./playlists.js";
import { runSearch } from "./search.js";

// ---------- URL routing ----------
//
// `/` and `/search[?q=]`, `/entry/{id}` and `/entry/{id}/graph` (an entry's
// two tabs), `/player`, `/playlists[/{id}]`, `/add` and `/settings` are the
// client-side routes. The server serves the identical SPA shell for all of
// them (see library.rs `route`); everything past that is client-side. The
// old `/graph/{id}`, `/import` and `/jobs` still land in the right place.
export function routeFromUrl(push) {
  const path = location.pathname;
  let m;
  if ((m = path.match(/^\/entry\/(\d+)\/graph$/)) || (m = path.match(/^\/graph\/(\d+)$/))) {
    viewGraph(Number(m[1]), { push });
  } else if ((m = path.match(/^\/entry\/(\d+)$/))) {
    viewEntry(Number(m[1]), { push });
  } else if (path === "/player") {
    setMode("player");
  } else if ((m = path.match(/^\/playlists\/(\d+)$/))) {
    Playlists.show(Number(m[1]), { push });
  } else if (path === "/playlists") {
    Playlists.showIndex({ push });
  } else if (path === "/add" || path === "/import" || path === "/jobs") {
    if (path !== "/add") history.replaceState({}, "", "/add");
    setMode("add");
  } else if (path === "/settings") {
    setMode("settings");
  } else if (path === "/search") {
    const q = new URLSearchParams(location.search).get("q") || "";
    showInvite();
    if (q !== searchEl.value) searchEl.value = q;
    runSearch();
  } else {
    // The home page is what's playing.
    setMode("player");
  }
}
