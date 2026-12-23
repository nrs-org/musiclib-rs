// In the native shell, make the shell's service the session's active device
// (see native-bridge.js) and keep this page from also mounting embeds.
import { Backend } from "./backend.js";
import { Native } from "./native-bridge.js";
import { getProviderPreference, getSpotifyEdgeQuality, getSpotifyEdgeStream } from "./prefs.js";
import { Remote } from "./remote.js";

if (Native.available) {
  const serverUrl = () => new URL(Backend.url("/"), location.href).href.replace(/\/+$/, "");
  const configure = () => Native.configure(serverUrl(), getProviderPreference(), getSpotifyEdgeStream(), getSpotifyEdgeQuality());
  configure();
  // The server or the provider order changed: the service follows.
  setInterval(configure, 30_000);
  // Android may have stopped the service while the app was away: start it now.
  document.addEventListener("visibilitychange", () => document.hidden || configure());
  window.addEventListener("nativeplayerneeded", configure);
  window.addEventListener("nativeconfigchange", configure);

  let claimed = false;
  // A server switch must reach the service now, not at the next 30 s tick:
  // until it does the old server's track keeps playing. The new server's
  // session is a fresh one to claim.
  window.addEventListener("backendchange", () => { claimed = false; configure(); });
  let lastTransfer = 0;
  Remote.subscribe((snap) => {
    if (!snap.devices?.some((d) => d.id === Native.deviceId)) return;
    // This page's own device is silent here, so playback landing on it is
    // always wrong: hand it to the native device. Otherwise claim an idle
    // session once per page load, and leave a device the user chose alone.
    // Playing on no device is a play pressed here while the service was away.
    const onPage = snap.active_device === Remote.deviceId;
    const idle = !snap.active_device && (snap.playing || !claimed);
    if (!onPage && !idle) return;
    claimed = true;
    if (performance.now() - lastTransfer < 3000) return;
    lastTransfer = performance.now();
    Remote.command({ type: "transfer", to: Native.deviceId }).catch(() => {});
  });
}
