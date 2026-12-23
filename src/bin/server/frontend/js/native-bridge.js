// The page's side of the native-app contract (docs/native-architecture.md).
//
// In the Android/iOS shell the *native service* is the playback device: it
// resolves streams, plays them and advances the server's queue by itself, so
// playback doesn't depend on this page staying alive. The page is a remote
// control. All it tells the shell is where the server is, and which device
// id the service should use. In a browser `available` is false.

export const Native = {
  get available() {
    return !!(window.MusiclibNative || window.webkit?.messageHandlers?.musiclib);
  },

  /// This install's native playback device id: stable, so the server keeps
  /// seeing one device across page loads.
  get deviceId() {
    try {
      let id = localStorage.getItem("native_device_id");
      if (!id) {
        id = "native-" + Array.from(crypto.getRandomValues(new Uint8Array(6)), (b) => b.toString(16).padStart(2, "0")).join("");
        localStorage.setItem("native_device_id", id);
      }
      return id;
    } catch {
      return "native-fallback";
    }
  },

  /// Tells the shell which server to play from (`serverUrl`, absolute),
  /// this device's provider order (Settings), and whether/at what quality to
  /// stream Spotify audio from the edge server instead of using App Remote.
  configure(serverUrl, providerOrder, spotifyEdgeStream = true, spotifyEdgeQuality = "160k") {
    const json = JSON.stringify({
      cmd: "configure",
      serverUrl,
      deviceId: this.deviceId,
      providerOrder,
      spotifyEdgeStream,
      spotifyEdgeQuality,
    });
    if (window.MusiclibNative) window.MusiclibNative.send(json); // Android
    else window.webkit?.messageHandlers?.musiclib?.postMessage(json); // iOS
  },
};
