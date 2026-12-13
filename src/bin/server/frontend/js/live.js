// @ts-check
import { Backend } from "./backend.js";

// ---------- import mode: dedicated "add a song" screen — POST
// /api/ingest, then poll GET /api/jobs/:id ----------
//
// The webapp's own import affordance, an alternative to the `import` CLI:
// submits a URL (plus a fetch-options depth preset, from GET
// /api/fetch-options) to the server, which runs it through the exact same
// fetch/flush/dedup pipeline as a background job (see player.rs `ingest`).
// Jobs are tracked client-side only (`jobs`, newest first) — a page reload
// loses the list, same as every other bit of client-side-only UI state in
// this app — and each job polls its own status independently, so queuing
// several imports back-to-back shows all of their progress at once rather
// than serializing them in the UI (the server itself still processes one
// connection at a time — see main.rs's single-threaded `LocalSet` — so
// "independent" here is about polling, not actual concurrency). Lives in
// its own permanent `#view-import` container (see the mode-switching
// section above) precisely so that polling keeps running while you're
// looking at Library/Graph/Player instead — mirrors how Player's dock
// survives a mode switch.
// ---------- live feeds: SSE that survives network changes ----------
//
// EventSource retries by itself only when it sees the connection fail. A
// wifi change or a laptop waking from sleep often leaves a half-open
// socket instead: no error and no data, ever. Some failures (Chrome's
// ERR_NETWORK_CHANGED, an error status from a restarting server) close it
// for good. So every feed is watched: the server sends a `ping` event
// every 15 s (`PING` in jobs_api.rs), and a feed that has been silent for
// STALE_MS, or that the browser closed, is replaced by a fresh one, as is
// every feed when the network comes back. The replacement opens before
// the old one closes, so the server never sees this device gone.
export const LiveEvents = (() => {
  const STALE_MS = 40_000;
  const RETRY_MIN_MS = 1000;
  const RETRY_MAX_MS = 30_000;
  const feeds = new Set();

  function open(url, { onopen, onmessage, onerror } = {}) {
    let source = null;
    let lastSeen = 0;
    let retryMs = RETRY_MIN_MS;
    let retryTimer = null;

    function connect() {
      clearTimeout(retryTimer);
      retryTimer = null;
      lastSeen = Date.now();
      const old = source;
      const s = (source = new EventSource(Backend.url(url)));
      if (old) old.close();
      const live = () => s === source;
      s.onopen = () => {
        if (!live()) return;
        lastSeen = Date.now();
        retryMs = RETRY_MIN_MS;
        onopen?.();
      };
      s.onmessage = (e) => {
        if (!live()) return;
        lastSeen = Date.now();
        onmessage?.(e);
      };
      s.addEventListener("ping", () => {
        if (live()) lastSeen = Date.now();
      });
      s.onerror = () => {
        if (!live()) return;
        onerror?.();
        // CONNECTING means the browser is already retrying.
        if (s.readyState === EventSource.CLOSED && !retryTimer) {
          retryTimer = setTimeout(connect, retryMs);
          retryMs = Math.min(retryMs * 2, RETRY_MAX_MS);
        }
      };
    }

    feeds.add({
      check() {
        if (retryTimer || Date.now() - lastSeen < STALE_MS) return;
        onerror?.();
        connect();
      },
      reconnect: connect,
    });
    connect();
  }

  const checkAll = () => feeds.forEach((f) => f.check());
  // Timers in a background tab may run only once a minute; that only
  // delays a reconnect, since `lastSeen` comes from the events.
  setInterval(checkAll, 5000);
  document.addEventListener("visibilitychange", () => document.hidden || checkAll());
  window.addEventListener("online", () => feeds.forEach((f) => f.reconnect()));
  // The app moved to another server (`Backend`): every feed follows.
  window.addEventListener("backendchange", () => feeds.forEach((f) => f.reconnect()));
  window.addEventListener("pageshow", (e) => e.persisted && feeds.forEach((f) => f.reconnect()));
  return { open };
})();
