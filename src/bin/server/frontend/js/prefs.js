// @ts-check
import { PLATFORM_COLOR } from "./consts.js";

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
