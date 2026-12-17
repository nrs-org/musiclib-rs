// @ts-check
// Which server the app talks to.
//
// Served by musiclib itself the app is same-origin and nothing here does
// anything: `url(path)` returns `path` unchanged. The hosted build (a static
// copy on another origin, see scripts/build-hosted.py) carries
// `<meta name="musiclib-hosted">`; it calls one of the configured servers
// directly from the browser, in preference order (the PC first, the
// always-on edge after it), and moves to the next one when the current one
// stops answering. Servers are entered in the app, kept per browser, never in
// the deployed files. Each one must list this origin in
// `MUSICLIB_CORS_ORIGINS`.
const LIST_KEY = "backends";
const LAST_KEY = "backend_last";
// A probe over the app's embedded tailnet node costs ~5 round trips (proxy auth,
// TCP, TLS, HTTP) at ~250 ms each on mobile data: 2.5 s was too tight.
const PROBE_MS = 8000;
// The first probe of a session may be the first packet over a fresh tailnet
// path (the app's embedded node just started): that takes several seconds.
const FIRST_PROBE_MS = 12_000;
const WATCH_MS = 15_000;

/** @typedef {{ name: string, url: string }} Server */

export const Backend = (() => {
  const hosted = !!document.querySelector('meta[name="musiclib-hosted"]');

  /** @returns {Server[]} */
  function load() {
    try {
      const raw = JSON.parse(localStorage.getItem(LIST_KEY) || "[]");
      if (Array.isArray(raw)) {
        return raw
          .filter((b) => b && typeof b.url === "string" && b.url)
          .map((b) => ({ name: String(b.name || b.url), url: clean(b.url) }));
      }
    } catch {}
    return [];
  }
  const clean = (/** @type {string} */ u) => u.trim().replace(/\/+$/, "");

  let servers = load();
  // Starts from the one that worked last time, so nothing waits on a probe.
  let active = (() => {
    try {
      const last = localStorage.getItem(LAST_KEY);
      if (last && servers.some((b) => b.url === last)) return last;
    } catch {}
    return servers[0]?.url ?? "";
  })();
  /** @type {Map<string, boolean>} */
  const up = new Map();
  /** Why the last probe of a server failed, for the Servers list. */
  /** @type {Map<string, string>} */
  const errors = new Map();
  let preferredBack = false;
  let firstCheck = true;

  const emit = (/** @type {string} */ type) => window.dispatchEvent(new CustomEvent(type));

  /** `path` for the active server: `/api/...` gets its origin in front. */
  function url(path) {
    if (!hosted || typeof path !== "string" || !path.startsWith("/")) return path;
    return active + path;
  }

  async function probe(/** @type {string} */ base, ms = PROBE_MS) {
    const ctl = new AbortController();
    const timer = setTimeout(() => ctl.abort(), ms);
    try {
      const res = await fetch(base + "/api/capabilities", { signal: ctl.signal, cache: "no-store" });
      if (!res.ok) errors.set(base, `answered ${res.status}`);
      else errors.delete(base);
      return res.ok;
    } catch (err) {
      errors.set(
        base,
        ctl.signal.aborted
          ? "no answer in time"
          : "blocked or unreachable (VPN on? address right? site allowed on that server?)"
      );
      return false;
    } finally {
      clearTimeout(timer);
    }
  }

  function use(/** @type {string} */ base, notify = true) {
    if (base === active) return;
    active = base;
    preferredBack = false;
    try { localStorage.setItem(LAST_KEY, base); } catch {}
    if (notify) {
      emit("backendchange");
      emit("backendstate");
    }
  }

  /** Probes every server; moves to the first one up if the active one is not. */
  async function check() {
    if (!hosted || !servers.length) return;
    const results = await Promise.all(servers.map(async (b) => [b.url, await probe(b.url, firstCheck ? FIRST_PROBE_MS : PROBE_MS)]));
    for (const [base, ok] of results) up.set(base, ok);
    const first = servers[0].url;
    if (!up.get(active)) {
      const next = servers.find((b) => up.get(b.url));
      if (next) use(next.url);
    } else if (active !== first && up.get(first)) {
      // The preferred server is up while another one serves. At start-up,
      // or with nothing loaded in the player, move back to it; otherwise
      // offer it, and don't take over mid-song.
      if (firstCheck || !document.body.classList.contains("has-player")) use(first);
      else preferredBack = true;
    } else {
      preferredBack = false;
    }
    firstCheck = false;
    emit("backendstate");
  }

  /** A request failed at the network level: look for a working server now. */
  let checking = false;
  function failed() {
    if (!hosted || checking) return;
    checking = true;
    check().finally(() => { checking = false; });
  }

  function save(/** @type {Server[]} */ list) {
    servers = list.map((b) => ({ name: b.name || b.url, url: clean(b.url) })).filter((b) => b.url);
    try { localStorage.setItem(LIST_KEY, JSON.stringify(servers)); } catch {}
    const keep = servers.some((b) => b.url === active);
    if (!keep) active = servers[0]?.url ?? "";
    emit("backendchange");
    emit("backendstate");
    check();
  }

  if (hosted && servers.length) {
    check();
    setInterval(check, WATCH_MS);
    window.addEventListener("online", check);
  }

  return {
    hosted,
    url,
    failed,
    check,
    save,
    use: (/** @type {string} */ base) => use(base),
    get servers() { return servers; },
    get active() { return active; },
    isUp: (/** @type {string} */ base) => up.get(base),
    error: (/** @type {string} */ base) => errors.get(base),
    get preferredBack() { return preferredBack; },
    needsSetup: () => hosted && !servers.length,
  };
})();
