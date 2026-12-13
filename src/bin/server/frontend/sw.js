// Minimal service worker: makes the player installable and caches only the
// static shell (css/js/fonts). API calls, audio and everything else go
// straight to the network.
const CACHE = "musiclib-shell-v3";

self.addEventListener("install", () => self.skipWaiting());

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener("fetch", (event) => {
  const req = event.request;
  const url = new URL(req.url);
  if (req.method !== "GET" || url.origin !== location.origin) return;
  // A page load (any route of the single-page app) falls back to the cached
  // shell, so the hosted app opens even with no server reachable.
  if (req.mode === "navigate") {
    const shell = () =>
      fetch("/index.html").then((res) => {
        if (res.ok) {
          const copy = res.clone();
          caches.open(CACHE).then((c) => c.put("/index.html", copy));
        }
        return res;
      });
    event.respondWith(
      fetch(req)
        // A route the host doesn't know (a static host without a
        // single-page fallback): the app's own router handles it.
        .then((res) => (res.status === 404 ? shell() : res))
        .then((res) => {
          if (res.ok && res.headers.get("content-type")?.includes("text/html")) {
            const copy = res.clone();
            caches.open(CACHE).then((c) => c.put("/index.html", copy));
          }
          return res;
        })
        .catch(() => caches.match("/index.html").then((hit) => hit || Response.error())),
    );
    return;
  }
  if (!url.pathname.startsWith("/assets/") || req.headers.has("range")) return;
  // Network first so edits show up; the cache is the offline fallback.
  event.respondWith(
    fetch(req)
      .then((res) => {
        if (res.ok) {
          const copy = res.clone();
          caches.open(CACHE).then((c) => c.put(req, copy));
        }
        return res;
      })
      .catch(() => caches.match(req).then((hit) => hit || Response.error())),
  );
});
