// @ts-check
import { Backend } from "./backend.js";
import { S } from "./state.js";
import { api, friendlyType, postJson } from "./api.js";
import { editionKind } from "./editions.js";
import { viewEntry } from "./entry-view.js";
import { svgIcon } from "./icons.js";
import { LibraryChanges } from "./library-changes.js";
import { nrsDuplicatesPanel } from "./nrs-duplicates.js";
import { Player } from "./player.js";
import { el } from "./util.js";

// ---------- now-playing drawer: score, NRS relations, library fixes ----------
//
// Follows the session's current track (`track`, called on every snapshot).
// `version_tokens` markers an edition can carry (the now-playing drawer's
// Library tab, the graph's edition editor). The first group folds into
// the original (`DEGENERATE_MARKERS` server-side).
export const TRANSFORMATIONS = [
  ["Scores its original", [["instrumental", "Instrumental"], ["short_ver", "Short version"], ["tv_size", "TV size"], ["game_ver", "Game version"]]],
  ["Its own work", [["cover", "Cover"], ["remix", "Remix"], ["arrangement", "Arrangement"], ["live", "Live"], ["acoustic", "Acoustic"], ["", "Other version"]]],
];

// Score and Relations talk to the server's NRS extension (`/api/nrs/*`,
// see `nrs_bridge.rs`); they're hidden when the server was built without
// it or the NRS app isn't reachable, and nothing else in the player waits
// on them. Library edits musiclib's own edition data and always works.
// What a play scores is the server's call
// (`EditionProjection::rank_target`): an instrumental or a TV-size cut
// scores its original, a cover is its own entry.
export const NowPlaying = (() => {
  const drawerEl = document.getElementById("np-drawer");
  const tabsEl = document.getElementById("np-tabs");
  const bodyEl = document.getElementById("np-body");
  const closeBtn = document.getElementById("np-close");
  const barBtn = document.getElementById("player-bar-np");
  closeBtn.innerHTML = svgIcon("x", 13);
  barBtn.innerHTML = svgIcon("star", 16);
  const badgeEl = el("span", { className: "bar-btn-badge", hidden: true });
  barBtn.appendChild(badgeEl);
  const BAR_TITLE = barBtn.title;
  const BAR_LABEL = barBtn.getAttribute("aria-label");

  const TABS = [
    ["score", "Score"],
    ["relations", "Relations"],
    ["library", "Library"],
  ];
  const NRS_TABS = new Set(["score", "relations"]);
  const TAB_KEY = "now_playing_tab";
  const SNAP_KEY = "now_playing_music_snap";
  const RESPONSES = [
    ["", "None"],
    ["nei", "NEI"],
    ["aei", "AEI"],
    ["cry", "Cry"],
  ];

  let tab = "score";
  let musicSnap = false;
  try {
    tab = localStorage.getItem(TAB_KEY) || "score";
    musicSnap = localStorage.getItem(SNAP_KEY) === "1";
  } catch {}
  let ladderOpen = false;
  let shiftHeld = false;
  window.addEventListener("keydown", (e) => {
    if (e.key === "Shift") shiftHeld = true;
  });
  window.addEventListener("keyup", (e) => {
    if (e.key === "Shift") shiftHeld = false;
  });
  window.addEventListener("blur", () => {
    shiftHeld = false;
  });
  let entryId = null;
  let releaseId = null;
  // `/api/nrs/status`: null until asked, `{ available: false, absent }`
  // when the server has no NRS extension.
  let nrs = null;
  // `/api/nrs/anchors`: frozen score-anchor ladders from rebalance DB.
  let scoreAnchors = null;
  // `/api/nrs/neighbors/{entryId}` cached for the current track.
  let neighborsState = { entryId: null, data: null, req: null };
  let neighborMode = "nearby";
  // `/api/nrs/now/{entryId}` for the playing track, once loaded.
  let now = null;
  // That request while in flight, shared by the drawer and the bar badge
  // so a track change asks NRS once.
  let nowRequest = null;
  let palette = null;
  let token = 0;
  // The Score tab's unsaved inputs, so a re-render doesn't lose them.
  let draft = null;
  // The Score tab's music slider and save action, for the shortcuts.
  let musicInput = null;
  let saveScore = null;

  const isOpen = () => !drawerEl.hidden;
  const nrsOn = () => !!(nrs && nrs.available);
  // The tab to show: the chosen one, unless it needs NRS and NRS is out.
  const shownTab = () => (NRS_TABS.has(tab) && !nrsOn() ? "library" : tab);
  const fmtMin = (s) => (s < 60 ? `${Math.round(s)} s` : `${Math.round(s / 60)} min`);

  function status(text, isError) {
    return el("p", { className: "np-status text-[12px] text-base-content/48 [&.is-error]:text-error" + (isError ? " is-error" : ""), text });
  }

  function section(label, children) {
    return el("div", { className: "np-section border-t border-t-base-300 pt-2.5 mt-3" }, [el("p", { className: "np-section-label font-sans text-[11px] text-secondary mt-0 mr-0 mb-1.5 ml-0", text: label }), ...children]);
  }

  function slider(label, value, onInput) {
    const out = el("output", { text: `${value}%` });
    const input = el("input", { type: "range", min: "0", max: "100", step: "1", value: String(value), "aria-label": label });
    input.addEventListener("input", () => {
      out.textContent = `${input.value}%`;
      onInput(Number(input.value));
    });
    return { row: el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: label }), input, out]), input, out };
  }

  function seg(options, current, onPick) {
    const wrap = el("div", { className: "join mix-seg [.np-head_&]:flex-1 [.np-head_&]:min-w-0" });
    for (const [value, label] of options) {
      wrap.appendChild(
        el("button", {
          type: "button",
          className: "btn btn-sm join-item",
          text: label,
          "aria-pressed": value === current,
          onclick: () => onPick(value),
        })
      );
    }
    return wrap;
  }

  /// A button running `run` (async; its result is the status text), with
  /// the status shown next to it.
  function actionButton(text, run) {
    const statusEl = status("");
    const btn = el("button", { className: "btn btn-sm", type: "button", text });
    const go = async () => {
      if (btn.getAttribute("aria-busy") === "true") return;
      btn.setAttribute("aria-busy", "true");
      statusEl.className = "np-status text-[12px] text-base-content/48 [&.is-error]:text-error";
      statusEl.textContent = "Saving…";
      try {
        statusEl.textContent = (await run()) || "Saved.";
      } catch (e) {
        statusEl.className = "np-status is-error text-[12px] text-base-content/48 [&.is-error]:text-error";
        statusEl.textContent = e.message;
      } finally {
        btn.removeAttribute("aria-busy");
      }
    };
    btn.onclick = go;
    return { btn, statusEl, run: go };
  }

  async function nrsStatus() {
    try {
      const res = await fetch(Backend.url("/api/nrs/status"));
      nrs = res.status === 404 ? { available: false, absent: true } : await res.json();
    } catch (e) {
      nrs = { available: false, error: e.message };
    }
    return nrs;
  }

  async function fetchAnchors() {
    try {
      const res = await fetch(Backend.url("/api/nrs/anchors"));
      scoreAnchors = res.ok ? await res.json() : { available: false, lanes: {} };
    } catch {
      scoreAnchors = { available: false, lanes: {} };
    }
    return scoreAnchors;
  }

  function fetchNeighbors(id) {
    if (neighborsState.entryId === id && (neighborsState.data || neighborsState.req)) {
      return neighborsState.req || Promise.resolve(neighborsState.data);
    }
    const req = api(`/api/nrs/neighbors/${id}`).then(
      (data) => {
        if (neighborsState.req === req) {
          neighborsState.data = data;
          neighborsState.req = null;
        }
        return data;
      },
      () => {
        if (neighborsState.req === req) {
          neighborsState.data = { available: false, neighbors: [] };
          neighborsState.req = null;
        }
        return neighborsState.data;
      }
    );
    neighborsState = { entryId: id, data: null, req };
    return req;
  }

  function renderTabs() {
    tabsEl.innerHTML = "";
    const shown = shownTab();
    for (const [id, label] of TABS) {
      tabsEl.appendChild(
        el("button", {
          type: "button",
          role: "tab",
          className: "btn btn-sm join-item",
          text: label,
          hidden: NRS_TABS.has(id) && !nrsOn(),
          "aria-pressed": id === shown,
          onclick: () => setTab(id),
        })
      );
    }
  }

  function setTab(id) {
    tab = id;
    try {
      localStorage.setItem(TAB_KEY, id);
    } catch {}
    renderTabs();
    load();
  }

  function toggle(force) {
    const open = force ?? !isOpen();
    drawerEl.hidden = !open;
    barBtn.setAttribute("aria-pressed", String(open));
    if (!open) return;
    // Asked on every open, so starting NRS or freezing a new anchor ladder
    // takes effect right away.
    renderTabs();
    bodyEl.replaceChildren(status("Loading…"));
    Promise.all([nrsStatus(), fetchAnchors()]).then(() => {
      renderTabs();
      load();
    });
  }

  function track(id, release) {
    if (id === entryId && release === releaseId) return;
    entryId = id;
    releaseId = release;
    draft = null;
    forget();
    if (isOpen()) load();
  }

  /// Loads `now` for the playing track, joining a request already made.
  function fetchNow() {
    if (!nowRequest) {
      const q = releaseId != null ? `?release=${releaseId}` : "";
      const req = api(`/api/nrs/now/${entryId}${q}`).then(
        (data) => {
          if (nowRequest === req) {
            now = data;
            renderBadge();
          }
          return data;
        },
        (e) => {
          if (nowRequest === req) nowRequest = null;
          throw e;
        }
      );
      nowRequest = req;
    }
    return nowRequest;
  }

  /// Drops `now` (the track changed, or a write changed its NRS entry)
  /// and asks again, so the badge stays current with the drawer closed.
  function forget() {
    now = null;
    nowRequest = null;
    neighborsState = { entryId: null, data: null, req: null };
    renderBadge();
    if (entryId != null && !nrs?.absent) fetchNow().catch(() => {});
  }

  /// The star's dot: filled when the playing track is unranked in NRS
  /// (not in it, or nothing scored), a ring when its entry still fails
  /// NRS checks. Nothing while NRS is out or `now` is loading.
  function renderBadge() {
    const entry = now?.nrs?.available ? now.nrs.entry : undefined;
    let state = null;
    let note = null;
    if (entry === null) {
      state = "unranked";
      note = "Not in NRS yet";
    } else if (entry?.score && !Number(entry.score.value)) {
      state = "unranked";
      note = "Not scored in NRS yet";
    } else if (entry?.issues?.length) {
      state = "incomplete";
      note = `Incomplete in NRS: ${entry.issues.map((i) => i.message).join(", ")}`;
    }
    badgeEl.hidden = !state;
    if (state) badgeEl.dataset.state = state;
    barBtn.title = note ? `${note} — score and fix it (n)` : BAR_TITLE;
    barBtn.setAttribute("aria-label", note ? `${BAR_LABEL}. ${note}` : BAR_LABEL);
  }

  async function load() {
    const my = ++token;
    const stale = () => my !== token || !isOpen();
    if (entryId == null) {
      bodyEl.replaceChildren(status("Nothing playing."));
      return;
    }
    const view = shownTab();
    if (!now || view === "library") bodyEl.replaceChildren(status("Loading…"));
    try {
      if (view === "library") {
        const entry = await api(`/api/entries/${entryId}`);
        if (!stale()) bodyEl.replaceChildren(...renderLibrary(entry));
        return;
      }
      if (!now) {
        await fetchNow();
        if (my !== token) return;
      }
      if (stale()) return;
      if (!now.nrs.available) {
        // NRS went away since the status check: fall back to Library.
        nrs = { available: false, error: now.nrs.error };
        now = null;
        nowRequest = null;
        renderTabs();
        load();
        return;
      }
      if (view === "score") {
        bodyEl.replaceChildren(...renderScore(now));
      } else {
        const nodes = await renderRelations(now, stale);
        if (!stale()) bodyEl.replaceChildren(...nodes);
      }
    } catch (e) {
      if (!stale()) bodyEl.replaceChildren(status(e.message, true));
    }
  }

  /// Reload after a write: the score, rank and bindings may all change.
  function refresh() {
    draft = null;
    forget();
    load();
  }

  // ---- Score ----

  function impactOf(entry, kind) {
    const all = (entry?.impacts || []).filter((i) => i.kind === kind);
    return all.find((i) => !i.shared) || all[0] || null;
  }

  function numParam(impact, key, fallback) {
    const v = Number(impact?.params?.[key]);
    return Number.isFinite(v) ? v : fallback;
  }

  // NRS's visual kinds (DAH_standards `VisualType.factor`, as nrs-app's
  // `visualKinds`): [visual_kind, label, songs]. The ones a song's visual
  // usually is come first; the rest sit behind "More".
  const VISUAL_KINDS = [
    ["0.8", "Animated MV", true],
    ["0.5", "Semi-animated MV", true],
    ["0.3", "Static MV", true],
    ["1.0", "Anime / RPG 3D game", false],
    ["0.7", "Anime PV / animated gacha art", false],
    ["0.6", "Gacha card art", false],
    ["0.25", "Album art / promo art", false],
  ];
  // A track's profile slot default (nrs-app `checks.rs` TRACK).
  const TRACK_VISUAL_KIND = 0.8;

  /// The option string for factor `v` (stored params may say `1` or
  /// `"1.0"`); an unknown factor is kept as it is.
  function visualKindValue(v) {
    const known = VISUAL_KINDS.find(([value]) => Math.abs(Number(value) - v) < 1e-6);
    return known ? known[0] : String(v);
  }

  /// nrs-app's `visualScore`: inputs are 0–1 factors.
  function visualScore(kind, base, unique) {
    return ((base * (unique + 2)) / 3) * kind * 2;
  }

  function scoreLine(entry) {
    const s = entry?.score;
    if (!s || s.value == null) return "Not scored yet";
    const parts = [`V ${Number(s.value).toFixed(2)}`];
    if (s.rank != null) parts.push(`#${s.rank} of ${s.total}`);
    if (s.kind_rank != null) parts.push(`#${s.kind_rank} of ${s.kind_total} ${s.kind}s`);
    return parts.join(" · ");
  }

  function newDraft(data) {
    const entry = data.nrs.entry;
    const music = impactOf(entry, "music");
    const visual = impactOf(entry, "visual");
    return {
      music: Math.round(numParam(music, "music_base", 0.5) * 100),
      musicSet: !!music,
      musicDirty: false,
      response: "",
      factor: 50,
      sign: "1",
      anchors: [
        { id: "", weight: 1 },
        { id: "", weight: 1 },
      ],
      visualBase: Math.round(numParam(visual, "base", 0.5) * 100),
      visualUnique: Math.round(numParam(visual, "unique", 0.5) * 100),
      visualKind: visualKindValue(numParam(visual, "visual_kind", TRACK_VISUAL_KIND)),
      // Shown without an MV once the track has a visual, or once asked for.
      visualSet: !!visual,
      visualOpen: false,
      visualCleared: false,
      // The kinds behind "More" are listed.
      visualMore: false,
      visualDirty: false,
      albums: {},
    };
  }

  function renderScore(data) {
    if (!draft) draft = newDraft(data);
    const d = draft;
    const target = data.target;
    const entry = data.nrs.entry;
    const nodes = [el("p", { className: "np-title [font-family:var(--serif)] text-[17px] leading-[1.25] mt-0 mr-0 mb-1 ml-0 [overflow-wrap:anywhere]", text: target.title || "(untitled)" })];
    if (target.folded) {
      const playing = data.playing.title || "another edition";
      const how = (target.transformation || "").replaceAll("_", " ");
      const label = how && !playing.toLowerCase().includes(how.toLowerCase()) ? ` (${how})` : "";
      nodes.push(el("p", { className: "np-fold text-[12px] text-secondary mt-0 mr-0 mb-1.5 ml-0", text: `Playing ${playing}${label}, which scores its original.` }));
    }
    const sub = el("p", { className: "np-sub" });
    if (entry) {
      sub.append(scoreLine(entry), " · ", el("a", { href: entry.link, target: "_blank", rel: "noopener", text: "Open in NRS ↗" }));
    } else {
      sub.append("Not in NRS yet. Saving a score adds it.");
    }
    nodes.push(sub);
    if (data.nrs.duplicates?.length > 1) nodes.push(renderDuplicates(data));
    if (entry?.issues?.length) {
      nodes.push(el("p", { className: "np-sub np-issues", text: `NRS checks: ${entry.issues.map((i) => i.message).join(" · ")}` }));
    }
    const l = data.listening;
    const pending = l.listened_seconds - l.exported_seconds;
    nodes.push(
      el("p", {
        className: "np-sub",
        text:
          `${l.plays} play${l.plays === 1 ? "" : "s"} · ${fmtMin(l.listened_seconds)} listened` +
          (pending >= 30 ? (entry ? ` · ${fmtMin(pending)} not sent yet` : " · sent once it's in NRS") : ""),
      })
    );

    // Music quality + frozen score-anchor ladder.
    const musicLane = scoreAnchors?.lanes?.music || null;
    const musicAnchors = musicLane?.entries || [];
    const musicImpact = impactOf(entry, "music");
    const selfAnchor =
      musicAnchors.find(
        (a) => (musicImpact?.id && a.impact_id === musicImpact.id) || (entry?.id && a.entry_id === entry.id)
      ) || null;

    const musicNodes = [];
    if (selfAnchor && entry) {
      const liveVal = musicImpact ? numParam(musicImpact, "music_base", NaN) : NaN;
      const liveMatches = Number.isFinite(liveVal) && Math.abs(liveVal - selfAnchor.value) < 0.005;
      const badge = el("div", { className: "np-anchor-badge flex items-center flex-wrap gap-y-1.5 gap-x-2 py-[5px] px-2 mt-0 mr-0 mb-1.5 ml-0 border-l-[2px] border-l-secondary bg-base-200 font-sans text-[11px] text-secondary [&.is-drift]:[border-left-color:var(--danger)] [&.is-drift]:text-error" + (liveMatches ? "" : " is-drift") });
      const targetStr = selfAnchor.value.toFixed(2);
      const noteSuffix = selfAnchor.note ? ` · ${selfAnchor.note}` : "";
      if (liveMatches) {
        badge.append(el("span", { text: `★ Anchor ${targetStr}${noteSuffix}` }));
      } else {
        const liveStr = Number.isFinite(liveVal) ? liveVal.toFixed(2) : "unscored";
        badge.append(el("span", { text: `★ Anchor ${targetStr} · live is ${liveStr}${noteSuffix}` }));
        const fix = actionButton(`Set ${targetStr}`, async () => {
          await postJson("/api/nrs/score", {
            nrs_id: entry.id,
            set: [{ kind: "music", music_base: targetStr }],
          });
          refresh();
          return "Updated.";
        });
        badge.append(fix.btn, fix.statusEl);
      }
      musicNodes.push(badge);
    }

    const ladderBox = el("div");
    const neighborsBox = el("div");
    const music = slider("Music", d.music, (raw) => {
      const snap = musicSnap !== shiftHeld;
      const v = snap ? Math.round(raw / 5) * 5 : raw;
      if (v !== raw) {
        music.input.value = String(v);
        music.out.textContent = `${v}%`;
      }
      d.music = v;
      d.musicDirty = true;
      drawLadder();
      drawNeighbors();
    });
    music.input.addEventListener("pointerdown", (e) => {
      shiftHeld = !!e.shiftKey;
    });
    if (!d.musicSet && !d.musicDirty) music.out.textContent = "—";
    musicInput = music;
    musicNodes.push(music.row);

    const setMusicValue = (pct) => {
      d.music = pct;
      d.musicDirty = true;
      music.input.value = String(pct);
      music.out.textContent = `${pct}%`;
      drawLadder();
      drawNeighbors();
    };

    const anchorRow = (mark, anchor, isExact) => {
      const isSelf = anchor === selfAnchor;
      const label = isSelf ? `${anchor.title} (this)` : anchor.title;
      const tip = `${anchor.value.toFixed(2)} · ${anchor.title}${anchor.note ? ` — ${anchor.note}` : ""}`;
      return el(
        "button",
        {
          type: "button",
          className: "np-ladder-row grid grid-cols-[12px_32px_minmax(0,_1fr)] items-baseline gap-1.5 w-full py-0.5 px-[5px] border-0 bg-transparent text-base-content/68 [font:inherit] text-[12px] text-left cursor-pointer hover:bg-base-200 hover:text-base-content [&.is-exact]:bg-base-200 [&.is-exact]:text-secondary" + (isExact ? " is-exact" : "") + (isSelf ? " is-self" : ""),
          title: tip,
          onclick: () => setMusicValue(Math.round(anchor.value * 100)),
        },
        [
          el("span", { className: "mark [.np-ladder-row_&]:font-sans [.np-ladder-row_&]:text-[11px] [.np-ladder-row_&]:text-base-content/48 [.np-ladder-row.is-exact_&]:text-secondary [.np-nb-row_&]:font-sans [.np-nb-row_&]:text-[11px] [.np-nb-row_&]:text-base-content/48 [.np-nb-row.is-exact_&]:text-secondary", text: mark }),
          el("span", { className: "val [.np-ladder-row_&]:font-sans [.np-ladder-row_&]:text-[11px] [.np-ladder-row_&]:text-base-content/48 [.np-ladder-row.is-exact_&]:text-secondary [.np-nb-row_&]:font-sans [.np-nb-row_&]:text-[11px] [.np-nb-row_&]:text-base-content/48 [.np-nb-row.is-exact_&]:text-secondary", text: anchor.value.toFixed(2) }),
          el("span", { className: "name [.profile-list_&]:font-medium [.profile-list_&]:overflow-hidden [.profile-list_&]:text-ellipsis [.profile-list_&]:whitespace-nowrap [.np-ladder-row_&]:overflow-hidden [.np-ladder-row_&]:text-ellipsis [.np-ladder-row_&]:whitespace-nowrap [.np-ladder-row.is-self_&]:font-medium [.np-nb-row_&]:overflow-hidden [.np-nb-row_&]:text-ellipsis [.np-nb-row_&]:whitespace-nowrap", text: label }),
        ]
      );
    };

    function drawLadder() {
      if (!musicAnchors.length) {
        ladderBox.replaceChildren();
        return;
      }
      const active = d.musicSet || d.musicDirty;
      const val = d.music / 100;
      const eq = active ? musicAnchors.find((a) => Math.abs(a.value - val) < 0.005) || null : null;
      let lo = null;
      let hi = null;
      if (active) {
        for (const a of musicAnchors) {
          if (a.value < val - 0.0049) lo = a;
          else if (a.value > val + 0.0049 && !hi) hi = a;
        }
      }

      // Tick rail directly under the slider track.
      const ticks = el("div", { className: "np-ticks col-[2] relative h-3.5 my-0 mx-[7px]", role: "group", "aria-label": "Music score anchors" });
      for (const a of musicAnchors) {
        const isExact = a === eq;
        const isBracket = !eq && (a === lo || a === hi);
        const isSelf = a === selfAnchor;
        const btn = el("button", {
          type: "button",
          className:
            "np-tick" +
            (isExact ? " is-exact" : "") +
            (isBracket ? " is-bracket" : "") +
            (isSelf ? " is-self" : ""),
          title: `${a.value.toFixed(2)} · ${a.title}${a.note ? ` — ${a.note}` : ""}`,
          "aria-label": `Set music to ${Math.round(a.value * 100)}% (${a.title})`,
          onclick: () => setMusicValue(Math.round(a.value * 100)),
        });
        btn.style.left = `${a.value * 100}%`;
        ticks.appendChild(btn);
      }
      const tickRow = el("div", { className: "np-ticks-row grid grid-cols-[74px_minmax(0,_1fr)_44px] gap-y-0 gap-x-3 -mt-0.5 mr-0 mb-1.5 ml-0" }, [ticks]);

      // Live neighbour readout.
      const near = el("div", { className: "np-ladder-near" });
      if (!active) {
        near.appendChild(
          el("p", {
            className: "np-ladder-note font-sans text-[11px] text-base-content/48 py-0.5 px-[5px] m-0",
            text: `Ladder v${musicLane.version} · move slider or click a tick to compare`,
          })
        );
      } else {
        if (hi) near.appendChild(anchorRow("↑", hi, false));
        else if (!eq) near.appendChild(el("p", { className: "np-ladder-note font-sans text-[11px] text-base-content/48 py-0.5 px-[5px] m-0", text: `↑ above highest anchor (${val.toFixed(2)})` }));
        if (eq) near.appendChild(anchorRow("=", eq, true));
        if (lo) near.appendChild(anchorRow("↓", lo, false));
        else if (!eq) near.appendChild(el("p", { className: "np-ladder-note font-sans text-[11px] text-base-content/48 py-0.5 px-[5px] m-0", text: `↓ below lowest anchor (${val.toFixed(2)})` }));
      }

      // Expand/collapse full ladder + 0.05 snap toggle.
      const toggleAll = el("button", {
        type: "button",
        className: "btn btn-xs np-ladder-btn",
        text: ladderOpen ? "Hide anchors ▴" : `All ${musicAnchors.length} anchors ▾`,
        "aria-pressed": ladderOpen,
        onclick: () => {
          ladderOpen = !ladderOpen;
          drawLadder();
        },
      });
      const snapBtn = el("button", {
        type: "button",
        className: "btn btn-xs np-ladder-btn",
        text: "Snap 0.05",
        "aria-pressed": musicSnap,
        title: musicSnap
          ? "Snapping to 0.05 steps (hold Shift while dragging for 0.01)"
          : "Free 0.01 steps (click to snap to 0.05, or hold Shift while dragging)",
        onclick: () => {
          musicSnap = !musicSnap;
          try {
            localStorage.setItem(SNAP_KEY, musicSnap ? "1" : "0");
          } catch {}
          drawLadder();
        },
      });
      const bar = el("div", { className: "np-ladder-bar flex items-center gap-1.5 mt-1.5" }, [
        toggleAll,
        snapBtn,
        el("span", { className: "np-ladder-ver ml-auto font-sans text-[10px] text-base-content/48", text: `v${musicLane.version}` }),
      ]);

      const parts = [tickRow, near, bar];
      if (ladderOpen) {
        const all = el("div", { className: "np-ladder-all mt-1.5 max-h-[210px] overflow-y-auto border border-base-300 py-0.5 px-0" });
        const desc = [...musicAnchors].reverse();
        let placedCur = !active || !!eq;
        const curLine = () => el("div", { className: "np-ladder-cur border-t border-dashed border-t-primary my-px mx-[5px] pt-px font-sans text-[10px] text-(color:--brass-ink)", text: `→ ${val.toFixed(2)} (current)` });
        for (const a of desc) {
          if (!placedCur && val > a.value) {
            all.appendChild(curLine());
            placedCur = true;
          }
          const isExact = a === eq;
          all.appendChild(anchorRow(isExact ? "=" : "·", a, isExact));
        }
        if (!placedCur) all.appendChild(curLine());
        parts.push(all);
      }
      ladderBox.replaceChildren(...parts);
    }

    const neighborRow = (mark, item, isExact) => {
      const reasons = item.reasons?.length ? ` · ${item.reasons.join(" · ")}` : "";
      const tip = `${item.music_base.toFixed(2)} · ${item.title}${reasons}`;
      return el(
        "button",
        {
          type: "button",
          className: "np-nb-row grid grid-cols-[12px_32px_minmax(0,_1fr)_auto] items-baseline gap-1.5 w-full py-0.5 px-[5px] border-0 bg-transparent text-base-content/68 [font:inherit] text-[12px] text-left cursor-pointer hover:bg-base-200 hover:text-base-content [&.is-exact]:bg-base-200 [&.is-exact]:text-secondary" + (isExact ? " is-exact" : ""),
          title: tip,
          onclick: () => setMusicValue(Math.round(item.music_base * 100)),
        },
        [
          el("span", { className: "mark [.np-ladder-row_&]:font-sans [.np-ladder-row_&]:text-[11px] [.np-ladder-row_&]:text-base-content/48 [.np-ladder-row.is-exact_&]:text-secondary [.np-nb-row_&]:font-sans [.np-nb-row_&]:text-[11px] [.np-nb-row_&]:text-base-content/48 [.np-nb-row.is-exact_&]:text-secondary", text: mark }),
          el("span", { className: "val [.np-ladder-row_&]:font-sans [.np-ladder-row_&]:text-[11px] [.np-ladder-row_&]:text-base-content/48 [.np-ladder-row.is-exact_&]:text-secondary [.np-nb-row_&]:font-sans [.np-nb-row_&]:text-[11px] [.np-nb-row_&]:text-base-content/48 [.np-nb-row.is-exact_&]:text-secondary", text: item.music_base.toFixed(2) }),
          el("span", { className: "name [.profile-list_&]:font-medium [.profile-list_&]:overflow-hidden [.profile-list_&]:text-ellipsis [.profile-list_&]:whitespace-nowrap [.np-ladder-row_&]:overflow-hidden [.np-ladder-row_&]:text-ellipsis [.np-ladder-row_&]:whitespace-nowrap [.np-ladder-row.is-self_&]:font-medium [.np-nb-row_&]:overflow-hidden [.np-nb-row_&]:text-ellipsis [.np-nb-row_&]:whitespace-nowrap", text: item.title }),
          item.reason ? el("span", { className: "reason [.np-nb-row_&]:font-sans [.np-nb-row_&]:text-[10px] [.np-nb-row_&]:text-(color:--brass-ink) [.np-nb-row_&]:bg-base-200 [.np-nb-row_&]:py-0 [.np-nb-row_&]:px-[5px] [.np-nb-row_&]:max-w-[110px] [.np-nb-row_&]:overflow-hidden [.np-nb-row_&]:text-ellipsis [.np-nb-row_&]:whitespace-nowrap [.np-nb-row.is-exact_&]:bg-(--paper-deeper)", text: item.reason }) : el("span"),
        ]
      );
    };

    const nbEntryId = target.entry_id;
    function drawNeighbors() {
      const ready = neighborsState.entryId === nbEntryId && neighborsState.data;
      if (!ready) {
        neighborsBox.replaceChildren(
          el("div", { className: "np-nb mt-2 pt-2 border-t border-dashed border-t-base-300" }, [
            el("div", { className: "np-nb-head flex items-center gap-1.5 mt-0 mr-0 mb-1 ml-0" }, [el("span", { className: "np-nb-label font-sans text-[10px] text-base-content/48 uppercase tracking-[0.04em] mr-auto", text: "Neighbors" })]),
            el("p", { className: "np-ladder-note font-sans text-[11px] text-base-content/48 py-0.5 px-[5px] m-0", text: "Loading neighbors…" }),
          ])
        );
        return;
      }
      const all = neighborsState.data.neighbors || [];
      if (!all.length) {
        neighborsBox.replaceChildren();
        return;
      }
      const related = all.filter((n) => n.affinity > 0);
      const mode = neighborMode === "related" && related.length ? "related" : "nearby";
      const active = d.musicSet || d.musicDirty;
      const val = d.music / 100;

      const head = el("div", { className: "np-nb-head flex items-center gap-1.5 mt-0 mr-0 mb-1 ml-0" }, [
        el("span", { className: "np-nb-label font-sans text-[10px] text-base-content/48 uppercase tracking-[0.04em] mr-auto", text: "Neighbors" }),
      ]);
      if (related.length) {
        head.append(
          el("button", {
            type: "button",
            className: "btn btn-xs np-ladder-btn",
            text: "Nearby",
            "aria-pressed": mode === "nearby",
            onclick: () => {
              neighborMode = "nearby";
              drawNeighbors();
            },
          }),
          el("button", {
            type: "button",
            className: "btn btn-xs np-ladder-btn",
            text: `Related (${related.length})`,
            "aria-pressed": mode === "related",
            onclick: () => {
              neighborMode = "related";
              drawNeighbors();
            },
          })
        );
      }

      const body = el("div", { className: mode === "related" ? "np-nb-all" : "np-ladder-near" });
      if (mode === "related") {
        const sorted = [...related].sort((a, b) => b.music_base - a.music_base || b.affinity - a.affinity);
        let placedCur = !active;
        const curLine = () => el("div", { className: "np-ladder-cur border-t border-dashed border-t-primary my-px mx-[5px] pt-px font-sans text-[10px] text-(color:--brass-ink)", text: `→ ${val.toFixed(2)} (current)` });
        for (const item of sorted) {
          const isExact = active && Math.abs(item.music_base - val) < 0.005;
          if (!placedCur && val > item.music_base + 0.0049) {
            body.appendChild(curLine());
            placedCur = true;
          }
          if (isExact) placedCur = true;
          body.appendChild(neighborRow(isExact ? "=" : "·", item, isExact));
        }
        if (!placedCur) body.appendChild(curLine());
      } else if (!active) {
        if (related.length) {
          const picks = [...related]
            .sort((a, b) => b.affinity - a.affinity || b.music_base - a.music_base)
            .slice(0, 4)
            .sort((a, b) => b.music_base - a.music_base);
          for (const item of picks) body.appendChild(neighborRow("·", item, false));
        } else {
          body.appendChild(el("p", { className: "np-ladder-note font-sans text-[11px] text-base-content/48 py-0.5 px-[5px] m-0", text: "Move slider to see nearby graded tracks" }));
        }
      } else {
        // Prefer similar artists/albums/credits within ~±0.08 of the slider.
        const effDist = (n) => {
          const diff = Math.abs(n.music_base - val);
          const bonus = n.affinity > 0 ? Math.min(0.08, 0.025 * Math.log2(1 + n.affinity)) : 0;
          return diff - bonus;
        };
        const rankNear = (a, b) =>
          effDist(a) - effDist(b) || b.affinity - a.affinity || Math.abs(a.music_base - val) - Math.abs(b.music_base - val);

        const above = all.filter((n) => n.music_base > val + 0.0049).sort(rankNear).slice(0, 2).sort((a, b) => b.music_base - a.music_base);
        const exact = all
          .filter((n) => Math.abs(n.music_base - val) <= 0.0049)
          .sort((a, b) => b.affinity - a.affinity || a.title.localeCompare(b.title))
          .slice(0, 2);
        const below = all.filter((n) => n.music_base < val - 0.0049).sort(rankNear).slice(0, 2).sort((a, b) => b.music_base - a.music_base);

        for (const item of above) body.appendChild(neighborRow("↑", item, false));
        for (const item of exact) body.appendChild(neighborRow("=", item, true));
        for (const item of below) body.appendChild(neighborRow("↓", item, false));
      }

      neighborsBox.replaceChildren(el("div", { className: "np-nb mt-2 pt-2 border-t border-dashed border-t-base-300" }, [head, body]));
    }

    drawLadder();
    drawNeighbors();
    fetchNeighbors(nbEntryId).then(() => {
      if (neighborsBox.isConnected) drawNeighbors();
    });
    musicNodes.push(ladderBox, neighborsBox);
    nodes.push(section("Music", musicNodes));

    // One response.
    const responseBox = el("div");
    const drawResponse = () => {
      responseBox.replaceChildren(
        seg(RESPONSES, d.response, (v) => {
          d.response = v;
          drawResponse();
        })
      );
      if (!d.response) return;
      if (d.response !== "cry") {
        responseBox.appendChild(slider("Factor", d.factor, (v) => (d.factor = v)).row);
        responseBox.appendChild(
          el("div", { className: "mix-row grid grid-cols-[190px_minmax(0,_1fr)_64px] items-center gap-y-0.5 gap-x-3 py-[5px] px-0 [&>label]:flex [&>label]:items-center [&>label]:gap-[7px] [&>label]:min-w-0 [&_output]:font-sans [&_output]:text-[12px] [&_output]:text-right [&>label]:text-base-content/48 max-[560px]:grid-cols-[minmax(0,_1fr)_56px] max-[560px]:[&>label]:col-span-full min-[561px]:[.np-body_&]:grid-cols-[74px_minmax(0,_1fr)_44px] max-[560px]:[.np-body_&]:grid-cols-[minmax(0,_1fr)_44px] [.np-body_&]:py-[3px] [.np-body_&]:px-0" }, [
            el("span", { className: "mix-label [.mix-row>&]:flex [.mix-row>&]:items-center [.mix-row>&]:gap-[7px] [.mix-row>&]:min-w-0 max-[560px]:[.mix-row>&]:col-span-full", text: "Sign" }),
            seg(
              [
                ["1", "+"],
                ["-1", "−"],
              ],
              d.sign,
              (v) => {
                d.sign = v;
                drawResponse();
              }
            ),
          ])
        );
      }
      const grid = el("div", { className: "np-anchors grid grid-cols-[minmax(0,_1fr)_64px] gap-y-1 gap-x-2 mt-1 mr-0 mb-0 ml-0 [&_input]:w-full" });
      for (const a of d.anchors) {
        const select = el("select", { "aria-label": "Anchor" }, [
          el("option", { value: "", text: "— anchor —" }),
          ...(palette || []).map((p) => el("option", { value: p.id, text: p.label || p.id, selected: p.id === a.id })),
        ]);
        select.onchange = () => (a.id = select.value);
        const weight = el("input", { type: "number", min: "0", step: "0.1", value: String(a.weight), "aria-label": "Weight" });
        weight.oninput = () => (a.weight = Number(weight.value) || 0);
        grid.append(select, weight);
      }
      responseBox.appendChild(grid);
      if (!palette) {
        api("/api/nrs/v1/palette")
          .then((res) => {
            palette = res.anchors || [];
            if (responseBox.isConnected) drawResponse();
          })
          .catch(() => {});
      }
    };
    drawResponse();
    const given = (entry?.impacts || []).filter((i) => i.section === "responses");
    const responseNodes = [responseBox];
    if (given.length) {
      responseNodes.unshift(
        el(
          "ul",
          { className: "np-list list-none m-0 p-0 [&_li]:flex [&_li]:items-baseline [&_li]:gap-2 [&_li]:py-1 [&_li]:px-0 [&_li]:border-b [&_li]:border-dashed [&_li]:border-b-base-300 [&_li:last-child]:border-b-0" },
          given.map((i) => el("li", {}, [el("span", { className: "t", text: i.title }), el("span", { className: "k [.np-list_&]:font-sans [.np-list_&]:text-[11px] [.np-list_&]:text-base-content/48 [.np-list_&]:whitespace-nowrap", text: i.metric?.value || "" })]))
        )
      );
    }
    nodes.push(section("Response", responseNodes));

    // The track's visual: its MV when NRS has one, graded with a kind.
    const video = data.nrs.videos?.[0];
    const visual = impactOf(entry, "visual");
    const removableVisualId = visual && !visual.shared ? visual.id : null;
    const visualBox = el("div");
    const drawVisual = () => {
      if (d.visualCleared) {
        const undo = el("button", { className: "btn btn-sm", type: "button", text: "Undo" });
        undo.onclick = () => {
          d.visualCleared = false;
          drawVisual().focus();
        };
        visualBox.replaceChildren(
          el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [
            status(removableVisualId ? "Visual grade will be removed when you save." : "No visual"),
            undo,
          ])
        );
        return undo;
      }
      if (!video && !d.visualSet && !d.visualOpen) {
        const add = el("button", { className: "btn btn-sm", type: "button", text: "+ Grade a visual" });
        add.onclick = () => {
          d.visualOpen = true;
          drawVisual();
        };
        visualBox.replaceChildren(add);
        return;
      }
      const scoreOut = el("p", { className: "np-sub np-visual-score" });
      const drawScore = () => {
        const v = visualScore(Number(d.visualKind), d.visualBase / 100, d.visualUnique / 100);
        scoreOut.textContent = `Visual ${v.toFixed(2)}${d.visualDirty ? " · unsaved" : d.visualSet ? "" : " · not graded yet"}`;
      };
      const current = VISUAL_KINDS.find(([value]) => value === d.visualKind);
      // An uncommon kind already picked keeps the full list open.
      const more = d.visualMore || !current?.[2];
      const kindButton = ([value, label]) =>
        el("button", {
          type: "button",
          title: `${label} (×${value})`,
          "aria-pressed": value === d.visualKind,
          onclick: () => {
            d.visualKind = value;
            d.visualDirty = true;
            drawVisual();
          },
        }, [el("span", { text: label }), el("small", { text: value })]);
      const kinds = el("div", { className: "np-kinds flex flex-wrap gap-1 mt-0.5 mr-0 mb-1.5 ml-0 [&_button]:inline-flex [&_button]:items-baseline [&_button]:gap-[5px] [&_button]:border [&_button]:border-base-300 [&_button]:bg-transparent [&_button]:py-[3px] [&_button]:px-2 [&_button]:text-[12px] [&_button]:cursor-pointer [&_button]:text-left [&_button:hover]:text-(color:--brass-ink) pointer-coarse:[&_button]:min-h-11", role: "group", "aria-label": "Visual kind" }, [
        ...VISUAL_KINDS.filter(([, , common]) => common || more).map(kindButton),
      ]);
      if (current?.[2]) {
        kinds.appendChild(
          el("button", {
            type: "button",
            className: "np-kinds-more [.np-kinds_&]:border-dashed [.np-kinds_&]:text-base-content/68",
            text: more ? "Fewer ▴" : "More ▾",
            title: more ? "Only the kinds songs usually have" : "Kinds songs rarely have: anime, gacha art, album art…",
            onclick: () => {
              d.visualMore = !more;
              drawVisual();
            },
          })
        );
      }
      const visualSlider = (label, key) =>
        slider(label, d[key], (x) => {
          d[key] = x;
          d.visualDirty = true;
          drawScore();
        }).row;
      drawScore();
      visualBox.replaceChildren(kinds, visualSlider("Base", "visualBase"), visualSlider("Unique", "visualUnique"), scoreOut);
      if (removableVisualId || !d.visualSet) {
        const clear = el("button", {
          className: "btn btn-sm",
          type: "button",
          text: removableVisualId ? "Remove visual grade" : "× No visual",
        });
        clear.onclick = () => {
          d.visualCleared = true;
          drawVisual().focus();
        };
        visualBox.appendChild(el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [clear]));
        return clear;
      }
    };
    drawVisual();
    nodes.push(
      section(video ? "MV" : "Visual", [
        video
          ? el("img", { className: "np-media block w-full aspect-[16_/_9] object-cover border border-base-300 mt-1 mr-0 mb-1.5 ml-0 [&[hidden]]:hidden [&.np-art]:h-auto [&.np-art]:max-h-[420px] [&.np-art]:aspect-[auto] [&.np-art]:object-contain [&.np-art]:bg-base-200", src: `https://i.ytimg.com/vi/${video.youtube}/hqdefault.jpg`, alt: video.label || "", loading: "lazy" })
          : null,
        visualBox,
      ])
    );

    const save = actionButton("Save score", async () => {
      const set = [];
      const add = [];
      if (d.musicDirty) set.push({ kind: "music", music_base: (d.music / 100).toFixed(2) });
      const removeVisual = d.visualCleared ? removableVisualId : null;
      if (d.visualDirty && !d.visualCleared) {
        set.push({
          kind: "visual",
          visual_kind: d.visualKind,
          base: (d.visualBase / 100).toFixed(2),
          unique: (d.visualUnique / 100).toFixed(2),
        });
      }
      if (d.response) {
        const anchors = d.anchors.filter((a) => a.id && a.weight > 0);
        if (!anchors.length) throw new Error("Pick an anchor for the response.");
        const r = { kind: d.response };
        if (d.response !== "cry") {
          r.factor = (d.factor / 100).toFixed(2);
          r.sign = d.sign;
        }
        anchors.forEach((a, i) => {
          r[`anchor${i + 1}`] = a.id;
          r[`weight${i + 1}`] = String(a.weight);
        });
        add.push(r);
      }
      if (!set.length && !add.length && !removeVisual) throw new Error("Nothing changed.");
      await postJson("/api/nrs/score", {
        ...(entry ? { nrs_id: entry.id } : { entry_id: target.entry_id }),
        set,
        add,
        ...(removeVisual ? { remove_visual: removeVisual } : {}),
      });
      refresh();
      return "Saved.";
    });
    saveScore = save.run;
    nodes.push(el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [save.btn, save.statusEl]));

    // Albums: the one it's playing from first, then the ones NRS has.
    if (data.nrs.albums?.length) {
      nodes.push(section("Albums", data.nrs.albums.map((a) => renderAlbum(a))));
    }
    nodes.push(el("p", { className: "np-hint font-sans text-[10px] text-base-content/48 mt-3 mr-0 mb-0 ml-0", text: "n toggles · 1–9, 0 set music · s saves" }));
    return nodes;
  }

  function renderDuplicates(data) {
    const dupes = data.nrs.duplicates;
    return section(`${dupes.length} NRS entries for this song`, [nrsDuplicatesPanel(dupes, refresh)]);
  }

  function renderAlbum(album) {
    const key = album.id || `lib:${album.entry_id}`;
    const visual = impactOf(album, "visual");
    const d = (draft.albums[key] ||= {
      base: Math.round(numParam(visual, "base", 0.5) * 100),
      unique: Math.round(numParam(visual, "unique", 0.5) * 100),
    });
    const head = el("div", { className: "np-album-head flex items-baseline gap-2" }, [
      el("span", { className: "t", text: album.title || "(untitled)" }),
      album.from_release ? el("span", { className: "k [.np-list_&]:font-sans [.np-list_&]:text-[11px] [.np-list_&]:text-base-content/48 [.np-list_&]:whitespace-nowrap", text: "playing from" }) : null,
      album.link ? el("a", { href: album.link, target: "_blank", rel: "noopener", text: "NRS ↗" }) : null,
    ]);
    const nodes = [head, el("p", { className: "np-sub", text: album.id ? scoreLine(album) : "Not in NRS yet. Grading its art adds it." })];
    if (album.id) {
      const img = el("img", { className: "np-media np-art block w-full aspect-[16_/_9] object-cover border border-base-300 mt-1 mr-0 mb-1.5 ml-0 [&[hidden]]:hidden [&.np-art]:h-auto [&.np-art]:max-h-[420px] [&.np-art]:aspect-[auto] [&.np-art]:object-contain [&.np-art]:bg-base-200", alt: "", loading: "lazy", hidden: true });
      nodes.push(img);
      api(`/api/nrs/v1/entries/${encodeURIComponent(album.id)}/media`)
        .then((m) => {
          if (m.images?.length) {
            img.src = m.images[0].url;
            img.hidden = false;
          }
        })
        .catch(() => {});
    }
    nodes.push(slider("Art base", d.base, (x) => (d.base = x)).row, slider("Unique", d.unique, (x) => (d.unique = x)).row);
    const save = actionButton("Save album art", async () => {
      await postJson("/api/nrs/score", {
        ...(album.id ? { nrs_id: album.id } : { entry_id: album.entry_id }),
        set: [{ kind: "visual", base: (d.base / 100).toFixed(2), unique: (d.unique / 100).toFixed(2) }],
      });
      refresh();
      return "Saved.";
    });
    nodes.push(el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [save.btn, save.statusEl]));
    return el("div", { className: "np-album py-2 px-0 border-b border-b-base-300 last:border-b-0" }, nodes);
  }

  // ---- Relations ----

  function relationLabel(s) {
    const incoming = s.direction === "incoming";
    if (s.kind === "contains") return incoming ? "On" : "Contains";
    return `${s.kind} ${incoming ? "from" : "of"}`;
  }

  async function renderRelations(data, stale) {
    const target = data.target;
    const entry = data.nrs.entry;
    const nodes = [el("p", { className: "np-title [font-family:var(--serif)] text-[17px] leading-[1.25] mt-0 mr-0 mb-1 ml-0 [overflow-wrap:anywhere]", text: target.title || "(untitled)" })];
    if (!entry) {
      const add = actionButton("Add to NRS", async () => {
        await postJson("/api/nrs/score", { entry_id: target.entry_id });
        refresh();
        return "Added.";
      });
      nodes.push(status("Not in NRS yet, so it has no relations there."), el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [add.btn, add.statusEl]));
      return nodes;
    }
    const path = `/api/nrs/v1/entries/${encodeURIComponent(entry.id)}/related`;
    const related = await api(path);
    if (stale()) return [];
    const suggestions = related.suggestions || [];
    const pending = suggestions.filter((s) => !s.relation_exists);
    const approve = async (picked) => {
      await postJson(path, { items: picked.map((s) => ({ store_id: s.target.store_id, kind: s.kind, direction: s.direction })) });
      refresh();
      return "Added to NRS.";
    };
    if (!suggestions.length) {
      nodes.push(status("No relations suggested."));
      return nodes;
    }
    const list = el("ul", { className: "np-list list-none m-0 p-0 [&_li]:flex [&_li]:items-baseline [&_li]:gap-2 [&_li]:py-1 [&_li]:px-0 [&_li]:border-b [&_li]:border-dashed [&_li]:border-b-base-300 [&_li:last-child]:border-b-0" });
    for (const s of suggestions) {
      const li = el("li", { className: s.relation_exists ? "is-done" : "" }, [
        el("span", { className: "k [.np-list_&]:font-sans [.np-list_&]:text-[11px] [.np-list_&]:text-base-content/48 [.np-list_&]:whitespace-nowrap", text: relationLabel(s) }),
        el("span", { className: "t", text: s.target.title }),
      ]);
      if (s.relation_exists) {
        li.appendChild(el("span", { className: "k [.np-list_&]:font-sans [.np-list_&]:text-[11px] [.np-list_&]:text-base-content/48 [.np-list_&]:whitespace-nowrap", text: "in NRS" }));
      } else {
        li.appendChild(actionButton("Approve", () => approve([s])).btn);
      }
      list.appendChild(li);
    }
    nodes.push(el("p", { className: "np-sub", text: `${pending.length} to review · suggested by the music store` }), list);
    if (pending.length > 1) {
      const all = actionButton(`Approve all ${pending.length}`, () => approve(pending));
      nodes.push(el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [all.btn, all.statusEl]));
    }
    return nodes;
  }

  // ---- Library ----

  function editionLabel(ed) {
    return friendlyType(editionKind(ed));
  }

  function renderLibrary(entry) {
    const nodes = [el("p", { className: "np-title [font-family:var(--serif)] text-[17px] leading-[1.25] mt-0 mr-0 mb-1 ml-0 [overflow-wrap:anywhere]", text: entry.title || "(untitled)" })];
    if (nrs && !nrs.available && !nrs.absent) {
      nodes.push(status(`NRS isn't reachable${nrs.nrs_url ? ` at ${nrs.nrs_url}` : ""}, so only library fixes are shown.`));
    }
    const open = el("button", { className: "btn btn-sm", type: "button", text: "Open in library", onclick: () => viewEntry(entryId) });
    const editions = entry.editions || [];
    if (editions.length <= 1) {
      nodes.push(status("No other editions of this track."), el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [open]));
      return nodes;
    }
    const titleOf = new Map(editions.map((e) => [e.entry_id, e.title]));
    const list = el("ul", { className: "np-list list-none m-0 p-0 [&_li]:flex [&_li]:items-baseline [&_li]:gap-2 [&_li]:py-1 [&_li]:px-0 [&_li]:border-b [&_li]:border-dashed [&_li]:border-b-base-300 [&_li:last-child]:border-b-0" });
    for (const ed of editions) {
      const scores = ed.rank_target === ed.entry_id ? "own work" : `scores as ${titleOf.get(ed.rank_target) || ed.rank_target}`;
      list.appendChild(
        el("li", {}, [
          el("span", { className: "k [.np-list_&]:font-sans [.np-list_&]:text-[11px] [.np-list_&]:text-base-content/48 [.np-list_&]:whitespace-nowrap", text: editionLabel(ed) }),
          el("button", {
            className: "t np-link hover:underline",
            type: "button",
            text: (ed.title || "(untitled)") + (ed.is_current ? " (playing)" : ""),
            onclick: () => viewEntry(ed.entry_id),
          }),
          el("span", { className: "k [.np-list_&]:font-sans [.np-list_&]:text-[11px] [.np-list_&]:text-base-content/48 [.np-list_&]:whitespace-nowrap", text: scores }),
        ])
      );
    }
    nodes.push(section("Editions", [list]));

    // The original has nothing to fix from here; its editions are fixed
    // from their own side, while they play.
    const current = editions.find((e) => e.is_current);
    const others = editions.filter((e) => !e.is_current);
    if (!current || current.is_default || !others.length) {
      nodes.push(el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [open]));
      return nodes;
    }
    const known = TRANSFORMATIONS.flatMap(([, opts]) => opts.map(([v]) => v));
    const currentKind = known.includes(current.transformation) ? current.transformation : "";
    const kind = el(
      "select",
      { "aria-label": "Edition kind" },
      TRANSFORMATIONS.map(([group, opts]) =>
        el(
          "optgroup",
          { label: group },
          opts.map(([v, label]) => el("option", { value: v, text: label, selected: v === currentKind }))
        )
      )
    );
    const fallback = others.find((e) => e.is_default) || others[0];
    const original = el(
      "select",
      { "aria-label": "Original" },
      others.map((e) => el("option", { value: String(e.entry_id), text: e.title || String(e.entry_id), selected: e === fallback }))
    );
    const save = actionButton("Save", async () => {
      await postJson("/api/relations/derive", {
        original: Number(original.value),
        derived: current.entry_id,
        transformation: kind.value || null,
      });
      // `LibraryChanges` reloads the drawer and the dock.
      return "Saved.";
    });
    nodes.push(
      section("Fix the playing edition", [
        el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [el("span", { text: "Playing edition:" }), kind, el("span", { text: "of" }), original]),
        el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [save.btn, open, save.statusEl]),
      ])
    );
    return nodes;
  }

  // ---- keyboard ----

  document.addEventListener("keydown", (e) => {
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    const active = document.activeElement;
    const typing =
      active && (active.tagName === "TEXTAREA" || active.tagName === "SELECT" || (active.tagName === "INPUT" && active.type !== "range"));
    if (typing || !Player.hasTrack()) return;
    if (e.key === "n") {
      e.preventDefault();
      toggle();
      return;
    }
    if (!isOpen() || shownTab() !== "score" || !musicInput?.input.isConnected) return;
    if (/^[0-9]$/.test(e.key)) {
      e.preventDefault();
      musicInput.input.value = String(e.key === "0" ? 100 : Number(e.key) * 10);
      musicInput.input.dispatchEvent(new Event("input"));
    } else if (e.key === "s") {
      e.preventDefault();
      saveScore?.();
    }
  });

  barBtn.addEventListener("click", () => toggle());
  closeBtn.addEventListener("click", () => toggle(false));
  LibraryChanges.subscribe(() => {
    if (entryId == null) return;
    draft = null;
    forget();
    if (isOpen()) load();
  });

  return { track, toggle };
})();
