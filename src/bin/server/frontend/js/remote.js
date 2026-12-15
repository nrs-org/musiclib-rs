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
          snapshot = snap;
          for (const fn of listeners) fn(snap);
        },
      }
    );
  }

  function command(cmd) {
    return postJson("/api/playback/command", { device_id: deviceId, ...cmd });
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
