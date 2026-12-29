// @ts-check
import { searchEl } from "./dom.js";
import { showInvite, viewEntry } from "./entry-view.js";
import { viewGraph } from "./graph.js";
import { Ingest } from "./ingest.js";
import { MaybeSame } from "./maybe-same.js";
import { setMode } from "./modes.js";
import { Playlists } from "./playlists.js";
import { runSearch } from "./search.js";
import { Server } from "./server.js";

/** A link shared to the app (the manifest's `share_target`): the first
 *  http(s) URL in the shared url, text or title (Spotify and YouTube often
 *  put it in the text). It lands on the Add page, filled in and not yet
 *  imported: sharing never starts an import by itself. */
function shareNote(text) {
  const el = document.getElementById("share-note");
  if (!el) return;
  el.textContent = text;
  el.hidden = false;
  clearTimeout(shareNote.timer);
  shareNote.timer = setTimeout(() => (el.hidden = true), 10_000);
}

function receiveShare() {
  const params = new URLSearchParams(location.search);
  let link = null;
  for (const key of ["url", "text", "title"]) {
    link = (params.get(key) || "").match(/https?:\/\/[^\s<>"']+/)?.[0] ?? null;
    if (link) break;
  }
  history.replaceState({}, "", "/add");
  setMode("add");
  if (!link) {
    shareNote("Nothing to import: no link in what was shared.");
    return;
  }
  Server.ready.then(() => {
    if (Server.isEdge()) {
      shareNote("Importing happens on the PC, and it isn't reachable: open the link again when it is.");
      return;
    }
    Ingest.openForEntry(link);
    shareNote("Shared link ready: choose a preset and import.");
  });
}

// ---------- URL routing ----------
//
// `/` and `/search[?q=]`, `/entry/{id}` and `/entry/{id}/graph` (an entry's
// two tabs), `/player`, `/playlists[/{id}]`, `/add`, `/share` and `/settings` are the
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
  } else if (path === "/share") {
    receiveShare();
  } else if (path === "/settings") {
    setMode("settings");
  } else if (path === "/maybe-same") {
    MaybeSame.show(Number(new URLSearchParams(location.search).get("entry")) || null);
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
