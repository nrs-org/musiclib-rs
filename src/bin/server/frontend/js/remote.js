// @ts-check
import { Backend } from "./backend.js";
import { api, postJson } from "./api.js";
import { LiveEvents } from "./live.js";
import { Native } from "./native-bridge.js";

// ---------- remote: this tab as one device of the server's single
// playback session ----------
//
// Like Spotify Connect: the queue, what's playing, position and volume
// live on the server (playback.rs, docs/plan-single-user-player.md), not
// here. Every open tab is a *device* subscribed to the session's SSE
// feed; at most one is *active* and actually mounts the embed, and every
// other one is a remote control showing the same state. Controls are
// commands to the server (`command`), and the active device reports what
// its embed really did (`report`).
/** How long a tapped control shows as pending before giving up on a snapshot. */
const PENDING_MS = 6000;

export const Remote = (() => {
  const DEVICE_KEY = "playback_device_id";
  // Taken out of sessionStorage on load and put back on `pagehide`: a
  // reload keeps its id (and so picks the session back up, see
  // `PlaybackHub::connect`), while a duplicated tab, which copies
  // sessionStorage, finds nothing there and mints its own.
  let deviceId = null;
  try {
    deviceId = sessionStorage.getItem(DEVICE_KEY);
    sessionStorage.removeItem(DEVICE_KEY);
  } catch {}
  if (!deviceId) {
    // `crypto.randomUUID` needs a secure context, which a phone hitting
    // the server by LAN IP isn't; `getRandomValues` works everywhere.
    deviceId = Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, "0")).join("");
  }
  window.addEventListener("pagehide", () => {
    try {
      sessionStorage.setItem(DEVICE_KEY, deviceId);
    } catch {}
  });
  // This page load: the same on every EventSource reconnect, so a
  // dropped connection (a network change) resumes playing, while a
  // reload, with a new one, picks the session back up paused.
  const pageId = Array.from(crypto.getRandomValues(new Uint8Array(8)), (b) => b.toString(16).padStart(2, "0")).join("");

  function deviceName() {
    const ua = navigator.userAgent;
    const browser = /Edg\//.test(ua)
      ? "Edge"
      : /Firefox\//.test(ua)
        ? "Firefox"
        : /Chrome\//.test(ua)
          ? "Chrome"
          : /Safari\//.test(ua)
            ? "Safari"
            : "Browser";
    const os = /Android/.test(ua)
      ? "Android"
      : /iPhone|iPad/.test(ua)
        ? "iOS"
        : /Mac OS X/.test(ua)
          ? "macOS"
          : /Windows/.test(ua)
            ? "Windows"
            : /Linux/.test(ua)
              ? "Linux"
              : "";
    return os ? `${browser} on ${os}` : browser;
  }

  const listeners = [];
  let snapshot = null;
  // The last snapshot the server really sent. `snapshot` may run ahead of it
  // by a guess (see `command`): on a slow link a tap should show its effect
  // now, not a round trip later.
  let confirmed = null;
  const pendingEls = new Set();
  let pendingTimer = 0;
  const emit = (snap) => {
    for (const fn of listeners) fn(snap);
  };
  const clearPending = () => {
    for (const e of pendingEls) e.removeAttribute("data-pending");
    pendingEls.clear();
    clearTimeout(pendingTimer);
  };

  function connect() {
    // encodeURIComponent, not URLSearchParams: the latter writes spaces
    // as `+`, which the server's `parse_query` (plain percent-decoding)
    // keeps literally. The feed reconnects on its own (`LiveEvents`),
    // re-registering this device each time.
    LiveEvents.open(
      `/api/playback/events?device_id=${encodeURIComponent(deviceId)}&name=${encodeURIComponent(deviceName())}&page=${pageId}`,
      {
        onmessage: (e) => {
          let snap;
          try {
            snap = JSON.parse(e.data);
          } catch {
            return;
          }
          confirmed = snapshot = snap;
          clearPending();
          emit(snap);
        },
      }
    );
  }

  /**
   * Sends a command. `opts.el` is marked `data-pending` until the server's
   * next snapshot (or `PENDING_MS`) so the tap visibly registered;
   * `opts.predict(snapshot)` returns the snapshot the command should
   * produce, shown at once and replaced by the server's own when it
   * arrives (or put back if the command fails or nothing comes).
   */
  function command(cmd, opts = {}) {
    const { el, predict } = opts;
    if (el) {
      el.setAttribute("data-pending", "");
      pendingEls.add(el);
    }
    if (predict && snapshot) {
      snapshot = predict({ ...snapshot });
      emit(snapshot);
    }
    clearTimeout(pendingTimer);
    const revert = () => {
      clearPending();
      if (confirmed && snapshot !== confirmed) {
        snapshot = confirmed;
        emit(snapshot);
      }
    };
    pendingTimer = window.setTimeout(revert, PENDING_MS);
    return postJson("/api/playback/command", { device_id: deviceId, ...cmd }).catch((err) => {
      revert();
      throw err;
    });
  }

  function report(fields) {
    return fetch(Backend.url("/api/playback/report"), {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ device_id: deviceId, ...fields }),
    }).catch(() => {});
  }

  // The device "play here" means. In the native shell the page itself is a
  // silent remote and the shell's service plays (native-device.js).
  const playHereId = Native.available ? Native.deviceId : deviceId;

  return {
    deviceId,
    playHereId,
    connect,
    command,
    report,
    subscribe: (fn) => listeners.push(fn),
    get snapshot() {
      return snapshot;
    },
  };
})();
