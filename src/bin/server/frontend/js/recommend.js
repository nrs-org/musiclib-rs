// @ts-check
import { Backend } from "./backend.js";
import { S } from "./state.js";
import { api, postJson, setStatus } from "./api.js";
import { shuffleLibraryBtn, shuffleMixBtn } from "./dom.js";
import { svgIcon } from "./icons.js";
import { Player } from "./player.js";
import { apportion, interleave, radioSeeds } from "./queue.js";
import { Remote } from "./remote.js";
import { ShuffleMix } from "./shuffle-mix.js";
import { el } from "./util.js";

// ---------- recommendation profiles ----------
//
// What auto-recommend and "Shuffle all" draw from, kept on the server
// (`recommend_profiles.rs`) so every device shares them. A profile is a
// named source of tracks with its own settings:
// - "mix": a shuffle mix (`ShuffleMix` settings);
// - "spotify", "ytmusic", "youtube": a radio of what's playing (see
//   `radio.rs`), skipping tracks played within `skipHours`, with the
//   radio's options (`import`, `signedIn`, `related`, `fallback`);
// - "blend": other profiles in proportions (`parts`), blends included, as
//   long as no blend ends up inside itself.
// The document's `auto` names the profile auto-recommend uses, `shuffle`
// the one "Shuffle all" plays (`shuffleBatch` tracks at a time).
//
// Edits apply here at once and reach the server after a short pause;
// when another device saved first (409), they're applied again on top of
// its version.
export const Recommend = (() => {
  const PATH = "/api/recommend/profiles";
  const MAX_AGE_MS = 30 * 1000;
  const SAVE_DELAY_MS = 500;
  const RADIO_SKIP_HOURS = [0, 1, 3, 6, 12, 24, 48, 72, 168, 336, 720];
  const TYPES = {
    mix: "Shuffle mix",
    spotify: "Spotify radio",
    ytmusic: "YouTube Music radio",
    youtube: "YouTube mix",
    blend: "Blend",
  };
  const RADIO_DEFAULTS = {
    spotify: { skipHours: 48, import: true },
    ytmusic: { skipHours: 48, import: true, signedIn: true, fallback: true },
    youtube: { skipHours: 48, import: true, signedIn: true, related: true },
  };
  const PALETTE = [
    "var(--brass)",
    "var(--verdigris)",
    "var(--type-artist)",
    "var(--danger)",
    "var(--type-release-group)",
    "var(--type-release)",
    "var(--type-track)",
    "var(--ink-soft)",
  ];

  let doc = null;
  let loadedAt = 0;
  let loading = null;
  let pending = []; // edits not yet saved, oldest first
  let saveTimer = null;
  let saving = null;

  const newId = () => `p_${Date.now().toString(36)}${Math.random().toString(36).slice(2, 7)}`;
  const byId = (d, id) => d?.profiles.find((p) => p.id === id) ?? null;

  function normalizeSettings(type, v) {
    if (type === "mix") return ShuffleMix.normalize(v);
    if (type === "blend") {
      const parts = Array.isArray(v?.parts) ? v.parts : [];
      return {
        parts: parts
          .filter((pt) => typeof pt?.profile === "string")
          .map((pt) => ({ profile: pt.profile, share: Math.max(0, Number(pt.share) || 0) })),
      };
    }
    const out = { ...RADIO_DEFAULTS[type] };
    for (const k of Object.keys(out)) if (typeof v?.[k] === typeof out[k]) out[k] = v[k];
    return out;
  }

  function normalizeDoc(d) {
    const profiles = (Array.isArray(d?.profiles) ? d.profiles : [])
      .filter((p) => p && typeof p.id === "string" && TYPES[p.type])
      .map((p) => ({
        id: p.id,
        name: String(p.name || TYPES[p.type]),
        type: p.type,
        settings: normalizeSettings(p.type, p.settings),
      }));
    const ids = new Set(profiles.map((p) => p.id));
    for (const p of profiles) {
      if (p.type !== "blend") continue;
      const seen = new Set();
      p.settings.parts = p.settings.parts.filter(
        (pt) => ids.has(pt.profile) && pt.profile !== p.id && !seen.has(pt.profile) && seen.add(pt.profile)
      );
    }
    const pick = (id) => (ids.has(id) ? id : profiles[0]?.id ?? null);
    return {
      revision: Number(d?.revision) || 0,
      auto: pick(d?.auto),
      shuffle: pick(d?.shuffle),
      shuffleBatch: Math.min(300, Math.max(20, Math.round(Number(d?.shuffleBatch) || 100))),
      profiles,
    };
  }

  /// The first document, from what this browser kept before profiles
  /// lived on the server: its mix, the three radios with its radio skip
  /// window, and a blend of the four in its source split.
  function migrate() {
    const legacy = ShuffleMix.legacySettings() || {};
    const mix = { id: newId(), name: "Shuffle mix", type: "mix", settings: ShuffleMix.normalize(legacy) };
    const skipHours = typeof legacy.radioSkipHours === "number" ? legacy.radioSkipHours : 48;
    const radios = ["spotify", "ytmusic", "youtube"].map((type) => ({
      id: newId(),
      name: TYPES[type],
      type,
      settings: { ...RADIO_DEFAULTS[type], skipHours },
    }));
    let shares = { mix: 0.25, spotify: 0.25, ytmusic: 0.25, youtube: 0.25 };
    if (legacy.sources && "ytmusic" in legacy.sources) shares = legacy.sources;
    else if (typeof legacy.spotifyShare === "number" && legacy.spotifyShare !== 0.5) {
      shares = { mix: 1 - legacy.spotifyShare, spotify: legacy.spotifyShare, ytmusic: 0, youtube: 0 };
    }
    const blend = {
      id: newId(),
      name: "Auto-recommend",
      type: "blend",
      settings: {
        parts: [mix, ...radios].map((p) => ({ profile: p.id, share: Number(shares[p.type]) || 0 })),
      },
    };
    return {
      revision: 0,
      auto: blend.id,
      shuffle: mix.id,
      shuffleBatch: typeof legacy.batch === "number" ? legacy.batch : 100,
      profiles: [mix, ...radios, blend],
    };
  }

  /// The profiles document, fetched again once it's older than
  /// MAX_AGE_MS (unless edits are on their way to the server).
  async function load(force = false) {
    const busy = pending.length || saving;
    if (doc && (busy || (!force && Date.now() - loadedAt < MAX_AGE_MS))) return doc;
    loading ??= (async () => {
      try {
        const d = await api(PATH);
        if (pending.length || saving) return doc;
        if (Array.isArray(d.profiles)) {
          doc = normalizeDoc(d);
        } else {
          doc = normalizeDoc(migrate());
          pending.push(() => {});
          scheduleSave(0);
        }
        loadedAt = Date.now();
        notify(true);
        return doc;
      } finally {
        loading = null;
      }
    })();
    return loading;
  }

  /// Applies `mutate` (which edits a document in place) here at once and
  /// saves it shortly. `structural`: the profile list or its names
  /// changed, so the settings page redraws.
  function change(mutate, structural = false) {
    if (!doc) return;
    pending.push(mutate);
    mutate(doc);
    doc = normalizeDoc(doc);
    notify(structural);
    scheduleSave(SAVE_DELAY_MS);
  }

  function scheduleSave(delay) {
    clearTimeout(saveTimer);
    saveTimer = setTimeout(save, delay);
  }

  async function save() {
    if (saving) {
      scheduleSave(SAVE_DELAY_MS);
      return;
    }
    if (!pending.length) return;
    const edits = pending;
    pending = [];
    saving = (async () => {
      for (let attempt = 0; ; attempt++) {
        const res = await fetch(Backend.url(PATH), {
          method: "PUT",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(doc),
        });
        const value = await res.json().catch(() => ({}));
        if (res.ok) {
          doc.revision = value.revision;
          loadedAt = Date.now();
          return;
        }
        if (res.status === 409 && attempt < 3) {
          // Another device saved first: our edits again, on its version.
          const base = normalizeDoc(value.current);
          for (const edit of [...edits, ...pending]) edit(base);
          doc = normalizeDoc(base);
          notify(true);
          continue;
        }
        throw new Error(value.message || res.statusText);
      }
    })();
    try {
      await saving;
    } catch (err) {
      setStatus(`Couldn't save the recommendation profiles: ${err.message}`);
    } finally {
      saving = null;
    }
  }

  // ---------- generating ----------

  /// A batch of `n` from profile `id`: `s` is the playback snapshot the
  /// radios take their seeds from; `skip`, entries to leave out; `use`,
  /// what it's for ("Auto-recommend"). Each track carries its `origin`:
  /// the use and the profiles it came through, and a detail (the mix
  /// tier, the radio's seed), which the player view shows.
  async function generate(id, n, { s = Remote.snapshot, skip = [], use = null } = {}) {
    const d = await load();
    // Every radio of this run imports through one job (`batch`), sent
    // once the run is done.
    const batch = crypto.randomUUID();
    try {
      return await produce(d, id, n, { s, skip: [...skip], path: [], names: use ? [use] : [], batch });
    } finally {
      postJson("/api/radio/flush", { batch }).catch(() => {});
    }
  }

  async function produce(d, id, n, ctx) {
    const p = byId(d, id);
    if (!p || n <= 0 || ctx.path.includes(id)) return [];
    const names = [...ctx.names, p.name].filter((name, i, all) => name !== all[i - 1]);
    if (p.type === "mix") {
      const tracks = await ShuffleMix.generate(n, { skip: ctx.skip, settings: p.settings });
      return tracks.map((t) => ({ ...t, origin: { path: names, detail: ShuffleMix.TIER_LABEL[t.mix] ?? null } }));
    }
    if (p.type === "blend") return blend(d, p, n, { ...ctx, path: [...ctx.path, id], names });
    // A radio that can't answer (Soloist down, the edge without one) falls
    // back to the shuffle mix, so the queue keeps going. Inside a blend the
    // other parts take its share instead (`blend`).
    return radio(p, n, { ...ctx, names }).catch((err) => {
      const mix = ctx.path.length ? null : d.profiles.find((q) => q.type === "mix");
      if (!mix) throw err;
      console.warn(`Radio profile "${p.name}" failed; using "${mix.name}"`, err);
      return produce(d, mix.id, n, ctx);
    });
  }

  /// A blend's batch: each part's share of `n`. The parts are asked all at
  /// once, each for the whole batch, so the batch waits for the slowest
  /// part, not for all of them in turn. Their answers are then taken in
  /// order, each skipping what the ones before picked; a part that comes
  /// up short leaves the rest to the parts that delivered in full, biggest
  /// share first, from what they had to spare. The parts' tracks are
  /// spread through each other.
  async function blend(d, p, n, ctx) {
    const parts = p.settings.parts.filter((pt) => pt.share > 0 && byId(d, pt.profile));
    if (!parts.length) return [];
    const total = parts.reduce((sum, pt) => sum + pt.share, 0);
    const counts = apportion(Object.fromEntries(parts.map((pt, i) => [i, pt.share / total])), n);
    const spare = await Promise.all(
      parts.map((pt) =>
        produce(d, pt.profile, n, { ...ctx, skip: [...ctx.skip] }).catch((err) => {
          console.warn(`Recommendation profile "${byId(d, pt.profile)?.name}" failed`, err);
          return [];
        }),
      ),
    );
    const lists = parts.map(() => []);
    const taken = new Set(ctx.skip);
    const take = (i, k) => {
      let added = 0;
      while (added < k && spare[i].length) {
        const t = spare[i].shift();
        if (taken.has(t.entry_id)) continue;
        taken.add(t.entry_id);
        lists[i].push(t);
        added++;
      }
      return added;
    };
    for (let i = 0; i < parts.length; i++) if (counts[i] > 0) take(i, counts[i]);
    let short = n - lists.reduce((sum, l) => sum + l.length, 0);
    const byShare = parts.map((_, i) => i).sort((a, b) => parts[b].share - parts[a].share);
    for (const i of byShare) {
      if (short <= 0) break;
      if (lists[i].length < counts[i]) continue;
      short -= take(i, short);
    }
    return interleave(...lists);
  }

  /// A radio profile's batch, as `{entry_id}`s: none when nothing seeds
  /// it (only YouTube Music, with its Supermix fallback, goes without).
  async function radio(p, n, { s, skip, names, batch }) {
    const seeds = s ? radioSeeds(s) : [];
    if (!seeds.length && !(p.type === "ytmusic" && p.settings.fallback)) return [];
    const recent = await ShuffleMix.playedSince(p.settings.skipHours).catch(() => []);
    const body = {
      seeds,
      skip: [...new Set([...skip, ...recent])].slice(0, 400),
      limit: n,
      batch,
      options: {
        signed_in: p.settings.signedIn ?? true,
        import: p.settings.import,
        related: p.settings.related ?? true,
        fallback: p.settings.fallback ?? true,
      },
    };
    let res;
    if (p.type === "spotify") {
      // A harvest takes the account's playback, this tab's Spotify engine
      // included: take it back once the station has been read.
      const resume = await Player.holdSpotify();
      try {
        res = await postJson("/api/radio/spotify", body);
      } finally {
        if (resume && res?.harvested !== false) resume();
      }
    } else {
      res = await postJson(`/api/radio/${p.type}`, body);
    }
    if (!res?.seed) return [];
    const origin = { path: names, detail: radioDetail(p.type, res.seed, s) };
    // The YouTube playlist the radio is, passed on with each play of it
    // to the history it belongs to (`youtube_history.rs`).
    const history = { youtube: "youtube", ytmusic: "music" }[p.type];
    if (history && res.seed.playlist_id) origin.youtube_list = { id: res.seed.playlist_id, history };
    // Tracks just saved as stubs play the URL the radio named; the server
    // also follows that URL if their import merges the entry away.
    const stubUrl = new Map((res.tracks ?? []).filter((t) => t.stub).map((t) => [t.entry_id, t.track.url]));
    return res.entries.map((entry_id) => ({ entry_id, origin, play_source: stubUrl.get(entry_id) ?? null }));
  }

  /// What a radio answer was seeded by, in words.
  function radioDetail(type, seed, s) {
    const titleOf = (id) =>
      (s?.current?.entry_id === id ? s.current.title : (s?.queue ?? []).find((r) => r.entry_id === id)?.title) ||
      `#${id}`;
    if (seed.entry_id == null) return seed.title || "your mix"; // the YouTube Music Supermix
    if (type === "youtube") return seed.title || `Mix - ${titleOf(seed.entry_id)}`;
    if (type === "ytmusic") return `radio of ${titleOf(seed.entry_id)}`;
    return `station of ${titleOf(seed.entry_id)}`;
  }

  // ---------- settings page ----------

  let root = null;
  let selected = null;
  let account = null; // the YouTube account, for radio profiles' text

  /// Whether blend `from` reaches profile `to` through its parts.
  function reaches(d, from, to, seen = new Set()) {
    if (from === to) return true;
    if (seen.has(from)) return false;
    seen.add(from);
    const p = byId(d, from);
    return p?.type === "blend" && p.settings.parts.some((pt) => reaches(d, pt.profile, to, seen));
  }

  function summary(d, p) {
    const s = p.settings;
    if (p.type === "mix") return `${Math.round(s.familiar * 100)}% familiar · cooldown ${ShuffleMix.fmtHours(s.cooldownHours)}`;
    if (p.type === "blend") {
      const total = s.parts.reduce((sum, pt) => sum + pt.share, 0) || 1;
      return s.parts.map((pt) => `${byId(d, pt.profile)?.name} ${Math.round((pt.share / total) * 100)}%`).join(" · ") || "empty";
    }
    const bits = [];
    if (p.type !== "spotify") bits.push(s.signedIn ? "signed in" : "signed out");
    bits.push(s.skipHours ? `skips plays from the last ${ShuffleMix.fmtHours(s.skipHours)}` : "repeats allowed");
    if (!s.import) bits.push("library only");
    return bits.join(" · ");
  }

  function notify(structural) {
    renderRail();
    if (structural && root?.isConnected) render();
  }

  function section() {
    root ??= el("div", { className: "settings-section recommend-settings [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0", id: "recommend-settings" });
    render();
    load(true).catch((err) => setStatus(`Couldn't load the recommendation profiles: ${err.message}`));
    api("/api/youtube/account")
      .then((a) => {
        account = a;
        if (root.isConnected) render();
      })
      .catch(() => {});
    return root;
  }

  function render() {
    root.replaceChildren(
      el("p", {
        className: "sub",
        text: "Profiles are sources of tracks: a shuffle mix, a radio of what's playing, or a blend of other profiles in proportions. Auto-recommend and Shuffle all each draw from one.",
      })
    );
    if (!doc) {
      root.appendChild(el("p", { className: "sub", text: "Loading…" }));
      return;
    }
    const d = doc;
    if (!byId(d, selected)) selected = d.auto;

    const options = (current) =>
      d.profiles.map((p) => {
        const o = el("option", { value: p.id, text: p.name });
        o.selected = p.id === current;
        return o;
      });
    const autoSel = el("select", { "aria-label": "Auto-recommend profile" }, options(d.auto));
    autoSel.onchange = () => change((x) => (x.auto = autoSel.value), true);
    const shuffleSel = el("select", { "aria-label": "Shuffle all profile" }, options(d.shuffle));
    shuffleSel.onchange = () => change((x) => (x.shuffle = shuffleSel.value), true);
    const batch = el("input", { type: "number", min: "20", max: "300", step: "10", "aria-label": "Shuffle all batch size" });
    batch.value = String(d.shuffleBatch);
    batch.onchange = () => change((x) => (x.shuffleBatch = Number(batch.value)), true);
    root.appendChild(
      el("div", { className: "profile-uses flex flex-wrap gap-y-2.5 gap-x-5.5 mt-0 mr-0 mb-4 ml-0 [&_label]:flex [&_label]:items-center [&_label]:gap-2 [&_label]:text-[13px] [&_label]:text-base-content/68 [&_input]:w-[6.5em]" }, [
        el("label", {}, [el("span", { text: "Auto-recommend" }), autoSel]),
        el("label", {}, [el("span", { text: "Shuffle all" }), shuffleSel]),
        el("label", {}, [el("span", { text: "Shuffle all batch" }), batch]),
      ])
    );

    root.appendChild(
      el(
        "ul",
        { className: "profile-list list-none mt-0 mr-0 mb-2.5 ml-0 p-0 border border-base-300 [&_button:hover]:bg-(--paper-deeper)" },
        d.profiles.map((p, i) => {
          const swatch = el("span", { className: "swatch [.profile-list_&]:w-2.5 [.profile-list_&]:h-2.5 [.profile-list_&]:rounded-[2px] [.profile-list_&]:self-center" });
          swatch.style.background = PALETTE[i % PALETTE.length];
          const tags = [d.auto === p.id ? "auto" : null, d.shuffle === p.id ? "shuffle" : null].filter(Boolean);
          return el("li", {}, [
            el("button", {
              type: "button",
              "aria-pressed": String(p.id === selected),
              onclick: () => {
                selected = p.id;
                render();
              },
            }, [
              swatch,
              el("span", { className: "name [.profile-list_&]:font-medium [.profile-list_&]:overflow-hidden [.profile-list_&]:text-ellipsis [.profile-list_&]:whitespace-nowrap [.np-ladder-row_&]:overflow-hidden [.np-ladder-row_&]:text-ellipsis [.np-ladder-row_&]:whitespace-nowrap [.np-ladder-row.is-self_&]:font-medium [.np-nb-row_&]:overflow-hidden [.np-nb-row_&]:text-ellipsis [.np-nb-row_&]:whitespace-nowrap", text: p.name }),
              el("span", { className: "type [.profile-list_&]:font-sans [.profile-list_&]:text-[11px] [.profile-list_&]:text-base-content/48", text: [TYPES[p.type], ...tags].join(" · ") }),
              el("span", { className: "summary", text: summary(d, p) }),
            ]),
          ]);
        })
      )
    );

    const add = el("select", { "aria-label": "New profile" }, [
      el("option", { value: "", text: "+ New profile…" }),
      ...Object.entries(TYPES).map(([type, label]) => el("option", { value: type, text: label })),
    ]);
    add.onchange = () => {
      const type = add.value;
      if (!type) return;
      const id = newId();
      const count = d.profiles.filter((p) => p.type === type).length;
      change((x) => {
        x.profiles.push({ id, name: count ? `${TYPES[type]} ${count + 1}` : TYPES[type], type, settings: normalizeSettings(type, {}) });
      }, false);
      selected = id;
      render();
    };
    root.appendChild(el("div", { className: "profile-add mt-0 mr-0 mb-3 ml-0" }, [add]));

    const p = byId(d, selected);
    if (p) root.appendChild(editor(d, p));
  }

  function editor(d, p) {
    const name = el("input", { type: "text", "aria-label": "Profile name", value: p.name });
    name.onchange = () => {
      const v = name.value.trim();
      if (v) change((x) => (byId(x, p.id).name = v), true);
    };
    const used = d.auto === p.id || d.shuffle === p.id;
    const inBlends = d.profiles.filter((b) => b.type === "blend" && b.settings.parts.some((pt) => pt.profile === p.id));
    const head = el("div", { className: "profile-head flex flex-wrap items-center gap-2 mb-2.5 [&_input]:flex-1 [&_input]:min-w-[10em]" }, [
      name,
      el("button", {
        type: "button",
        className: "btn btn-sm",
        text: "Duplicate",
        onclick: () => {
          const id = newId();
          change((x) => {
            const at = x.profiles.findIndex((q) => q.id === p.id);
            x.profiles.splice(at + 1, 0, { ...structuredClone(byId(x, p.id)), id, name: `${p.name} copy` });
          });
          selected = id;
          render();
        },
      }),
      el("button", {
        type: "button",
        className: "btn btn-sm",
        text: "Delete",
        disabled: used || d.profiles.length < 2,
        title: used ? "Auto-recommend or Shuffle all uses it: pick another profile there first." : "",
        onclick: () => {
          change((x) => {
            x.profiles = x.profiles.filter((q) => q.id !== p.id);
          }, true);
        },
      }),
    ]);
    const note = inBlends.length
      ? el("p", { className: "sub", text: `Part of ${inBlends.map((b) => b.name).join(", ")}${used ? "" : "; deleting it removes it there"}.` })
      : null;
    const body = el("div", { className: "profile-body" });
    if (p.type === "mix") {
      ShuffleMix.edit(p.settings, (next) => change((x) => (byId(x, p.id).settings = next)));
      body.appendChild(ShuffleMix.section());
    } else if (p.type === "blend") {
      body.appendChild(blendEditor(d, p));
    } else {
      body.append(...radioEditor(p));
    }
    return el("div", { className: "profile-editor border border-base-300 pt-3.5 pr-4 pb-1.5 pl-4 mt-1.5" }, [head, note, body]);
  }

  function setSetting(id, patch, structural = false) {
    change((x) => Object.assign(byId(x, id).settings, patch), structural);
  }

  function row(label, control, hint) {
    return el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
      el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: label }),
      control,
      el("span"),
      hint ? el("span", { className: "mix-hint col-[2_/_-1] text-[12px] text-base-content/48 max-[560px]:col-span-full", text: hint }) : null,
    ]);
  }

  function check(label, value, onChange) {
    const box = el("input", { type: "checkbox" });
    box.checked = value;
    box.onchange = () => onChange(box.checked);
    return el("label", { className: "cursor-pointer mix-check inline-flex items-center gap-1.5 [&_input]:[accent-color:var(--brass)] [&_input]:m-0" }, [box, el("span", { text: label })]);
  }

  function radioEditor(p) {
    const s = p.settings;
    const rows = [];
    const about = {
      spotify: "The Spotify station of what's playing, read from your Soloist device. Reading a station briefly takes over Spotify playback.",
      ytmusic: "YouTube Music's radio of what's playing (its Mix of the song).",
      youtube: "youtube.com's Mix of what's playing (the Mix - song playlist), then its related videos.",
    }[p.type];
    rows.push(el("p", { className: "sub", text: about }));

    const range = el("input", { type: "range", min: "0", max: String(RADIO_SKIP_HOURS.length - 1), step: "1", "aria-label": "Skip plays from the last" });
    let at = RADIO_SKIP_HOURS.indexOf(s.skipHours);
    if (at < 0) at = RADIO_SKIP_HOURS.findIndex((h) => h >= s.skipHours);
    range.value = String(at < 0 ? RADIO_SKIP_HOURS.length - 1 : at);
    const out = el("output", { text: ShuffleMix.fmtHours(s.skipHours) });
    range.oninput = () => {
      const h = RADIO_SKIP_HOURS[Number(range.value)];
      out.textContent = ShuffleMix.fmtHours(h);
      setSetting(p.id, { skipHours: h });
    };
    rows.push(el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
      el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "Skip plays from the last" }),
      range,
      out,
      el("span", { className: "mix-hint col-[2_/_-1] text-[12px] text-base-content/48 max-[560px]:col-span-full", text: "Leaves out tracks played this recently. Off lets it bring back anything." }),
    ]));

    if (p.type !== "spotify") {
      const who = account?.signed_in ? `${account.name || "your account"}` : null;
      rows.push(row("Account", check(who ? `Signed in as ${who}` : "Signed in (when an account is set up)", s.signedIn, (v) => setSetting(p.id, { signedIn: v }, true)),
        who
          ? "Off asks YouTube signed out: the same for everyone, outside your listening history."
          : "No YouTube account yet: sign in under YouTube account below."));
    }
    if (p.type === "ytmusic") {
      rows.push(row("Nothing to seed", check("Play your Supermix", s.fallback, (v) => setSetting(p.id, { fallback: v }, true)),
        "When nothing queued has a YouTube source, the signed-in account's Supermix (or first mix) instead."));
    }
    if (p.type === "youtube") {
      rows.push(row("Related videos", check("Also take related videos", s.related, (v) => setSetting(p.id, { related: v }, true)),
        "After the Mix, the watch page's related videos: only ones already in the library, since they aren't all music."));
    }
    rows.push(row("New tracks", check("Import tracks missing from the library", s.import, (v) => setSetting(p.id, { import: v }, true)),
      "Off, it only recommends what the library already has."));
    return rows;
  }

  function blendEditor(d, p) {
    const parts = p.settings.parts;
    const box = el("div", { className: "blend-editor" });
    const colorOf = (i) => PALETTE[d.profiles.findIndex((q) => q.id === parts[i].profile) % PALETTE.length];
    if (parts.length) {
      box.appendChild(splitBar(parts.map((pt) => pt.share), {
        names: parts.map((pt) => byId(d, pt.profile)?.name ?? "?"),
        colorOf,
        onChange: (values) =>
          change((x) => {
            byId(x, p.id).settings.parts.forEach((pt, i) => (pt.share = values[i]));
          }),
        onRemove: (i) =>
          change((x) => {
            byId(x, p.id).settings.parts.splice(i, 1);
          }, true),
      }));
    } else {
      box.appendChild(el("p", { className: "sub", text: "Empty: add profiles to blend." }));
    }
    const eligible = d.profiles.filter((q) => !parts.some((pt) => pt.profile === q.id) && !reaches(d, q.id, p.id));
    if (eligible.length) {
      const add = el("select", { "aria-label": "Add a profile to the blend" }, [
        el("option", { value: "", text: "+ Add a profile…" }),
        ...eligible.map((q) => el("option", { value: q.id, text: `${q.name} (${TYPES[q.type]})` })),
      ]);
      add.onchange = () => {
        const id = add.value;
        if (!id) return;
        change((x) => {
          const b = byId(x, p.id);
          const n = b.settings.parts.length;
          // The newcomer gets an even share; the rest keep their proportions.
          const share = 1 / (n + 1);
          const total = b.settings.parts.reduce((sum, pt) => sum + pt.share, 0) || 1;
          b.settings.parts.forEach((pt) => (pt.share = (pt.share / total) * (1 - share)));
          b.settings.parts.push({ profile: id, share });
        }, true);
      };
      box.appendChild(el("div", { className: "profile-add mt-0 mr-0 mb-3 ml-0" }, [add]));
    }
    box.appendChild(el("p", {
      className: "sub",
      text: "Each part is asked for its share in turn, skipping what the parts before it picked. A part that comes up short (no seed, a service down) leaves the rest to the others.",
    }));
    return box;
  }

  /// Shares summing to 1 (even when they're all 0).
  function normalizeShares(values) {
    const clean = values.map((v) => (Number.isFinite(v) && v > 0 ? v : 0));
    const total = clean.reduce((a, b) => a + b, 0);
    return total > 0 ? clean.map((v) => v / total) : clean.map(() => 1 / clean.length);
  }

  /// A bar split between `names` by `shares`. Dragging a boundary (or
  /// arrowing it, 5% a step) trades share between its two neighbours;
  /// typing a share takes it from (or gives it to) the others in
  /// proportion. `onChange` gets the new shares; `onRemove`, the index of
  /// a part to drop.
  function splitBar(shares, { names, colorOf, onChange, onRemove }) {
    const STEP = 0.05;
    const snap = (x) => Math.round(x / STEP) * STEP;
    let values = normalizeShares(shares);
    let live = null; // shares while dragging, committed on release
    const commit = (next) => {
      values = normalizeShares(next);
      paint(values);
      onChange(values);
    };

    const segs = names.map((_, i) => {
      const seg = el("span", { className: "split-seg absolute top-0 bottom-0 flex items-center justify-center overflow-hidden whitespace-nowrap font-sans text-[11px] text-base-100 first:rounded-[4px_0_0_4px] [&:nth-last-child(1_of_.split-seg)]:rounded-[0_4px_4px_0]" });
      seg.style.background = colorOf(i);
      return seg;
    });
    const handles = names.slice(0, -1).map((_, i) => {
      const handle = el("span", { className: "split-handle focus-visible:outline-none absolute -top-1 -bottom-1 w-4 -ml-2 [cursor:ew-resize] [touch-action:none] z-1 [&::after]:content-[''] [&::after]:absolute [&::after]:left-[50%] [&::after]:top-0 [&::after]:bottom-0 [&::after]:w-[3px] [&::after]:-ml-[1.5px] [&::after]:rounded-[2px] [&::after]:bg-base-100 [&::after]:[box-shadow:0_0_0_1px_var(--ink)] [&:focus-visible::after]:bg-(--brass-ink) [&:hover::after]:bg-(--brass-ink)", role: "slider", tabindex: "0", "aria-label": `${names[i]} | ${names[i + 1]}` });
      const bounds = (v) => {
        const lower = v.slice(0, i).reduce((a, b) => a + b, 0);
        return [lower, lower + v[i] + v[i + 1]];
      };
      const moveTo = (v, edgeAt) => {
        const [lower, upper] = bounds(v);
        const edge = Math.min(upper, Math.max(lower, edgeAt));
        const next = [...v];
        next[i] = edge - lower;
        next[i + 1] = upper - edge;
        return next;
      };
      handle.onpointerdown = (ev) => {
        ev.preventDefault();
        handle.setPointerCapture(ev.pointerId);
        live = [...values];
        const rect = bar.getBoundingClientRect();
        const onMove = (e) => {
          live = moveTo(live, snap((e.clientX - rect.left) / rect.width));
          paint(live);
        };
        const onUp = () => {
          handle.removeEventListener("pointermove", onMove);
          handle.removeEventListener("pointerup", onUp);
          handle.removeEventListener("pointercancel", onUp);
          const done = live;
          live = null;
          commit(done);
        };
        handle.addEventListener("pointermove", onMove);
        handle.addEventListener("pointerup", onUp);
        handle.addEventListener("pointercancel", onUp);
      };
      handle.onkeydown = (ev) => {
        const dir = { ArrowLeft: -1, ArrowDown: -1, ArrowRight: 1, ArrowUp: 1 }[ev.key];
        if (!dir) return;
        ev.preventDefault();
        const edge = values.slice(0, i + 1).reduce((a, b) => a + b, 0);
        commit(moveTo(values, snap(edge + dir * STEP)));
      };
      return handle;
    });
    const bar = el("div", { className: "split-bar relative h-6 mt-1 mr-0 mb-0.5 ml-0 rounded-[4px] bg-(--paper-deeper)" }, [...segs, ...handles]);

    const inputs = names.map((name, i) => {
      const input = el("input", { type: "number", min: "0", max: "100", step: "5", "aria-label": `${name} share in percent` });
      input.onchange = () => {
        const want = Math.min(1, Math.max(0, Number(input.value) / 100));
        if (!Number.isFinite(want)) return paint(values);
        const rest = 1 - values[i];
        // Others keep their proportions; if they're all at 0, they split evenly.
        commit(values.map((v, j) =>
          j === i ? want : rest > 0 ? (v / rest) * (1 - want) : (1 - want) / Math.max(1, names.length - 1)
        ));
      };
      return input;
    });
    const chips = el("div", { className: "split-chips flex flex-wrap items-center gap-y-1 gap-x-3.5 text-[12px] text-base-content/68" }, [
      ...names.map((name, i) => {
        const swatch = el("span", { className: "split-swatch w-[9px] h-[9px] rounded-[2px]" });
        swatch.style.background = colorOf(i);
        return el("span", { className: "split-chip inline-flex items-center gap-[5px] [&_input]:w-[5em] [&_input]:font-sans [&_input]:text-[12px] [&_input]:text-right" }, [
          swatch,
          el("span", { text: name }),
          inputs[i],
          el("span", { text: "%" }),
          el("button", { type: "button", className: "btn btn-xs btn-circle btn-ghost chip-x [.split-chip_&]:border-0 [.split-chip_&]:py-0 [.split-chip_&]:px-0.5 [.split-chip_&]:bg-none [.split-chip_&]:[font:inherit] [.split-chip_&]:text-base-content/48 [.split-chip_&]:cursor-pointer [.split-chip_&:hover]:text-error", text: "×", "aria-label": `Remove ${name}`, onclick: () => onRemove(i) }),
        ]);
      }),
      names.length > 1
        ? el("button", { type: "button", className: "btn btn-xs split-even", text: "split evenly", onclick: () => commit(names.map(() => 1)) })
        : null,
    ]);

    function paint(v) {
      let left = 0;
      v.forEach((share, i) => {
        segs[i].style.left = `${left * 100}%`;
        segs[i].style.width = `${share * 100}%`;
        const pct = Math.round(share * 100);
        segs[i].textContent = share >= 0.2 ? `${names[i]} ${pct}%` : share >= 0.07 ? `${pct}%` : "";
        segs[i].title = `${names[i]}: ${pct}%`;
        left += share;
        if (handles[i]) {
          handles[i].style.left = `${left * 100}%`;
          handles[i].setAttribute("aria-valuenow", String(Math.round(left * 100)));
          handles[i].setAttribute("aria-valuetext", `${names[i]} ${pct}%, ${names[i + 1]} ${Math.round(v[i + 1] * 100)}%`);
        }
        if (document.activeElement !== inputs[i]) inputs[i].value = String(pct);
      });
    }
    paint(values);
    return el("div", { className: "split-editor mt-0 mr-0 mb-2.5 ml-0" }, [bar, chips]);
  }

  // ---------- rail ----------

  const railSelect = document.getElementById("shuffle-profile");

  function renderRail() {
    if (!railSelect || !doc) return;
    if (document.activeElement === railSelect) return;
    railSelect.replaceChildren(
      ...doc.profiles.map((p) => {
        const o = el("option", { value: p.id, text: p.name });
        o.selected = p.id === doc.shuffle;
        return o;
      })
    );
    const name = byId(doc, doc.shuffle)?.name;
    shuffleLibraryBtn.title = name ? `Play a batch from "${name}"` : "Play a shuffle of your library";
    railSelect.parentElement.title = name ? `Shuffle all plays "${name}": pick another profile` : "Pick the profile Shuffle all plays";
  }

  railSelect?.addEventListener("change", () => change((x) => (x.shuffle = railSelect.value), true));
  shuffleMixBtn.innerHTML = svgIcon("sliders", 13);
  load().catch(() => {});

  // ---------- starter ----------

  // "Shuffle all" starts with a few tracks of the shuffle mix, which
  // need no network, while the full batch (radios, imports) is made. `warm`
  // sets some aside ahead of time so even that is instant.
  const STARTER_BATCH = 3;
  const STARTER_MAX_AGE_MS = 10 * 60 * 1000;
  let warmed = null; // { tracks, at }
  let warming = null;

  async function mixProfile() {
    const d = await load();
    const chosen = byId(d, d.shuffle);
    return chosen?.type === "mix" ? chosen : (d.profiles.find((p) => p.type === "mix") ?? null);
  }

  /// A few tracks of the shuffle mix: the ones set aside by `warm` when
  /// they're fresh, else made now.
  async function starter(n = STARTER_BATCH) {
    let tracks = warmed && Date.now() - warmed.at < STARTER_MAX_AGE_MS ? warmed.tracks : [];
    warmed = null;
    if (tracks.length < n) {
      const p = await mixProfile();
      if (!p) return [];
      tracks = await generate(p.id, n, { use: "Shuffle all" });
    }
    return tracks.slice(0, n);
  }

  /// Sets a starter aside for the next "Shuffle all".
  function warm() {
    warming ??= (async () => {
      const p = await mixProfile();
      if (p) warmed = { tracks: await generate(p.id, STARTER_BATCH, { use: "Shuffle all" }), at: Date.now() };
    })()
      .catch(() => {})
      .finally(() => {
        warming = null;
      });
    return warming;
  }

  return { load, generate, starter, warm, section };
})();

// Auto-recommend: the server flags `wants_recommend` when fewer than a
// few tracks are left ahead (repeat off), and the active device answers
// with a batch from the "Auto-recommend" profile (see `Recommend`): the
// play log and radios' playback takeover live in the browser. One
// request at a time; after a failure or an empty batch, wait before
// asking again instead of retrying on every snapshot.
export const RECOMMEND_BATCH = 20;

export const RECOMMEND_RETRY_MS = 15000;
