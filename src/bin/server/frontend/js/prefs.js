// @ts-check
import { PLATFORM_COLOR } from "./consts.js";
import { Native } from "./native-bridge.js";

// ---------- playback source preference ----------
//
// When a track is playable from more than one source, the player mounts
// whichever comes first in this order (`sortByProviderPreference`, used by
// `Player.mountEngine`) — configured from Settings mode. Persisted per
// browser (localStorage), unlike the shared playback session: each device
// knows best what it can play (its own Spotify connection, say), and only
// the active device picks a source. `PLATFORM_COLOR`'s keys are this
// app's current universe of known providers; that list is expected to grow
// (more direct-playback backends), so a stored preference that predates a
// new one just doesn't mention it — `sortByProviderPreference` sorts any
// provider absent from the list after every provider present in it, rather
// than erroring or ignoring the whole preference.
export const PROVIDER_PREFERENCE_KEY = "provider_preference";

export function getProviderPreference() {
  try {
    const raw = JSON.parse(localStorage.getItem(PROVIDER_PREFERENCE_KEY) || "null");
    if (Array.isArray(raw) && raw.every((p) => typeof p === "string")) return raw;
  } catch {}
  return Object.keys(PLATFORM_COLOR);
}

export function setProviderPreference(list) {
  try {
    localStorage.setItem(PROVIDER_PREFERENCE_KEY, JSON.stringify(list));
  } catch {}
}

// ---------- providers allowed on this device ----------
//
// A phone's player keeps running with the screen off, but only a source the
// OS lets play in the background keeps going: Spotify's own session does,
// while a YouTube, SoundCloud or Niconico embed is frozen with the page and
// the notification's next/previous then do nothing. So touch devices
// default to Spotify only; anywhere else every provider is allowed. A track
// with no allowed source is skipped (an explicit pick from the source
// switcher still plays). Per browser, like the order above.
export const ALLOWED_PROVIDERS_KEY = "allowed_providers";

/** The stored allow-list, or the default: Spotify on touch devices, `null` (everything) elsewhere. */
export function getAllowedProviders() {
  try {
    const raw = JSON.parse(localStorage.getItem(ALLOWED_PROVIDERS_KEY) || "null");
    if (Array.isArray(raw) && raw.every((p) => typeof p === "string")) return raw;
  } catch {}
  return matchMedia("(pointer: coarse)").matches ? ["spotify"] : null;
}

export function setAllowedProviders(list) {
  try {
    localStorage.setItem(ALLOWED_PROVIDERS_KEY, JSON.stringify(list));
  } catch {}
}

export function isProviderAllowed(provider) {
  const allowed = getAllowedProviders();
  return !allowed || allowed.includes(provider);
}

// Smart transitions: tracks that follow each other on an album (the
// server's `run_ahead`) play from Spotify together when they all can,
// and Spotify moves from one to the next itself, with no gap. Per
// browser, like the provider order it overrides.
export const SMART_TRANSITIONS_KEY = "smart_transitions";

export function getSmartTransitions() {
  try {
    return localStorage.getItem(SMART_TRANSITIONS_KEY) !== "off";
  } catch {
    return true;
  }
}

export function setSmartTransitions(on) {
  try {
    localStorage.setItem(SMART_TRANSITIONS_KEY, on ? "on" : "off");
  } catch {}
}

// Video mirror: while another device plays a YouTube track, this screen
// shows a muted copy of its video. Streaming it costs battery and data, so
// it is off by default in the Android app (the audio plays natively there)
// and on elsewhere. Per browser.
export const MIRROR_VIDEO_KEY = "mirror_video";

export function getMirrorVideo() {
  try {
    const v = localStorage.getItem(MIRROR_VIDEO_KEY);
    if (v === "on") return true;
    if (v === "off") return false;
  } catch {}
  return !Native.available;
}

export function setMirrorVideo(on) {
  try {
    localStorage.setItem(MIRROR_VIDEO_KEY, on ? "on" : "off");
  } catch {}
  document.dispatchEvent(new Event("mirrorvideochange"));
}

// Edge Spotify stream: play Spotify tracks as an Ogg/Opus (or FLAC) HTTP
// stream from the edge server's Soloist daemon instead of controlling the
// Spotify app via App Remote (Android) or using the Web Playback SDK (web).
// On by default when the server advertises `spotify_stream`.
export const SPOTIFY_EDGE_STREAM_KEY = "spotify_edge_stream";

export function getSpotifyEdgeStream() {
  try {
    return localStorage.getItem(SPOTIFY_EDGE_STREAM_KEY) !== "off";
  } catch {
    return true;
  }
}

export function setSpotifyEdgeStream(on) {
  try {
    localStorage.setItem(SPOTIFY_EDGE_STREAM_KEY, on ? "on" : "off");
  } catch {}
  window.dispatchEvent(new Event("nativeconfigchange"));
}

export const SPOTIFY_EDGE_QUALITY_KEY = "spotify_edge_quality";
export const SPOTIFY_EDGE_QUALITIES = [
  ["96k", "Opus 96 kbps (~45 MB/hr)"],
  ["128k", "Opus 128 kbps (~60 MB/hr)"],
  ["160k", "Opus 160 kbps (~75 MB/hr)"],
  ["256k", "Opus 256 kbps (~120 MB/hr)"],
  ["flac", "FLAC lossless (~400 MB/hr, no re-encode)"],
];

export function getSpotifyEdgeQuality() {
  try {
    const v = localStorage.getItem(SPOTIFY_EDGE_QUALITY_KEY);
    if (v && SPOTIFY_EDGE_QUALITIES.some(([id]) => id === v)) return v;
  } catch {}
  // Browsers wait for 32 KB before they play: 1.8 s of a 160 kbps stream,
  // which arrives in real time at first, but next to nothing of FLAC.
  return Native.available ? "160k" : "flac";
}

export function setSpotifyEdgeQuality(quality) {
  if (!SPOTIFY_EDGE_QUALITIES.some(([id]) => id === quality)) return;
  try {
    localStorage.setItem(SPOTIFY_EDGE_QUALITY_KEY, quality);
  } catch {}
  window.dispatchEvent(new Event("nativeconfigchange"));
}

export function sortByProviderPreference(sources) {
  const order = getProviderPreference();
  const rank = (provider) => {
    const idx = order.indexOf(provider);
    return idx === -1 ? order.length : idx;
  };
  return sources
    .map((s, i) => ({ s, i }))
    .sort((a, b) => rank(a.s.provider) - rank(b.s.provider) || a.i - b.i)
    .map(({ s }) => s);
}
