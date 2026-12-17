// @ts-check
import { S } from "./state.js";
import { api, setStatus } from "./api.js";
import { playMixBatch } from "./queue.js";
import { el } from "./util.js";

// ---------- shuffle mix: familiar vs new ----------
//
// "Shuffle all" and the auto-recommend top-up draw each batch from two
// pools. Familiar tracks are the ones NRS has scored, directly or through
// an album or artist (`/api/library/nrs-pool`, see `nrs_pool.rs`); new
// tracks come from the server's uniform sampler with the familiar pool
// excluded. The settings decide the split and how NRS scores become draw
// odds; they live in localStorage like this player's other preferences.
// The cooldown reads the server's play log (`/api/plays/last`, see
// `PlayLog`), plus plays noted since it was last read. Without a
// reachable NRS app every batch is new, which is the plain library
// shuffle.
export const ShuffleMix = (() => {
  const SETTINGS_KEY = "shuffle_mix";
  // When "Clear" last reset the cooldown (ms): plays before it are ignored.
  const PLAYS_CLEARED_KEY = "shuffle_mix_plays_cleared";
  const PLAYS_MAX_AGE_MS = 10 * 60 * 1000;
  const POOL_MAX_AGE_MS = 10 * 60 * 1000;
  const SIM_RUNS = 150;
  const TIERS = ["direct", "album", "artist"];
  const TIER_LABEL = { direct: "Scored track", album: "Scored album", artist: "Scored artist", new: "New" };
  const TIER_COLOR = {
    direct: "var(--type-track)",
    album: "var(--type-release)",
    artist: "var(--type-artist)",
  };
  // Cooldown half-life choices in hours: a log-ish scale reads better on
  // one slider than linear hours.
  const HALF_LIVES = [0, 1, 2, 4, 6, 12, 24, 48, 72, 168, 336, 720];
  // A mix profile's settings (see `Recommend`): every profile of type
  // "mix" holds one of these.
  const DEFAULTS = {
    familiar: 0.7,
    directOn: true,
    direct: 1,
    albumOn: true,
    album: 0.6,
    artistOn: true,
    artist: 0.35,
    artistMainOnly: true,
    combine: "max",
    floor: 0,
    basis: "score",
    sharpness: 1.5,
    cooldownHours: 24,
    cooldownStrength: 0.85,
    perSourceCap: 4,
    placement: "spread",
    familiarFirst: true,
  };
  const PRESETS = [
    { id: "comfort", label: "Comfort", values: { familiar: 0.9, direct: 1, album: 0.5, artist: 0.2, sharpness: 2.5, cooldownHours: 12, cooldownStrength: 0.7 } },
    { id: "balanced", label: "Balanced", values: { familiar: 0.7, direct: 1, album: 0.6, artist: 0.35, sharpness: 1.5, cooldownHours: 24, cooldownStrength: 0.85 } },
    { id: "explore", label: "Explore", values: { familiar: 0.4, direct: 1, album: 0.8, artist: 0.6, sharpness: 0.8, cooldownHours: 48, cooldownStrength: 0.95 } },
    { id: "discover", label: "Discover", values: { familiar: 0.1, direct: 1, album: 1, artist: 1, sharpness: 0.5, cooldownHours: 72, cooldownStrength: 1 } },
  ];

  function readJson(key, fallback) {
    try {
      return JSON.parse(localStorage.getItem(key) || "null") ?? fallback;
    } catch {
      return fallback;
    }
  }

  function writeJson(key, value) {
    try {
      localStorage.setItem(key, JSON.stringify(value));
    } catch {}
  }

  /// `saved` as mix settings: every DEFAULTS key, of its type.
  function normalize(saved) {
    const out = { ...DEFAULTS };
    for (const k of Object.keys(DEFAULTS)) {
      if (typeof saved?.[k] === typeof DEFAULTS[k]) out[k] = saved[k];
    }
    return out;
  }

  /// What this browser kept before profiles lived on the server (the mix
  /// settings, plus the old batch size, source split and radio skip
  /// window), for `Recommend`'s one-time migration.
  function legacySettings() {
    return readJson(SETTINGS_KEY, null);
  }

  // The mix profile the settings page is editing (`edit`); until profiles
  // load, this browser's old settings.
  let settings = normalize(readJson(SETTINGS_KEY, {}));
  let onEdit = null;

  /// Points the settings controls at a mix profile's `values`; each
  /// change is handed to `onChange` with the whole new settings.
  function edit(values, onChange) {
    settings = normalize(values);
    onEdit = onChange;
    syncControls();
    schedule();
  }
  // entry id -> last time it started a counted play (ms).
  let plays = {};
  let playsLoadedAt = 0;
  // The old localStorage play log had no durations; it isn't migrated.
  try {
    localStorage.removeItem("shuffle_mix_plays");
  } catch {}

  // The longest cooldown window (two half-lives of the longest choice).
  const PLAYS_WINDOW_MS = 2 * HALF_LIVES[HALF_LIVES.length - 1] * 3.6e6;

  async function loadPlays(force) {
    if (!force && Date.now() - playsLoadedAt < PLAYS_MAX_AGE_MS) return;
    playsLoadedAt = Date.now();
    const since = Math.max(Date.now() - PLAYS_WINDOW_MS, readJson(PLAYS_CLEARED_KEY, 0));
    try {
      const res = await api(`/api/plays/last?since=${Math.floor(since / 1000)}`);
      const loaded = {};
      for (const [id, at] of res.plays) loaded[id] = at * 1000;
      // Keep plays noted here that the server answer may predate.
      for (const [id, at] of Object.entries(plays)) {
        if (!(loaded[id] >= at)) loaded[id] = at;
      }
      plays = loaded;
      schedule();
    } catch {
      playsLoadedAt = 0;
    }
  }

  function set(patch) {
    settings = { ...settings, ...patch };
    onEdit?.(settings);
    syncControls();
    schedule();
  }

  /// A play just became a counted one (see `PlayLog`); the server has it
  /// too, this just doesn't wait for the next `loadPlays`.
  function notePlayed(entryId) {
    plays[entryId] = Date.now();
    schedule();
  }

  // ---- the familiar pool ----

  let pool = null;
  let poolLoadedAt = 0;
  let poolError = null;
  let nrsUrl = null;
  let poolLoading = null;

  function loadPool(refresh = false) {
    const fresh = pool && Date.now() - poolLoadedAt < POOL_MAX_AGE_MS;
    if (fresh && !refresh) return Promise.resolve(pool);
    if (poolLoading && !refresh) return poolLoading;
    poolLoading = (async () => {
      try {
        const res = await api(`/api/library/nrs-pool${refresh ? "?refresh=1" : ""}`);
        nrsUrl = res.nrs_url;
        if (res.available) {
          pool = res.pool;
          poolLoadedAt = Date.now();
          poolError = null;
        } else {
          poolError = res.error || "NRS is unavailable";
        }
      } catch (err) {
        poolError = err.message;
      } finally {
        poolLoading = null;
      }
      schedule();
      return pool;
    })();
    schedule();
    return poolLoading;
  }

  // ---- scores to odds ----

  function lowerBound(sorted, v) {
    let lo = 0;
    let hi = sorted.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (sorted[mid] < v) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  function upperBound(sorted, v) {
    let lo = 0;
    let hi = sorted.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (sorted[mid] <= v) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  // One row per familiar track that any enabled tier reaches: its value
  // (tier weight x NRS score, the strongest or the sum across tiers), the
  // tier and pool source that contributed most, and its draw weight. A
  // source below the score floor doesn't count. `base` is the value's
  // position on the chosen basis in (0, 1]; `w` is `base ^ sharpness`
  // times the cooldown factor `cool`.
  function weigh(s = settings) {
    const counts = { direct: 0, album: 0, artist: 0 };
    if (!pool) return { rows: [], all: [], counts, vmax: 0, sorted: [] };
    const src = pool.sources;
    const best = (indices) => {
      let b = null;
      for (const i of indices) {
        const score = src[i].score;
        if (score >= s.floor && (b === null || score > src[b].score)) b = i;
      }
      return b;
    };
    const all = [];
    for (const track of pool.tracks) {
      const picks = {
        direct: best(track.direct),
        album: best(track.albums),
        artist: best(track.artists.filter(([, main]) => main || !s.artistMainOnly).map(([i]) => i)),
      };
      let value = 0;
      let tier = null;
      let source = null;
      let top = 0;
      for (const k of TIERS) {
        if (picks[k] === null) continue;
        counts[k]++;
        if (!s[`${k}On`] || !(s[k] > 0)) continue;
        const c = src[picks[k]].score * s[k];
        value = s.combine === "sum" ? value + c : Math.max(value, c);
        if (c > top) {
          top = c;
          tier = k;
          source = picks[k];
        }
      }
      if (value > 0) all.push({ track, value, tier, source, base: 0, raw: 0, cool: 1, w: 0 });
    }
    const sorted = all.map((r) => r.value).sort((a, b) => a - b);
    const vmax = sorted.length ? sorted[sorted.length - 1] : 0;
    const now = Date.now();
    for (const r of all) {
      r.base =
        s.basis === "percentile"
          ? (lowerBound(sorted, r.value) + upperBound(sorted, r.value)) / 2 / sorted.length
          : r.value / vmax;
      r.raw = s.sharpness > 0 ? Math.pow(r.base, s.sharpness) : 1;
      const at = plays[r.track.entry_id];
      if (at && s.cooldownHours > 0 && s.cooldownStrength > 0) {
        const ageHours = (now - at) / 3.6e6;
        r.cool = 1 - s.cooldownStrength * Math.pow(2, -ageHours / s.cooldownHours);
      }
      r.w = r.raw * r.cool;
    }
    return { rows: all.filter((r) => r.w > 0), all, counts, vmax, sorted };
  }

  // `k` rows by weight, without replacement (Efraimidis-Spirakis: the
  // largest u^(1/w) wins, compared as log(u)/w), keeping at most
  // `perSourceCap` per album or artist the value came through.
  function drawFamiliar(rows, k, s, skip) {
    if (k <= 0 || !rows.length) return [];
    const keyed = [];
    for (const r of rows) {
      if (skip && skip.has(r.track.entry_id)) continue;
      keyed.push([Math.log(Math.random()) / r.w, r]);
    }
    keyed.sort((a, b) => b[0] - a[0]);
    const perSource = new Map();
    const out = [];
    for (const [, r] of keyed) {
      if (out.length >= k) break;
      if (s.perSourceCap > 0 && r.tier !== "direct") {
        const n = perSource.get(r.source) || 0;
        if (n >= s.perSourceCap) continue;
        perSource.set(r.source, n + 1);
      }
      out.push(r);
    }
    return out;
  }

  function shuffleInPlace(a) {
    for (let i = a.length - 1; i > 0; i--) {
      const j = Math.floor(Math.random() * (i + 1));
      [a[i], a[j]] = [a[j], a[i]];
    }
    return a;
  }

  // Draw order is weight order, so both lists are shuffled first. "Spread"
  // interleaves them at their own even, jittered spacing.
  function arrange(familiar, fresh, s) {
    shuffleInPlace(familiar);
    shuffleInPlace(fresh);
    let out;
    if (s.placement === "spread" && familiar.length && fresh.length) {
      const keyed = [
        ...familiar.map((x, i) => [(i + 0.15 + 0.7 * Math.random()) / familiar.length, x]),
        ...fresh.map((x, i) => [(i + 0.15 + 0.7 * Math.random()) / fresh.length, x]),
      ];
      keyed.sort((a, b) => a[0] - b[0]);
      out = keyed.map(([, x]) => x);
    } else {
      out = shuffleInPlace([...familiar, ...fresh]);
    }
    if (s.familiarFirst) {
      const i = out.findIndex((x) => x.mix !== "new");
      if (i > 0) out.unshift(out.splice(i, 1)[0]);
    }
    return out;
  }

  // Recently started tracks, newest first, within two cooldown half-lives
  // (a day when the cooldown is off): the new sampler skips these.
  function recentPlays(s) {
    return playedWithin((s.cooldownHours > 0 ? 2 * s.cooldownHours : 24) * 3.6e6);
  }

  /// Entries played within the last `windowMs`, most recent first.
  function playedWithin(windowMs) {
    const now = Date.now();
    return Object.entries(plays)
      .filter(([, at]) => now - at < windowMs)
      .sort((a, b) => b[1] - a[1])
      .map(([id]) => Number(id));
  }

  /// Entries played within the last `hours`, most recent first (none
  /// for 0): what a radio profile leaves out.
  async function playedSince(hours) {
    if (!(hours > 0)) return [];
    await loadPlays();
    return playedWithin(hours * 3.6e6);
  }

  /// One batch of `n` queue items (`{entry_id, title, mix}`, `mix` being
  /// the tier or "new"), arranged per the settings. `skip` ids (already
  /// queued) are never drawn.
  /// A batch of `n` from mix settings `s` (by default, the ones being
  /// edited).
  async function generate(n, { skip = [], settings: s = settings } = {}) {
    s = normalize(s);
    await Promise.all([loadPool(), loadPlays()]);
    const skipSet = new Set(skip.map(Number));
    const { rows } = weigh(s);
    const want = pool ? Math.round(n * s.familiar) : 0;
    const familiar = drawFamiliar(rows, want, s, skipSet).map((r) => ({
      entry_id: r.track.entry_id,
      title: r.track.title,
      mix: r.tier,
    }));
    const need = n - familiar.length;
    let fresh = [];
    if (need > 0) {
      const params = new URLSearchParams({ limit: String(need) });
      const exclude = TIERS.filter((t) => s[`${t}On`]).map((t) => (t === "direct" ? "track" : t));
      if (pool && exclude.length) params.set("exclude", exclude.join(","));
      const avoid = [...new Set([...skipSet, ...recentPlays(s)])].slice(0, 400);
      if (avoid.length) params.set("skip", avoid.join(","));
      fresh = (await api(`/api/library/shuffle?${params}`)).tracks.map((t) => ({ ...t, mix: "new" }));
    }
    return arrange(familiar, fresh, s);
  }

  // ---- settings UI ----

  let sectionEl = null;
  const syncers = [];
  let refs = {};
  let renderHandle = null;
  let previewItems = [];
  const PREVIEW_BATCH = 50;

  function syncControls() {
    for (const sync of syncers) sync();
  }

  function schedule() {
    if (!sectionEl || !sectionEl.isConnected) return;
    clearTimeout(renderHandle);
    renderHandle = setTimeout(renderDerived, 90);
  }


  const fmtNum = (n) => Number(n).toLocaleString();
  const fmtHours = (h) => (h === 0 ? "off" : h < 48 ? `${h} h` : `${Math.round(h / 24)} d`);
  const fmtPct = (x) => `${Math.round(x * 100)}%`;

  function slider(key, label, { min, max, step, fmt, hint, values, enabled }) {
    // `values`: the slider walks indices into a fixed list instead.
    const input = el("input", {
      type: "range",
      min: values ? 0 : min,
      max: values ? values.length - 1 : max,
      step: values ? 1 : step,
      "aria-label": label,
    });
    const out = el("output");
    input.oninput = () => set({ [key]: values ? values[Number(input.value)] : Number(input.value) });
    const row = el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
      el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: label }),
      input,
      out,
      hint ? el("span", { className: "mix-hint col-[2_/_-1] text-[12px] text-base-content/48 max-[560px]:col-span-full", text: hint }) : null,
    ]);
    syncers.push(() => {
      const v = settings[key];
      if (values) {
        let i = values.indexOf(v);
        if (i < 0) i = values.findIndex((x) => x >= v);
        input.value = String(i < 0 ? values.length - 1 : i);
      } else {
        input.value = String(v);
      }
      out.textContent = fmt(v);
      if (enabled) input.disabled = !enabled();
    });
    return row;
  }

  function seg(key, options, label) {
    const buttons = options.map(([value, text]) =>
      el("button", { type: "button", className: "btn btn-sm join-item", text, onclick: () => set({ [key]: value }) })
    );
    syncers.push(() => {
      options.forEach(([value], i) => buttons[i].setAttribute("aria-pressed", String(settings[key] === value)));
    });
    return el("span", { className: "join mix-seg [.np-head_&]:flex-1 [.np-head_&]:min-w-0", role: "group", "aria-label": label }, buttons);
  }

  function check(key, label) {
    const box = el("input", { type: "checkbox" });
    box.onchange = () => set({ [key]: box.checked });
    syncers.push(() => {
      box.checked = settings[key];
    });
    return el("label", { className: "cursor-pointer mix-check inline-flex items-center gap-1.5 [&_input]:[accent-color:var(--brass)] [&_input]:m-0" }, [box, el("span", { text: label })]);
  }

  function tierRow(tier, label, extra) {
    const box = el("input", { type: "checkbox", "aria-label": `Use ${label.toLowerCase()}` });
    box.onchange = () => set({ [`${tier}On`]: box.checked });
    const count = el("span", { className: "mix-count font-sans text-[11px] text-base-content/48" });
    refs[`count_${tier}`] = count;
    const input = el("input", { type: "range", min: 0, max: 2, step: 0.05, "aria-label": `${label} weight` });
    input.oninput = () => set({ [tier]: Number(input.value) });
    const out = el("output");
    const row = el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
      el("label", {}, [
        box,
        el("span", { className: "mix-tag inline-block w-[7px] h-[7px] mr-1.5 [vertical-align:1px]", style: `background:${TIER_COLOR[tier]}` }),
        el("span", { text: label }),
        count,
      ]),
      input,
      out,
      extra ? el("span", { className: "mix-hint col-[2_/_-1] text-[12px] text-base-content/48 max-[560px]:col-span-full" }, [extra]) : null,
    ]);
    syncers.push(() => {
      const on = settings[`${tier}On`];
      box.checked = on;
      row.classList.toggle("is-off", !on);
      input.disabled = !on;
      input.value = String(settings[tier]);
      out.textContent = `×${settings[tier].toFixed(2)}`;
    });
    return row;
  }

  function group(title, children) {
    return el("div", { className: "mix-group mt-5.5 [&_h3]:font-sans [&_h3]:text-[11px] [&_h3]:font-medium [&_h3]:tracking-[0] [&_h3]:normal-case [&_h3]:text-base-content/48 [&_h3]:mt-0 [&_h3]:mr-0 [&_h3]:mb-1.5 [&_h3]:ml-0 [&_h3]:pb-1 [&_h3]:border-b [&_h3]:border-b-base-300" }, [el("h3", { text: title }), ...children]);
  }

  function presetMatches(p) {
    return Object.entries(p.values).every(([k, v]) => Math.abs(settings[k] - v) < 1e-9);
  }

  function section() {
    if (sectionEl) {
      schedule();
      return sectionEl;
    }
    const presetButtons = PRESETS.map((p) =>
      el("button", { type: "button", text: p.label, onclick: () => set(p.values) })
    );
    syncers.push(() => {
      PRESETS.forEach((p, i) => presetButtons[i].setAttribute("aria-pressed", String(presetMatches(p))));
    });

    refs.pool = el("div", { className: "mix-pool text-[12px] text-base-content/68 flex items-center gap-2 flex-wrap mt-0 mr-0 mb-3.5 ml-0 [&.is-error]:text-error [&_details]:basis-[100%]" });
    refs.bar = el("div", { className: "mix-bar flex h-4 border border-base-300 bg-base-200 overflow-hidden [&_span]:[transition:flex-grow_120ms_ease-out] [&_span]:min-w-0", role: "img" });
    refs.legend = el("div", { className: "mix-legend flex gap-y-1.5 gap-x-3.5 flex-wrap text-[12px] text-base-content/68 mt-1.5 mr-0 mb-1 ml-0 [&_b]:font-sans [&_b]:font-medium [&_b]:text-base-content" });
    refs.chart = el("div", { className: "mix-chart [&_svg]:block [&_svg]:w-full [&_svg]:h-[120px] [&_svg]:overflow-visible [&_text]:font-sans [&_text]:text-[10px] [&_text]:[fill:var(--ink-faint)]" });
    refs.stats = el("div", { className: "mix-stats grid grid-cols-[repeat(auto-fit,_minmax(140px,_1fr))] gap-2 mt-2.5" });
    refs.held = el("span", { className: "mix-count font-sans text-[11px] text-base-content/48" });
    refs.likely = el("ol", { className: "mix-list list-none m-0 p-0 border border-base-300 [&_li]:grid [&_li]:grid-cols-[1.8em_minmax(0,_1fr)_auto_52px] [&_li]:items-center [&_li]:gap-2 [&_li]:py-[5px] [&_li]:px-[9px] [&_li]:text-[13px] [&_li]:bg-base-200 [&_li]:relative max-[560px]:[&_li]:grid-cols-[1.8em_minmax(0,_1fr)_46px]" });
    refs.preview = el("ol", { className: "mix-list list-none m-0 p-0 border border-base-300 [&_li]:grid [&_li]:grid-cols-[1.8em_minmax(0,_1fr)_auto_52px] [&_li]:items-center [&_li]:gap-2 [&_li]:py-[5px] [&_li]:px-[9px] [&_li]:text-[13px] [&_li]:bg-base-200 [&_li]:relative max-[560px]:[&_li]:grid-cols-[1.8em_minmax(0,_1fr)_46px]", hidden: true });
    refs.playPreview = el("button", {
      className: "btn btn-sm",
      type: "button",
      text: "Play this batch",
      disabled: true,
      onclick: () => previewItems.length && playMixBatch(previewItems),
    });

    sectionEl = el("div", { className: "mix-editor" }, [
      el("div", { className: "mix-head flex items-baseline justify-between gap-3 flex-wrap" }, [
        el("h3", { text: "Mix settings" }),
        el("span", { className: "join mix-seg [.np-head_&]:flex-1 [.np-head_&]:min-w-0", role: "group", "aria-label": "Presets" }, presetButtons),
      ]),
      el("p", {
        className: "sub",
        text:
          "A shuffle mix fills its share with familiar tracks (ones NRS has scored, directly or through an album or artist) and new tracks from the rest of your library.",
      }),
      refs.pool,
      refs.bar,
      refs.legend,
      slider("familiar", "Familiar share", {
        min: 0,
        max: 1,
        step: 0.01,
        fmt: fmtPct,
        hint: "The rest of each batch is new tracks. A small familiar pool tops up with new ones.",
      }),

      group("Where familiar tracks come from", [
        tierRow("direct", "Tracks you scored"),
        tierRow("album", "On albums you scored"),
        tierRow("artist", "By artists you scored", check("artistMainOnly", "Main artist credits only")),
        el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
          el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "Reached more than one way" }),
          el("span", {}, [seg("combine", [["max", "Strongest"], ["sum", "Add up"]], "Combine tiers")]),
          el("span"),
          el("span", {
            className: "mix-hint col-[2_/_-1] text-[12px] text-base-content/48 max-[560px]:col-span-full",
            text: "A track's value is tier weight × NRS score: the strongest tier, or every tier added together.",
          }),
        ]),
        slider("floor", "Ignore scores below", {
          min: 0,
          max: 8,
          step: 0.05,
          fmt: (v) => v.toFixed(2),
          hint: "Scores under this don't make a track familiar.",
        }),
      ]),

      group("How scores become odds", [
        el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
          el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "Rank by" }),
          el("span", {}, [seg("basis", [["score", "NRS score"], ["percentile", "Percentile"]], "Basis")]),
          el("span"),
          el("span", {
            className: "mix-hint col-[2_/_-1] text-[12px] text-base-content/48 max-[560px]:col-span-full",
            text: "Percentile spaces tracks evenly by rank, so a few very high scores don't dominate.",
          }),
        ]),
        slider("sharpness", "Favor top scores", {
          min: 0,
          max: 5,
          step: 0.05,
          fmt: (v) => v.toFixed(2),
          hint: "Odds ∝ value^this. 0: every familiar track equally likely. 1: proportional. Higher: mostly your favorites.",
        }),
        refs.chart,
        refs.stats,
      ]),

      group("Repetition", [
        slider("cooldownHours", "Cooldown half-life", {
          values: HALF_LIVES,
          fmt: (h) => (h === 0 ? "off" : h < 48 ? `${h} h` : `${Math.round(h / 24)} d`),
          hint: "A just-played familiar track's odds recover by half every this long.",
        }),
        slider("cooldownStrength", "Cooldown strength", {
          min: 0,
          max: 1,
          step: 0.01,
          fmt: fmtPct,
          hint: "How far a just-played track's odds drop. 100%: it can't come straight back.",
          enabled: () => settings.cooldownHours > 0,
        }),
        slider("perSourceCap", "Max per album or artist", {
          min: 0,
          max: 20,
          step: 1,
          fmt: (v) => (v === 0 ? "∞" : String(v)),
          hint: "Per batch, for tracks reached through one album or artist. Directly scored tracks aren't capped.",
        }),
        el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
          el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "Play log" }),
          el("span", {}, [refs.held]),
          el("button", {
            className: "btn btn-sm",
            type: "button",
            text: "Clear",
            title: "Reset the cooldown. The play log itself is kept.",
            onclick: () => {
              plays = {};
              writeJson(PLAYS_CLEARED_KEY, Date.now());
              schedule();
            },
          }),
        ]),
      ]),

      group("Order", [
        el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
          el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "New tracks" }),
          el("span", {}, [seg("placement", [["spread", "Spread evenly"], ["random", "Anywhere"]], "Placement")]),
          el("span"),
        ]),
        el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
          el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "Opening track" }),
          el("span", {}, [check("familiarFirst", "Start with a familiar track")]),
          el("span"),
        ]),
      ]),

      group("Most likely familiar picks per batch", [refs.likely]),

      group("Try it", [
        el("div", { className: "mix-actions flex gap-2 flex-wrap my-2.5 mx-0" }, [
          el("button", {
            className: "btn btn-sm",
            type: "button",
            text: "Preview a batch",
            onclick: async () => {
              try {
                previewItems = await generate(PREVIEW_BATCH);
              } catch (err) {
                setStatus(`Couldn't build a batch: ${err.message}`);
                return;
              }
              renderPreview();
            },
          }),
          refs.playPreview,
        ]),
        refs.preview,
      ]),
    ]);
    syncControls();
    loadPool();
    loadPlays(true);
    schedule();
    return sectionEl;
  }

  function whyText(r) {
    const src = pool.sources[r.source];
    if (r.tier === "direct") return `scored ${src.score.toFixed(2)}`;
    return `${r.tier === "album" ? "on" : "by"} ${src.title} · ${src.score.toFixed(2)}`;
  }

  function renderPool() {
    const box = refs.pool;
    box.innerHTML = "";
    box.classList.toggle("is-error", !!poolError && !pool);
    const refresh = el("button", {
      className: "btn btn-sm",
      type: "button",
      text: poolLoading ? "Loading…" : pool ? "Refresh" : "Retry",
      disabled: !!poolLoading,
      onclick: () => loadPool(true),
    });
    if (!pool) {
      box.append(
        el("span", {
          text: poolLoading
            ? "Reading scores from NRS…"
            : `Couldn't read NRS${nrsUrl ? ` at ${nrsUrl}` : ""}: ${poolError}. Shuffles are all new tracks until it's reachable.`,
        }),
        refresh
      );
      return;
    }
    const mins = Math.max(0, Math.round((Date.now() / 1000 - pool.built_at) / 60));
    box.append(
      el("span", {
        text:
          `${fmtNum(pool.nrs_entries)} NRS music entries → ${fmtNum(pool.tracks.length)} playable familiar tracks · ` +
          `read ${mins === 0 ? "just now" : `${mins} min ago`}` +
          (poolError ? ` · last refresh failed: ${poolError}` : ""),
      }),
      refresh
    );
    if (pool.unresolved.length || pool.unplayable) {
      box.append(
        el("details", {}, [
          el("summary", {
            text: [
              pool.unresolved.length ? `${fmtNum(pool.unresolved.length)} NRS entries aren't in this library` : null,
              pool.unplayable ? `${fmtNum(pool.unplayable)} reached tracks have no playable source` : null,
            ]
              .filter(Boolean)
              .join(" · "),
          }),
          el(
            "ul",
            {},
            pool.unresolved.map((u) =>
              el("li", {}, [el("a", { href: u.url, target: "_blank", rel: "noopener", text: u.title || u.nrs_id })])
            )
          ),
        ])
      );
    }
  }

  function renderChart(w) {
    const host = refs.chart;
    const { all, vmax, sorted } = w;
    if (!all.length) {
      host.innerHTML = "";
      return;
    }
    const W = Math.max(280, host.clientWidth || 600);
    const H = 120;
    const pad = { l: 4, r: 4, t: 8, b: 18 };
    const iw = W - pad.l - pad.r;
    const ih = H - pad.t - pad.b;
    const BINS = 40;
    const bins = new Array(BINS).fill(0);
    for (const r of all) bins[Math.min(BINS - 1, Math.floor((r.value / vmax) * BINS))]++;
    const bmax = Math.max(...bins);
    const x = (v) => pad.l + (v / vmax) * iw;
    let rects = "";
    bins.forEach((n, i) => {
      if (!n) return;
      const h = (n / bmax) * ih * 0.9;
      rects += `<rect class="bin [.mix-chart_&]:[fill:var(--paper-deeper)]" x="${(pad.l + (i / BINS) * iw).toFixed(1)}" y="${(pad.t + ih - h).toFixed(1)}" width="${Math.max(1, iw / BINS - 1).toFixed(1)}" height="${h.toFixed(1)}"></rect>`;
    });
    // Relative odds of one pick as a function of value, before cooldown.
    const s = settings;
    const curveAt = (v) => {
      const base =
        s.basis === "percentile"
          ? (lowerBound(sorted, v) + upperBound(sorted, v)) / 2 / sorted.length
          : v / vmax;
      return s.sharpness > 0 ? Math.pow(base, s.sharpness) : 1;
    };
    const pts = [];
    for (let i = 0; i <= 80; i++) {
      const v = (i / 80) * vmax;
      pts.push(`${x(v).toFixed(1)},${(pad.t + ih - curveAt(v) * ih).toFixed(1)}`);
    }
    host.innerHTML =
      `<svg viewBox="0 0 ${W} ${H}" role="img" aria-label="Familiar tracks by value, with the odds curve">` +
      rects +
      `<line class="axis [.mix-chart_&]:[stroke:var(--rail)]" x1="${pad.l}" y1="${pad.t + ih}" x2="${W - pad.r}" y2="${pad.t + ih}"></line>` +
      `<polyline class="curve [.mix-chart_&]:[fill:none] [.mix-chart_&]:[stroke:var(--brass)] [.mix-chart_&]:[stroke-width:1.6]" points="${pts.join(" ")}"></polyline>` +
      `<text x="${pad.l}" y="${H - 4}">0</text>` +
      `<text x="${W - pad.r}" y="${H - 4}" text-anchor="end">value ${vmax.toFixed(2)}</text>` +
      `<text x="${W - pad.r}" y="${pad.t + 2}" text-anchor="end" dominant-baseline="hanging">odds per pick</text>` +
      `</svg>`;
  }

  function stat(value, label) {
    return el("div", { className: "mix-stat border border-base-300 bg-base-200 py-[7px] px-[9px] [&_span]:text-[11px] [&_span]:text-base-content/68 [&_b]:block [&_b]:[font-family:var(--serif)] [&_b]:text-[19px] [&_b]:font-medium [&_b]:leading-[1.2]" }, [el("b", { text: value }), el("span", { text: label })]);
  }

  function renderDerived() {
    if (!sectionEl) return;
    renderPool();
    const s = settings;
    const w = weigh(s);
    for (const t of TIERS) {
      refs[`count_${t}`].textContent = pool ? fmtNum(w.counts[t]) : "–";
    }

    const n = s.batch;
    const want = pool ? Math.round(n * s.familiar) : 0;
    const sim = { hits: new Map(), tiers: { direct: 0, album: 0, artist: 0 } };
    if (want > 0 && w.rows.length) {
      for (let i = 0; i < SIM_RUNS; i++) {
        for (const r of drawFamiliar(w.rows, want, s)) {
          sim.hits.set(r, (sim.hits.get(r) || 0) + 1);
          sim.tiers[r.tier]++;
        }
      }
    }
    const per = Object.fromEntries(TIERS.map((t) => [t, sim.tiers[t] / SIM_RUNS]));
    const familiarCount = TIERS.reduce((a, t) => a + per[t], 0);
    const newCount = n - familiarCount;

    refs.bar.innerHTML = "";
    for (const t of TIERS) {
      if (per[t] > 0) refs.bar.append(el("span", { style: `flex-grow:${per[t]};background:${TIER_COLOR[t]}` }));
    }
    if (newCount > 0) refs.bar.append(el("span", { className: "mix-new [background:repeating-linear-gradient(135deg,_var(--ink-faint)_0_1.5px,_transparent_1.5px_5px)]", style: `flex-grow:${newCount}` }));
    refs.bar.setAttribute(
      "aria-label",
      `Per batch of ${n}: ${Math.round(familiarCount)} familiar, ${Math.round(newCount)} new`
    );
    refs.legend.innerHTML = "";
    for (const t of TIERS) {
      refs.legend.append(
        el("span", {}, [
          el("span", { className: "mix-swatch inline-block w-[9px] h-[9px] mr-[5px] [vertical-align:0]", style: `background:${TIER_COLOR[t]}` }),
          document.createTextNode(`${TIER_LABEL[t]} `),
          el("b", { text: per[t].toFixed(per[t] < 10 ? 1 : 0) }),
        ])
      );
    }
    refs.legend.append(
      el("span", {}, [
        el("span", { className: "mix-swatch mix-new [background:repeating-linear-gradient(135deg,_var(--ink-faint)_0_1.5px,_transparent_1.5px_5px)] inline-block w-[9px] h-[9px] mr-[5px] [vertical-align:0]" }),
        document.createTextNode("New "),
        el("b", { text: newCount.toFixed(newCount < 10 ? 1 : 0) }),
      ]),
      el("span", { text: `per ${n}-track batch` })
    );

    renderChart(w);

    // Effective pool: exp(entropy) of one pick's distribution, i.e. the
    // size of a uniform pool that's as unpredictable.
    let total = 0;
    for (const r of w.rows) total += r.w;
    let entropy = 0;
    for (const r of w.rows) {
      const p = r.w / total;
      if (p > 0) entropy -= p * Math.log(p);
    }
    const effective = w.rows.length ? Math.exp(entropy) : 0;
    const byWeight = w.rows.map((r) => r.w).sort((a, b) => b - a);
    const topN = Math.max(1, Math.round(byWeight.length * 0.1));
    const topShare = total ? byWeight.slice(0, topN).reduce((a, b) => a + b, 0) / total : 0;
    const held = w.all.filter((r) => r.cool < 0.5).length;
    const distinct = sim.hits.size;
    refs.stats.innerHTML = "";
    refs.stats.append(
      stat(fmtNum(w.rows.length), "familiar tracks eligible"),
      stat(`≈ ${fmtNum(Math.round(effective))}`, "effective pool (as varied as a uniform pool this size)"),
      stat(fmtPct(topShare), "of the odds go to the top 10%"),
      stat(
        fmtNum(distinct),
        `different familiar tracks across ${SIM_RUNS} simulated batches`
      )
    );
    const logged = Object.keys(plays).length;
    refs.held.textContent = `${fmtNum(logged)} tracks played recently · ${fmtNum(held)} familiar tracks under half odds from cooldown`;

    const likely = [...sim.hits.entries()].sort((a, b) => b[1] - a[1]).slice(0, 15);
    refs.likely.innerHTML = "";
    if (!likely.length) {
      refs.likely.append(
        el("li", {}, [el("span"), el("span", { className: "t", text: pool ? "No familiar picks with these settings." : "No NRS scores loaded." })])
      );
    }
    likely.forEach(([r, hits], i) => {
      const p = hits / SIM_RUNS;
      refs.likely.append(
        el("li", {}, [
          el("span", { className: "n", text: String(i + 1) }),
          el("span", { className: "t" }, [
            el("span", { className: "mix-tag inline-block w-[7px] h-[7px] mr-1.5 [vertical-align:1px]", style: `background:${TIER_COLOR[r.tier]}` }),
            document.createTextNode(r.track.title || `#${r.track.entry_id}`),
          ]),
          el("span", { className: "why [.mix-list_&]:text-[11px] [.mix-list_&]:text-base-content/68 [.mix-list_&]:max-w-[240px] [.mix-list_&]:overflow-hidden [.mix-list_&]:text-ellipsis [.mix-list_&]:whitespace-nowrap max-[560px]:[.mix-list_&]:hidden", text: whyText(r) }),
          el("span", { className: "p", text: fmtPct(p) }),
          el("span", { className: "meter [.mix-list_&]:absolute [.mix-list_&]:left-0 [.mix-list_&]:bottom-0 [.mix-list_&]:h-0.5 [.mix-list_&]:bg-primary [.mix-list_&]:opacity-60", style: `width:${(p * 100).toFixed(1)}%` }),
        ])
      );
    });
  }

  function renderPreview() {
    const list = refs.preview;
    list.innerHTML = "";
    list.hidden = !previewItems.length;
    refs.playPreview.disabled = !previewItems.length;
    previewItems.forEach((item, i) => {
      list.append(
        el("li", {}, [
          el("span", { className: "n", text: String(i + 1) }),
          el("span", { className: "t" }, [
            el("span", { className: `mix-tag${item.mix === "new" ? " mix-new" : ""} inline-block w-[7px] h-[7px] mr-1.5 [vertical-align:1px]`, style: item.mix === "new" ? "" : `background:${TIER_COLOR[item.mix]}` }),
            document.createTextNode(item.title || `#${item.entry_id}`),
          ]),
          el("span", { className: "why [.mix-list_&]:text-[11px] [.mix-list_&]:text-base-content/68 [.mix-list_&]:max-w-[240px] [.mix-list_&]:overflow-hidden [.mix-list_&]:text-ellipsis [.mix-list_&]:whitespace-nowrap max-[560px]:[.mix-list_&]:hidden", text: TIER_LABEL[item.mix] }),
          el("span"),
        ])
      );
    });
  }

  return { generate, notePlayed, section, edit, normalize, legacySettings, playedSince, PRESETS, fmtHours, TIER_LABEL };
})();
