// @ts-check
import { showInvite, viewEntry } from "./entry-view.js";
import { viewGraph } from "./graph.js";
import { setMode } from "./modes.js";
import { Playlists } from "./playlists.js";

// ---------- URL routing ----------
//
// `/entry/{id}`, `/graph`, `/graph/{id}`, `/player`, and
// `/playlists[/{id}]` are the
// client-side routes besides `/` — reading them on load means an F5 (or a
// shared link) lands back on the mode/entry you were looking at instead of
// always resetting to the empty invite screen. The server serves the
// identical SPA shell for all of them (see player.rs `handles`/`route`);
// everything past that is client-side.
export function routeFromUrl(push) {
  const path = location.pathname;
  let m;
  if ((m = path.match(/^\/entry\/(\d+)$/))) {
    viewEntry(Number(m[1]), { push });
  } else if ((m = path.match(/^\/graph\/(\d+)$/))) {
    viewGraph(Number(m[1]), { push });
  } else if (path === "/graph") {
    setMode("graph");
  } else if (path === "/player") {
    setMode("player");
  } else if ((m = path.match(/^\/playlists\/(\d+)$/))) {
    Playlists.show(Number(m[1]), { push });
  } else if (path === "/playlists") {
    Playlists.showIndex({ push });
  } else if (path === "/import") {
    setMode("import");
  } else if (path === "/jobs") {
    setMode("jobs");
  } else if (path === "/settings") {
    setMode("settings");
  } else {
    showInvite();
  }
}
