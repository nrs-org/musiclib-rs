// @ts-check
import { api } from "./api.js";
import { showInvite } from "./entry-view.js";

// Which server this is: the PC's, or the always-on edge copy, which
// hides what only the PC can do and says how fresh its copy is.
export const Server = (() => {
  const note = document.getElementById("edge-note");
  let edge = false;
  let discord = false;
  let creditEdits = false;
  let ingest = false;
  let spotifyStream = false;

  function ago(seconds) {
    const s = Math.max(0, Date.now() / 1000 - seconds);
    if (s < 90) return "just now";
    if (s < 90 * 60) return `${Math.round(s / 60)} min ago`;
    if (s < 36 * 3600) return `${Math.round(s / 3600)} h ago`;
    return `${Math.round(s / 86400)} d ago`;
  }

  async function refresh() {
    let caps;
    try {
      caps = await api("/api/capabilities");
    } catch {
      return;
    }
    edge = caps.server === "edge";
    discord = edge && caps.discord_sdk === true;
    creditEdits = caps.credit_edits === true;
    ingest = caps.ingest === true;
    spotifyStream = caps.spotify_stream === true;
    document.documentElement.dataset.server = caps.server || "primary";
    if (!edge) return;
    const pending = caps.pending_ops ?? 0;
    const synced = caps.snapshot ? `synced ${ago(caps.snapshot.swapped_at)}` : "no library yet";
    note.textContent = `Always-on copy · ${synced}${pending ? ` · ${pending} edit${pending === 1 ? "" : "s"} waiting for the PC` : ""}`;
    note.dataset.pending = String(pending);
    note.title =
      "This server plays from a copy of the PC's library while the PC is off. Plays, playlists and preferences made here reach the PC at its next sync; importing and curation happen on the PC.";
    note.hidden = false;
    if (location.pathname === "/import" || location.pathname === "/jobs") showInvite();
  }

  const ready = refresh();
  window.addEventListener("backendchange", refresh);
  setInterval(refresh, 60_000);
  return { ready, isEdge: () => edge, hasDiscord: () => discord, creditEdits: () => creditEdits, canIngest: () => ingest, spotifyStream: () => spotifyStream };
})();
