// @ts-check
import { S } from "./state.js";
import { api, friendlyType, postJson, setStatus } from "./api.js";
import { artBox, coverUrl } from "./art.js";
import { Backend } from "./backend.js";
import { PLATFORM_COLOR, providerLabel } from "./consts.js";
import { playerStageEmptyEl, playerStageWrapEl } from "./dom.js";
import { EdgeSpotifyTrack, playableQuality } from "./edge-spotify.js";
import { editionKind, fillEditions, preferPill, preferToggle } from "./editions.js";
import { entryLink } from "./entry-edit.js";
import { viewEntry } from "./entry-view.js";
import { ICON_PATHS, svgIcon } from "./icons.js";

// A provider as its icon (name on hover/for screen readers); unknown ones stay text.
function providerBadge(provider) {
  if (!ICON_PATHS[provider]) return provider;
  const b = el("span", { className: "inline-flex items-center align-middle", title: providerLabel(provider), "aria-label": providerLabel(provider), role: "img" });
  b.innerHTML = svgIcon(provider, 16);
  return b;
}
import { LibraryChanges } from "./library-changes.js";
import { Native } from "./native-bridge.js";
import { Playlists } from "./playlists.js";
import { PlayLog } from "./playlog.js";
import { getMirrorVideo, getSmartTransitions, getSpotifyEdgeQuality, getSpotifyEdgeStream, isProviderAllowed, sortByProviderPreference } from "./prefs.js";
import { Remote } from "./remote.js";
import { Server } from "./server.js";
import { YouTubeMode } from "./settings.js";
import { SPOTIFY_TRACK_PREFIX, Spotify } from "./spotify.js";
import { el } from "./util.js";

// ---------- player: persistent bottom bar + floating dock ----------
//
// Lives outside `main` and is never rebuilt when the library view
// re-renders — browsing to a different entry only ever touches `main`'s
// contents, so whatever's mounted here (a YouTube iframe, a Spotify
// Connect session) keeps running. The bar is always-visible transport
// (title, prev/play-pause/next); the dock is the actual video/embed
// surface, collapsible without tearing down what's mounted in it.
//
// Two halves: the *view* (bar, dock, queue panel, device picker) renders
// the server's session snapshot on every device; the *engine* (the
// provider adapters below) only runs on the active device, mounting
// whatever the snapshot says is current and reporting back what it does.
export const Player = (() => {
  const barEl = document.getElementById("player-bar");
  const dockEl = document.getElementById("player-dock");
  const surfaceEl = document.getElementById("player-dock-surface");
  const switchEl = document.getElementById("player-dock-switch");
  const dockQueueEl = document.getElementById("player-dock-queue");
  const dockEditionsEl = document.getElementById("player-dock-editions");
  const artBtn = document.getElementById("player-bar-art");
  const thumbImg = document.getElementById("player-bar-thumb");
  const titleBtn = document.getElementById("player-bar-title");
  const subEl = document.getElementById("player-bar-sub");
  const shuffleBtn = document.getElementById("player-bar-shuffle");
  const prevBtn = document.getElementById("player-bar-prev");
  const playPauseBtn = document.getElementById("player-bar-playpause");
  const playPauseIcon = document.getElementById("player-bar-playpause-icon");
  const nextBtn = document.getElementById("player-bar-next");
  const repeatBtn = document.getElementById("player-bar-repeat");
  const devicesBtn = document.getElementById("player-bar-devices");
  const devicesEl = document.getElementById("player-devices");
  const remoteStripEl = document.getElementById("player-dock-remote-strip");
  document.getElementById("player-dock-remote-strip-take").addEventListener("click", () =>
    Remote.command({ type: "transfer", to: Remote.playHereId }).catch(() => {})
  );
  const expandBtn = document.getElementById("player-bar-expand");
  const expandIcon = document.getElementById("player-bar-expand-icon");
  const progressEl = document.getElementById("player-bar-progress");
  const seekInput = document.getElementById("player-bar-seek");
  const timeElapsedEl = document.getElementById("player-bar-time-elapsed");
  const timeTotalEl = document.getElementById("player-bar-time-total");
  const volumeBar = document.getElementById("player-bar-volume");
  const muteBtn = document.getElementById("player-bar-mute");
  const volumePlayerSlider = document.getElementById("player-bar-volume-player-slider");
  const volumeGlobalSlider = document.getElementById("player-bar-volume-global-slider");
  const volumePlayerIcon = document.getElementById("player-bar-volume-player-icon");

  // Static icons that never change; the dynamic ones (play/pause, expand,
  // repeat's off/all/one, mute) are (re)rendered as state changes.
  shuffleBtn.innerHTML = svgIcon("shuffle", 13);
  prevBtn.innerHTML = svgIcon("skip-back", 16);
  nextBtn.innerHTML = svgIcon("skip-forward", 16);
  playPauseIcon.innerHTML = svgIcon("play", 15);
  repeatBtn.innerHTML = svgIcon("repeat", 13);
  devicesBtn.innerHTML = svgIcon("speaker", 15);
  expandIcon.innerHTML = svgIcon("chevron-down", 14);

  // Latest session snapshot from the server (see `Remote`).
  let snap = null;
  let onChangeCallback = null;
  let currentTitle = "";

  // ---- engine state: only meaningful while this tab is the active
  // device ----
  //
  // `provider` is what's mounted *here* (null otherwise); `mountedKey` is
  // the `track_seq|source` that mount is for, so a snapshot naming a
  // different track (or an explicitly switched source) remounts.
  let provider = null;
  let mountedKey = null;
  // The source the user chose by hand (switcher or finder): the allow-list
  // does not apply to it. A source pinned to a queue item (radio, runs) is
  // not a choice, and is filtered like any other.
  let handPicked = null;
  let mountedTrackSeq = null;
  // The server's `playing` as of the last snapshot — play/pause is only
  // driven on a *change* of it (see `reconcileEngine`).
  let lastSnapPlaying = null;
  let lastSeekSeq = null;
  // What the embed itself says. `null` right after a mount (not known
  // yet), so its first real state always gets reported.
  let localPlaying = null;
  let localControllable = false;
  let endedReported = false;
  let ytPlayer = null;
  // The track and video a YouTube "doesn't allow embedding" error was
  // already retried for (`mountYoutube`'s onError).
  let ytRetried = null;
  // SoundCloud Widget JS API instance for whichever iframe is currently
  // mounted (see `mountSoundcloud`) — null whenever `provider` isn't
  // "soundcloud" or the widget hasn't fired its READY event yet.
  let scWidget = null;
  // NicoNico's embed talks over `window.postMessage`, not a JS API object —
  // `nicoIframe` is the postMessage target and `nicoPlayerId` the id both
  // sides tag every message with (see `mountNicovideo`/`nicoPostMessage`),
  // bumped per mount so a stray message from a since-replaced iframe is
  // ignored instead of corrupting the newly mounted one's state.
  let nicoIframe = null;
  let nicoPlayerId = 0;
  let nicoPlaying = false;
  // A Spotify track mounted paused (a transfer of a paused session) isn't
  // sent to the Connect device until the first play — `{ ids, positionMs }`.
  let spotifyPending = null;
  // Smart transitions: the album run handed to Spotify in one play
  // request. `items[i]` (`{ entry_id, source }`) plays as `ids[i]`, and
  // `idx` is the one playing now (see `spotifyRunFor`).
  let spotifyRun = null;
  // The Spotify track id mounted now (see `holdSpotify`).
  let spotifyMountedId = null;
  // A Spotify track streamed from the edge instead (`edge-spotify.js`);
  // `provider` is "spotify" then too. The element is kept between tracks.
  let edgeTrack = null;
  let edgeAudio = null;
  // The run item Spotify moved on to by itself, reported as the end of
  // the one before (`reportAdvanced`): once the server's snapshot names
  // it, the engine adopts what's already playing instead of remounting.
  let adoptPending = null;
  let expanded = false;
  let expandedBeforeStage = false;
  // Whether the dock is currently overlaid on Player mode's big stage
  // (see `setStageMode`) instead of floating over Library/Graph. Affects
  // whether the "up next" panel renders the full queue or just what's
  // ahead (`renderDockQueue`) and whether the bar's collapse chevron is
  // allowed to hide the dock (it isn't, in stage mode — see the CSS rule
  // for `body.player-stage #player-bar-expand`).
  let stageMode = false;
  // The `#player-stage-mount` placeholder to overlay the dock onto while
  // `stageMode` is active — see `syncStagePosition`.
  let stageMountEl = null;
  // Bumped on every mount/unmount. Spotify.play() and the widget API
  // loaders are async and can resolve after the user has moved on — each
  // adapter checks its own snapshot against the live value to notice
  // it's stale.
  let mountToken = 0;
  // The current track's sources in preference order (see `mount`) and
  // which one is mounted — `sourceFailed` walks forward through them so an
  // unplayable source (an embed-blocked YouTube video, say) falls back to
  // the next-best one instead of skipping the whole track.
  let currentSources = [];
  let currentSourceIdx = 0;

  function isActive() {
    // In the native shell the service plays (native-device.js); this page
    // never mounts an embed.
    return !Native.available && !!snap && snap.active_device === Remote.deviceId;
  }

  // Playback is on this device, for what the UI says. Not the same as
  // `isActive`: in the native shell the page never plays, the shell's
  // service does (native-device.js).
  function isHere() {
    return !!snap && snap.active_device === Remote.playHereId;
  }

  function hasTrack() {
    return !!snap?.current;
  }

  // ---- reporting (active device only) ----

  let lastReportAt = 0;

  function report(fields) {
    if (!isActive() || mountedTrackSeq == null) return;
    // `play_seq` lets the server drop a "playing" sent before this page heard of a pause.
    Remote.report({ track_seq: mountedTrackSeq, play_seq: snap?.play_seq, ...fields });
  }

  // Natural end of track, or an unplayable source to skip past: the
  // server advances the queue (or repeats) for everyone.
  function reportEnded(token) {
    if (token !== mountToken || endedReported) return;
    endedReported = true;
    report({ ended: true });
  }

  // Spotify went on to the run's next track by itself: the server
  // advances to it, and `reconcileEngine` adopts it as already playing.
  function reportAdvanced(token, next) {
    if (token !== mountToken || endedReported) return;
    endedReported = true;
    adoptPending = next;
    report({ ended: true, next });
  }

  // ---- uniform progress: elapsed/duration + seek ----
  //
  // `progress` is the position (seconds) as of `at` (performance.now()),
  // advancing while `playing`. The active device feeds it from its
  // embed's own position (`engineProgress`), every other device from the
  // snapshot (`onSnapshot`); one ticker renders it either way.
  //
  // Neither embed pushes a continuous time update: YouTube's IFrame API is
  // pull-only (getCurrentTime/getDuration) and Spotify's SDK only fires
  // `player_state_changed` on play/pause/seek/track-change. A poll loop,
  // swapped out per-provider in mountSource(), covers both uniformly and
  // doubles as the Spotify end-of-track detector (see below) since the
  // SDK has no `ended` event of its own.
  let progress = { pos: 0, at: 0, playing: false, duration: 0 };
  let progressTimer = null;
  let seeking = false;
  // After a seek, an embed's position that disagrees with the target by
  // more than SEEK_TOLERANCE (seconds) is taken as pre-seek and ignored,
  // for up to SEEK_SETTLE_MS.
  const SEEK_TOLERANCE = 1;
  const SEEK_SETTLE_MS = 2000;
  let seekSettleUntil = 0;
  let lastSpotifyPlaying = false;
  let lastSpotifyPosition = 0;
  let lastSpotifyDuration = 0;

  // The OS media controls' state (see `syncMediaSession`).
  const mediaSession = "mediaSession" in navigator ? navigator.mediaSession : null;
  // What the playing source says about the artist (YouTube's channel,
  // Spotify's artists); the session itself only knows the title.
  let engineArtist = "";
  // The last `mounted` report (provider, identifier, art), resent when
  // the artist arrives.
  let lastMounted = null;
  let mediaMetaKey = null;
  let mediaPositionAt = 0;
  const mediaActions = {};

  // A `.bar-range`'s filled part, from its value. Needed after every
  // change, scripted or dragged: CSS can't read an input's value.
  function paintRange(input) {
    const min = Number(input.min) || 0;
    const span = (Number(input.max) || 100) - min;
    const pct = span > 0 ? ((Number(input.value) - min) / span) * 100 : 0;
    input.style.setProperty("--fill", `${pct}%`);
  }

  for (const input of barEl.querySelectorAll(".bar-range")) {
    input.addEventListener("input", () => paintRange(input));
    paintRange(input);
  }

  // `.marquee` boxes (the bar's title and sub line): when the text in
  // `.marquee-inner` is wider than the box, pan it across instead of
  // ellipsizing, at a steady speed whatever its length. Re-measured on
  // every text change and box resize; reduced motion keeps the ellipsis.
  const Marquee = (() => {
    const SPEED = 30; // px/s while panning
    const reduceMotion = matchMedia("(prefers-reduced-motion: reduce)");
    function measure(box) {
      const inner = box.querySelector(".marquee-inner");
      const overflow = inner.getBoundingClientRect().width - box.clientWidth;
      const scroll = overflow > 1 && !reduceMotion.matches;
      // Pans take 60% of the cycle (there and back), holds the rest.
      const duration = Math.max(6, (2 * overflow) / SPEED / 0.6);
      const shift = `${-Math.ceil(overflow)}px`;
      const restart = scroll && box.style.getPropertyValue("--marquee-shift") !== shift;
      box.style.setProperty("--marquee-shift", shift);
      box.style.setProperty("--marquee-duration", `${duration.toFixed(1)}s`);
      if (restart) {
        box.classList.remove("is-scrolling");
        void box.offsetWidth; // a reflow, so the re-add restarts the pan
      }
      box.classList.toggle("is-scrolling", scroll);
    }
    const observer = new ResizeObserver((entries) => entries.forEach((e) => measure(e.target)));
    return {
      watch(box) {
        observer.observe(box);
      },
      // Replaces the text, restarting the pan from the start when it changed.
      set(box, nodes) {
        const inner = box.querySelector(".marquee-inner");
        box.classList.remove("is-scrolling");
        inner.replaceChildren(...nodes);
        measure(box);
      },
    };
  })();

  Marquee.watch(titleBtn);
  Marquee.watch(subEl);

  function formatTime(seconds) {
    if (!Number.isFinite(seconds) || seconds < 0) seconds = 0;
    const m = Math.floor(seconds / 60);
    const s = Math.floor(seconds % 60);
    return `${m}:${String(s).padStart(2, "0")}`;
  }

  function progressNow() {
    let p = progress.pos;
    if (progress.playing) p += (performance.now() - progress.at) / 1000;
    return progress.duration > 0 ? Math.min(p, progress.duration) : p;
  }

  function renderProgress() {
    progressEl.hidden = !(progress.duration > 0);
    if (seeking || progressEl.hidden) return;
    const position = progressNow();
    seekInput.max = String(Math.max(1, Math.round(progress.duration)));
    seekInput.value = String(Math.round(position));
    paintRange(seekInput);
    timeElapsedEl.textContent = formatTime(position);
    timeTotalEl.textContent = formatTime(progress.duration);
  }

  setInterval(renderProgress, 500);

  // The embed's own position, from whichever poll loop is running. Sent
  // on to the server every couple of seconds; the server only rebroadcasts
  // it when it drifts from what remotes are already extrapolating.
  //
  // Ignored until the embed has reported a real play/pause state: before
  // that, positions are pre-start placeholders (YouTube says 0 before its
  // `start` seek lands), and reporting them — or "not playing" — would
  // make the server pause the session and rewind it to 0.
  function engineProgress(position, duration) {
    PlayLog.progress(position);
    if (localPlaying === null) return;
    if (performance.now() < seekSettleUntil && Math.abs(position - progressNow()) > SEEK_TOLERANCE) return;
    progress = { pos: position, at: performance.now(), playing: localPlaying, duration };
    renderProgress();
    syncMediaSession();
    const now = performance.now();
    if (now - lastReportAt < 2000) return;
    lastReportAt = now;
    report({
      playing: localPlaying,
      position_ms: Math.round(position * 1000),
      duration_ms: Math.round(duration * 1000),
    });
  }

  // The embed's own play/pause state (and whether it can be controlled at
  // all yet). Reported immediately when it changes.
  function engineState(isPlaying, controllable) {
    const changed = isPlaying !== localPlaying;
    progress = { pos: progressNow(), at: performance.now(), playing: isPlaying, duration: progress.duration };
    localPlaying = isPlaying;
    localControllable = controllable;
    renderPlayPause();
    syncMediaSession(true);
    if (changed) report({ playing: isPlaying, position_ms: Math.round(progress.pos * 1000) });
  }

  function stopProgressPolling() {
    if (progressTimer) {
      clearInterval(progressTimer);
      progressTimer = null;
    }
  }

  function startYoutubeProgressPolling() {
    stopProgressPolling();
    progressTimer = setInterval(() => {
      if (!ytPlayer || typeof ytPlayer.getCurrentTime !== "function") return;
      const duration = ytPlayer.getDuration();
      if (!duration) return;
      engineProgress(ytPlayer.getCurrentTime(), duration);
    }, 500);
  }

  function startSpotifyProgressPolling(token, spotifyId) {
    stopProgressPolling();
    lastSpotifyPlaying = false;
    lastSpotifyPosition = 0;
    lastSpotifyDuration = 0;
    progressTimer = setInterval(async () => {
      if (spotifyPending || adoptPending) return;
      const state = await Spotify.getCurrentState();
      if (!state || token !== mountToken || adoptPending) return;
      const position = state.position / 1000;
      const duration = state.duration / 1000;
      // Another track's position (the one before, until the play request
      // lands) isn't this one's.
      const ours = isSpotifyTrack(state.track_window?.current_track, spotifyId);
      if (ours) engineProgress(position, duration);
      // The SDK has no distinct "ended" event — a track that finished on
      // its own reports paused at position 0 right after having been
      // playing near the end, which a user pause/seek back to 0 wouldn't.
      // At the end of a run that can be the run's first track, so the
      // check doesn't need it to be ours.
      const wasNearEnd = lastSpotifyDuration > 0 && lastSpotifyPosition >= lastSpotifyDuration - 1.2;
      if (lastSpotifyPlaying && state.paused && state.position === 0 && wasNearEnd) {
        reportEnded(token);
      }
      if (!ours) return;
      lastSpotifyPlaying = !state.paused;
      lastSpotifyPosition = position;
      lastSpotifyDuration = duration;
    }, 500);
  }

  // `track` (an SDK track object) is `spotifyId`, also when Spotify
  // relinked it to another market's copy.
  function isSpotifyTrack(track, spotifyId) {
    return !!track && (track.id === spotifyId || track.linked_from?.id === spotifyId);
  }

  // SoundCloud's Widget API is callback-, not promise-based, and has no
  // "ended" event distinct from FINISH (bound where the widget is created,
  // in `mountSoundcloud`) — this loop only has to cover position/duration.
  function startSoundcloudProgressPolling() {
    stopProgressPolling();
    progressTimer = setInterval(() => {
      if (!scWidget) return;
      scWidget.getDuration((durationMs) => {
        if (!durationMs || provider !== "soundcloud") return;
        scWidget.getPosition((positionMs) => {
          if (provider !== "soundcloud") return;
          engineProgress(positionMs / 1000, durationMs / 1000);
        });
      });
    }, 500);
  }

  seekInput.addEventListener("input", () => {
    seeking = true;
    timeElapsedEl.textContent = formatTime(Number(seekInput.value));
  });
  seekInput.addEventListener("change", () => {
    seeking = false;
    seekToSeconds(Number(seekInput.value));
  });

  // A seek from this device (the bar, the OS media controls). Shown right
  // away. The active device seeks its embed now too, rather than a round
  // trip later when the server bumps `seek_seq` (`reconcileEngine` then
  // finds it already there); other devices leave it to the active one.
  function seekToSeconds(seconds) {
    const d = progress.duration;
    const value = Math.max(0, d > 0 ? Math.min(seconds, d) : seconds);
    if (isActive() && mountedKey !== null) engineSeek(value);
    else {
      progress = { ...progress, pos: value, at: performance.now() };
      renderProgress();
    }
    syncMediaSession(true);
    Remote.command({ type: "seek", position_ms: Math.round(value * 1000) }).catch(() => {});
  }

  function engineSeek(seconds) {
    if (provider === "youtube" && ytPlayer?.seekTo) ytPlayer.seekTo(seconds, true);
    else if (edgeTrack) edgeTrack.seek(seconds * 1000);
    else if (provider === "spotify") {
      if (spotifyPending) spotifyPending.positionMs = seconds * 1000;
      else Spotify.seek(seconds * 1000).catch(() => {});
    } else if (provider === "soundcloud" && scWidget) scWidget.seekTo(seconds * 1000);
    else if (provider === "nicovideo") nicoPostMessage({ eventName: "seek", data: { time: seconds * 1000 } });
    seekSettleUntil = performance.now() + SEEK_SETTLE_MS;
    progress = { ...progress, pos: seconds, at: performance.now() };
    renderProgress();
  }

  function enginePlay() {
    if (provider === "youtube" && ytPlayer?.playVideo) ytPlayer.playVideo();
    else if (edgeTrack) edgeTrack.play();
    else if (provider === "spotify") {
      if (spotifyPending) {
        const { ids, positionMs, token } = spotifyPending;
        spotifyPending = null;
        startSpotify(ids, positionMs, token);
      } else Spotify.resume().catch(() => {});
    } else if (provider === "soundcloud" && scWidget) scWidget.play();
    else if (provider === "nicovideo") nicoPostMessage({ eventName: "play" });
  }

  function enginePause() {
    if (provider === "youtube" && ytPlayer?.pauseVideo) ytPlayer.pauseVideo();
    else if (edgeTrack) edgeTrack.pause();
    else if (provider === "spotify" && !spotifyPending) Spotify.pause().catch(() => {});
    else if (provider === "soundcloud" && scWidget) scWidget.pause();
    else if (provider === "nicovideo") nicoPostMessage({ eventName: "pause" });
  }

  // ---- volume: two 0..100 dials whose product is the effective volume,
  // applied to whichever provider is mounted in its own scale (YouTube:
  // 0..100, Spotify SDK and NicoNico: 0..1) ----
  //
  // - "global" scales everything together.
  // - "player" is per-provider — a separate value for each provider, and
  //   the dial shows the one for whichever is playing, so it doubles as a
  //   balance control between them.
  //
  // Both are part of the shared session (any device's sliders steer the
  // active device's volume). A session that has none yet is seeded from
  // this browser's old per-browser settings, if it has any.
  let volumeGlobal = 80;
  let volumeByProvider = {};
  let muted = false;
  // Snapshots arriving while a slider is being dragged would otherwise
  // yank it back to a value that's already been superseded.
  let volumeEditedAt = 0;
  let volumeSeeded = false;
  let volumeSendTimer = null;
  let volumePending = {};

  function seedVolume() {
    if (volumeSeeded) return;
    volumeSeeded = true;
    const seed = { type: "volume", seed: true, by_provider: {} };
    try {
      const raw = localStorage.getItem("player_volume_global") ?? localStorage.getItem("player_volume");
      const saved = raw === null ? NaN : Number(raw);
      if (Number.isFinite(saved) && saved >= 0 && saved <= 100) seed.global = saved;
      const parsed = JSON.parse(localStorage.getItem("player_volume_by_provider") || "null");
      for (const key of Object.keys(PLATFORM_COLOR)) {
        const v = parsed?.[key];
        if (Number.isFinite(v) && v >= 0 && v <= 100) seed.by_provider[key] = v;
      }
    } catch {}
    Remote.command(seed).catch(() => {});
  }

  // Coalesces slider drags into at most one command per 150ms, the last
  // value always winning.
  function sendVolume(fields) {
    volumeEditedAt = performance.now();
    volumePending = {
      ...volumePending,
      ...fields,
      by_provider: { ...(volumePending.by_provider || {}), ...(fields.by_provider || {}) },
    };
    if (volumeSendTimer) return;
    volumeSendTimer = setTimeout(() => {
      const payload = volumePending;
      volumePending = {};
      volumeSendTimer = null;
      Remote.command({ type: "volume", ...payload }).catch(() => {});
    }, 150);
  }

  // The provider the per-player dial is scoped to: what's mounted here,
  // or (as a remote) what the active device reports having mounted.
  function volumeProvider() {
    return isActive() ? provider : snap?.mounted?.provider || null;
  }

  // A bare "other" embed has no programmatic control at all. Native mobile
  // devices let hardware buttons own master volume (`global_volume: false`),
  // and Spotify in the Android app cannot scale volume at all (`player_volume: false`).
  const VOLUME_PROVIDERS = ["youtube", "spotify", "soundcloud", "nicovideo"];

  function hardwareGlobalVolume() {
    return !isActive() && (snap?.mounted?.global_volume === false || (Native.available && isHere()));
  }

  function hardwarePlayerVolume() {
    return !isActive() && (snap?.mounted?.player_volume === false || (Native.available && isHere() && volumeProvider() === "spotify"));
  }

  function globalVolumeControllable() {
    if (isActive()) return VOLUME_PROVIDERS.includes(provider);
    return snap?.mounted?.controllable !== false && !hardwareGlobalVolume() && VOLUME_PROVIDERS.includes(volumeProvider());
  }

  function playerVolumeControllable() {
    if (isActive()) return VOLUME_PROVIDERS.includes(provider);
    return snap?.mounted?.controllable !== false && !hardwarePlayerVolume() && VOLUME_PROVIDERS.includes(volumeProvider());
  }

  function playerVolume() {
    return volumeByProvider[volumeProvider()] ?? 100;
  }

  function setVolumeUI() {
    const globalOk = globalVolumeControllable();
    const playerOk = playerVolumeControllable();
    const hwGlobal = hardwareGlobalVolume();
    const hwPlayer = hardwarePlayerVolume();
    volumeGlobalSlider.value = String(volumeGlobal);
    volumePlayerSlider.value = String(playerVolume());
    paintRange(volumeGlobalSlider);
    paintRange(volumePlayerSlider);
    // Muted disables both dials when global volume applies — there's nothing
    // to drag them to while the effective volume is pinned to zero. When a
    // phone's hardware buttons own master volume (`!globalOk`), desktop mute
    // does not silence it, so the per-provider balance stays live.
    volumeGlobalSlider.disabled = !globalOk || muted;
    volumePlayerSlider.disabled = !playerOk || (globalOk && muted);
    volumeGlobalSlider.dataset.supported = String(globalOk);
    volumePlayerSlider.dataset.supported = String(playerOk);
    volumeGlobalSlider.title = hwGlobal
      ? "Global volume — uses the device's volume buttons"
      : "Global volume — scales everything";
    volumePlayerSlider.title = hwPlayer
      ? "Player volume — this source uses the device's volume buttons"
      : "Player volume — balance between sources";
    if (volumeBar) volumeBar.dataset.hardware = String(hwGlobal);
    const silent = (globalOk && (muted || volumeGlobal === 0)) || (playerOk && playerVolume() === 0);
    muteBtn.disabled = !globalOk;
    muteBtn.innerHTML = svgIcon(silent ? "volume-x" : "volume-2", 14);
    muteBtn.setAttribute("aria-label", silent ? "Unmute" : "Mute");
    muteBtn.setAttribute("aria-pressed", String(globalOk && muted));
    // The per-player dial's icon names whichever provider it's actually
    // scoped to right now — headphones is the fallback for "other"
    // embeds and the no-track-loaded state, which have no such mark.
    const p = volumeProvider();
    volumePlayerIcon.innerHTML = svgIcon(p in PLATFORM_COLOR ? p : "headphones", 14);
    volumePlayerIcon.style.color = PLATFORM_COLOR[p] || "";
    volumeBar?.dispatchEvent(new CustomEvent("volume-ui"));
  }

  function effectiveVolume() {
    return muted ? 0 : (volumeGlobal / 100) * (playerVolume() / 100) * 100;
  }

  function applyVolume() {
    if (!isActive()) return;
    const effective = effectiveVolume();
    if (provider === "youtube" && ytPlayer?.setVolume) ytPlayer.setVolume(effective);
    else if (edgeTrack) edgeTrack.setVolume(effective / 100);
    else if (provider === "spotify") Spotify.setVolume(effective / 100).catch(() => {});
    else if (provider === "soundcloud" && scWidget) scWidget.setVolume(effective);
    else if (provider === "nicovideo") nicoPostMessage({ eventName: "volumeChange", data: { volume: effective / 100 } });
  }

  setVolumeUI();

  volumeGlobalSlider.addEventListener("input", () => {
    volumeGlobal = Number(volumeGlobalSlider.value);
    muted = false;
    applyVolume();
    setVolumeUI();
    sendVolume({ global: volumeGlobal, muted: false });
  });

  volumePlayerSlider.addEventListener("input", () => {
    const p = volumeProvider();
    if (!p) return;
    volumeByProvider[p] = Number(volumePlayerSlider.value);
    if (globalVolumeControllable()) {
      muted = false;
      applyVolume();
      setVolumeUI();
      sendVolume({ by_provider: { [p]: volumeByProvider[p] }, muted: false });
    } else {
      applyVolume();
      setVolumeUI();
      sendVolume({ by_provider: { [p]: volumeByProvider[p] } });
    }
  });

  muteBtn.addEventListener("click", () => {
    muted = !muted;
    applyVolume();
    setVolumeUI();
    sendVolume({ muted });
  });

  // ---- YouTube: IFrame Player API, not a bare <iframe> ----
  //
  // A plain `<iframe src="…/embed/ID">` can't tell us when playback ends
  // or let the bar's play/pause button control it, so there'd be no way
  // to advance the queue or reflect state. The IFrame Player API creates
  // the iframe itself (given a mount element) and exposes both.
  let ytApiPromise = null;
  function loadYoutubeApi() {
    if (window.YT && window.YT.Player) return Promise.resolve(window.YT);
    if (ytApiPromise) return ytApiPromise;
    ytApiPromise = new Promise((resolve) => {
      window.onYouTubeIframeAPIReady = () => resolve(window.YT);
      const script = document.createElement("script");
      script.src = "https://www.youtube.com/iframe_api";
      document.head.appendChild(script);
    });
    return ytApiPromise;
  }

  // YouTube's numeric player error codes. 101/150 (the same restriction,
  // just two historical codes for it) is what a "does not allow
  // embedding" video reports — this covers both an explicit owner opt-out
  // *and* age-restricted videos, which YouTube blocks from every
  // third-party embed regardless of the owner's own embedding preference.
  const YT_ERROR_MESSAGES = {
    2: "That video's ID looks invalid.",
    5: "This video can't be played in an embedded player right now.",
    100: "This video was removed or made private.",
    101: "The video's owner doesn't allow it to play in embedded players like this one.",
    150: "The video's owner doesn't allow it to play in embedded players like this one.",
  };

  function setExpanded(v) {
    expanded = v;
    dockEl.hidden = (!v && !stageMode) || !hasTrack();
    expandBtn.setAttribute("aria-pressed", String(v));
    expandBtn.setAttribute("aria-label", v ? "Collapse player" : "Expand player");
    expandIcon.innerHTML = svgIcon(v ? "chevron-down" : "chevron-up", 14);
    if (stageMode) syncStagePosition();
    // Collapsing unloads a remote's video mirror; expanding brings it back.
    renderRemoteSurface();
  }

  // Lines the dock's `position: fixed` box up with `#player-stage-mount`'s
  // on-page rect. The dock itself is NEVER reparented there (see
  // `setStageMode`) — this overlay is the whole point.
  function syncStagePosition() {
    if (!stageMode || !stageMountEl || dockEl.hidden) return;
    if (dockEl.classList.contains("docked")) return; // in the page flow: nothing to track
    // The placeholder is otherwise empty — give it the dock's height so
    // `#view-player` has real content to scroll when the full queue runs
    // past the viewport (the scroll listener below then moves the dock).
    stageMountEl.style.height = `${dockEl.offsetHeight}px`;
    const r = stageMountEl.getBoundingClientRect();
    dockEl.style.left = `${r.left}px`;
    dockEl.style.top = `${r.top}px`;
    dockEl.style.width = `${r.width}px`;
    dockEl.style.right = "auto";
    dockEl.style.bottom = "auto";
  }

  // Toggles Player mode's big stage look for the dock (video/Spotify
  // surface, provider switcher, "up next" panel) by overlaying it on top
  // of `#player-stage-mount` with `position: fixed`, instead of actually
  // moving the node there. A real `appendChild` reparent survives fine for
  // the Spotify Connect surface (nothing but plain DOM), but browsers
  // reload a cross-origin `<iframe>` — the YouTube embed included — when
  // it's moved to a new place in the tree, which used to restart playback
  // every time Player mode was opened. Staying put in `document.body` and
  // only overlaying keeps a live YouTube iframe or Spotify SDK session
  // running exactly like it already does across a Library-mode
  // navigation.
  //
  // Phones are the exception: there the dock really is moved into the stage
  // (`placeDock`) and scrolls with the page. A fixed box follows the scroll
  // through events that arrive after the compositor has already moved the
  // page, so it trailed the content. A reparent reloads a cross-origin
  // embed, which only costs the phone a restart of a web-mounted video when
  // it enters or leaves Player mode (the native app mounts no embeds).
  const phoneMq = matchMedia("(max-width: 760px)");
  const dockHome = dockEl.parentNode;
  function placeDock() {
    const inFlow = stageMode && !!stageMountEl && phoneMq.matches;
    if (inFlow) {
      if (dockEl.parentNode !== stageMountEl) stageMountEl.appendChild(dockEl);
      stageMountEl.style.height = "";
      for (const k of ["left", "top", "width", "right", "bottom"]) dockEl.style[k] = "";
    } else if (dockEl.parentNode !== dockHome) {
      dockHome.appendChild(dockEl);
    }
    dockEl.classList.toggle("docked", inFlow);
  }
  phoneMq.addEventListener("change", () => {
    placeDock();
    syncStagePosition();
  });

  function setStageMode(active, stageHost) {
    if (active === stageMode) return;
    if (!active && stageMountEl) stageMountEl.style.height = "";
    stageMode = active;
    stageMountEl = active ? stageHost : null;
    document.body.classList.toggle("player-stage", active);
    dockEl.classList.toggle("stage", active);
    placeDock();
    if (active) {
      expandedBeforeStage = expanded;
      setExpanded(true);
    } else {
      // The stage opened the dock; leaving it puts the dock back as it was.
      setExpanded(expandedBeforeStage);
      dockEl.style.left = "";
      dockEl.style.top = "";
      dockEl.style.width = "";
      dockEl.style.right = "";
      dockEl.style.bottom = "";
      dockEl.hidden = !expanded || !hasTrack();
    }
    lastQueueKey = null;
    renderDockQueue();
  }

  // The stage overlay tracks a fixed-positioned rect, not a real DOM
  // parent, so anything that can move `#player-stage-mount` on the page —
  // resizing the window, or scrolling `#view-player` itself — has to
  // re-measure it explicitly.
  window.addEventListener("resize", syncStagePosition);
  window.addEventListener("scroll", syncStagePosition, { passive: true });
  // …and so can the dock's own height changing (queue re-render, source
  // switch between a video and the compact Spotify surface).
  new ResizeObserver(syncStagePosition).observe(dockEl);

  // `artists` are the library's ordered credit parts, including punctuation,
  // each a link to its entry; `rest` is plain text after them.
  // `context` is what the queue was played from (a playlist), linked
  // after the rest.
  let barSubKey = null;
  const stageTitleEl = document.getElementById("player-stage-title");
  const stageSubEl = document.getElementById("player-stage-sub");
  let stageTitleKey = null;
  function updateBarMeta(title, artists, rest, thumbUrl, context) {
    const titleText = title || "(untitled)";
    if (titleBtn.textContent !== titleText) {
      Marquee.set(titleBtn, [titleText]);
      titleBtn.title = titleText;
    }
    // Snapshots arrive often; rebuilding only on change keeps a hovered
    // or focused artist link in place.
    const subKey = JSON.stringify([artists, rest, context]);
    if (subKey !== barSubKey) {
      barSubKey = subKey;
      // Built twice: the bar and the Playing page each need their own links.
      const build = () => {
        const nodes = [];
        artists.forEach((a, i) => {
          nodes.push(entryLink(a.entry_id, a.name, "player-bar-artist"));
          nodes.push(a.join_phrase ?? (i + 1 < artists.length ? ", " : ""));
        });
        for (const text of rest) {
          if (nodes.length) nodes.push(" · ");
          nodes.push(text);
        }
        if (context?.kind === "playlist") {
          if (nodes.length) nodes.push(" · ");
          const link = el("a", { className: "player-bar-artist text-inherit no-underline cursor-pointer focus-visible:text-base-content focus-visible:underline hover:text-base-content hover:underline", href: `/playlists/${context.id}`, text: context.name });
          link.addEventListener("click", (e) => {
            if (e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
            e.preventDefault();
            Playlists.show(context.id);
          });
          nodes.push("from ", link);
        }
        return nodes;
      };
      Marquee.set(subEl, build());
      stageSubEl.replaceChildren(...build());
    }
    // The Playing page's own header: the title links to the song's details.
    const entryId = snap?.current?.entry_id;
    const stageKey = `${entryId}|${titleText}`;
    if (stageKey !== stageTitleKey) {
      stageTitleKey = stageKey;
      stageTitleEl.replaceChildren(entryId != null ? entryLink(entryId, titleText, "player-stage-title-link") : titleText);
    }
    // Shown once it loads: a 404 (no cover) leaves the placeholder icon.
    if (!thumbUrl) {
      thumbImg.removeAttribute("src");
      thumbImg.hidden = true;
    } else if (thumbImg.getAttribute("src") !== thumbUrl) {
      thumbImg.hidden = true;
      thumbImg.onload = () => (thumbImg.hidden = false);
      thumbImg.onerror = () => (thumbImg.hidden = true);
      thumbImg.src = thumbUrl;
    }
  }

  // The bar's play/pause: the embed's real state on the active device,
  // the session's everywhere else. Any device can press play on a track
  // nobody is playing — that makes it the active device.
  function renderPlayPause() {
    const playing = isActive() ? !!localPlaying : !!snap?.playing;
    const controllable = isActive() ? localControllable : hasTrack();
    playPauseBtn.disabled = !controllable;
    playPauseIcon.innerHTML = svgIcon(playing ? "pause" : "play", 15);
    playPauseBtn.setAttribute("aria-label", playing ? "Pause" : "Play");
  }

  // Called by every provider adapter when its source can't play. Mounts the
  // next source in preference order if there is one; only once every
  // remaining source has failed is the track reported as ended, so the
  // server skips it. `token` is the failing mount's `mountToken` — a late
  // error from a source since switched away from is ignored.
  function sourceFailed(token) {
    if (token !== mountToken) return false;
    if (currentSourceIdx + 1 < currentSources.length) {
      localPlaying = null;
      localControllable = false;
      mountSourceAt(currentSourceIdx + 1, { startAt: 0, autoplay: !!snap?.playing });
      return true;
    }
    engineState(false, false);
    offerFinder(token, "None of this track's sources played here.");
    return false;
  }

  function mountYoutube(videoId, watchUrl, { startAt, autoplay }) {
    const token = mountToken;
    const wrapper = el("div", { className: "yt-mount [.player-dock-surface.video_&]:absolute [.player-dock-surface.video_&]:inset-0 [.player-dock-surface.video_&]:w-full [.player-dock-surface.video_&]:h-full [.player-dock-surface.video_&]:border-0 [.player-dock-surface.video_&]:flex [.player-dock-surface.video_&]:flex-col [.player-dock-surface.video_&]:items-center [.player-dock-surface.video_&]:justify-center [.player-dock-surface.video_&]:gap-2.5 [.player-dock-surface.video_&]:p-4 [.player-dock-surface.video_&]:text-center" });
    const placeholder = el("div");
    wrapper.appendChild(placeholder);
    surfaceEl.appendChild(wrapper);
    Promise.all([loadYoutubeApi(), YouTubeMode.ready]).then(([YT]) => {
      // The user may have skipped to a different track before the API
      // finished loading — the player would still spin up detached from
      // the dock, so bail rather than create an orphaned instance.
      if (!wrapper.isConnected || token !== mountToken) return;
      ytPlayer = new YT.Player(placeholder, {
        videoId,
        host: YouTubeMode.host,
        playerVars: {
          playsinline: 1,
          autoplay: autoplay ? 1 : 0,
          enablejsapi: 1,
          start: Math.floor(startAt),
        },
        events: {
          // Autoplay can be silently blocked (e.g. no prior user gesture,
          // or the browser's policy for unmuted video) — so rather than
          // asserting "playing", give it a moment and report "paused" if
          // nothing started (a PLAYING event reports itself).
          onReady: (e) => {
            if (token !== mountToken) return;
            localControllable = true;
            setEngineArtist(e.target.getVideoData?.()?.author);
            renderPlayPause();
            applyVolume();
            if (!autoplay) {
              engineState(false, true);
              return;
            }
            // The `autoplay=1` player param alone proved unreliable for a
            // player created mid-session (a transfer came up paused),
            // while an explicit playVideo() starts it.
            e.target.playVideo();
            setTimeout(() => {
              if (token !== mountToken) return;
              const st = e.target.getPlayerState();
              if (st !== YT.PlayerState.PLAYING && st !== YT.PlayerState.BUFFERING) engineState(false, true);
            }, 2500);
          },
          onStateChange: (e) => {
            if (token !== mountToken) return;
            // The video's details can land after `onReady`.
            if (!engineArtist) setEngineArtist(e.target.getVideoData?.()?.author);
            if (e.data === YT.PlayerState.PLAYING) engineState(true, true);
            else if (e.data === YT.PlayerState.PAUSED) engineState(false, true);
            else if (e.data === YT.PlayerState.ENDED) reportEnded(token);
          },
          onError: (e) => {
            if (!wrapper.isConnected || token !== mountToken) return;
            // YouTube sometimes refuses a player with 101/150 ("doesn't
            // allow embedding") for a video that does embed, often a few
            // seconds into playback; a fresh player plays it. So build
            // one more, where this one was, before calling the source
            // unplayable.
            const retryKey = `${mountedTrackSeq}:${videoId}`;
            if ((e.data === 101 || e.data === 150) && ytRetried !== retryKey) {
              ytRetried = retryKey;
              let at = progress.pos || 0;
              try {
                at = e.target.getCurrentTime() || at;
              } catch {}
              console.warn(`YouTube refused ${videoId} (error ${e.data}) at ${at.toFixed(1)}s: retrying with a fresh player`);
              mountSourceAt(currentSourceIdx, { startAt: at, autoplay: !!snap?.playing });
              return;
            }
            if (sourceFailed(token)) return;
            const message = YT_ERROR_MESSAGES[e.data] || "This video can't be played here.";
            wrapper.innerHTML = "";
            wrapper.appendChild(el("p", { className: "note", text: message }));
            wrapper.appendChild(
              el("a", { className: "stamp", href: watchUrl, target: "_blank", rel: "noopener noreferrer" }, [
                el("span", { className: "dot [.rail-foot-label_&]:w-1.5 [.rail-foot-label_&]:h-1.5 [.rail-foot-label_&]:rounded-[50%] [.rail-foot-label_&]:bg-base-content/48 [.rail-foot-label_&]:flex-none [.rail-foot-label_&.on]:bg-secondary [.stamp_&]:w-[7px] [.stamp_&]:h-[7px] [.stamp_&]:rounded-[50%] [.stamp_&]:bg-base-content/48 [.stamp_&]:flex-none [.edition-dots_&]:w-[7px] [.edition-dots_&]:h-[7px] [.edition-dots_&]:rounded-[50%]" }),
                el("span", { text: "Watch on YouTube" }),
              ])
            );
          },
        },
      });
    });
    return wrapper;
  }

  // The dock for a Spotify track, which has no video to show: its cover over
  // a blurred copy of itself, the title, the artist and a status line.
  // `setArt` takes Spotify's cover, used when the library has none.
  function spotifySurface(title, entryId, text) {
    const status = el("p", {
      className: "player-dock-spotify-sub",
      text,
    });
    const byline = el("p", { className: "player-dock-spotify-artist text-[13px] text-base-content/68 mt-0 mr-0 mb-2 ml-0 [overflow-wrap:anywhere] [&:empty]:hidden [#player-dock.stage_&]:text-[15px] [#player-dock.stage_&]:mb-3", text: snap?.artist || "" });
    const backdrop = el("div", { className: "player-dock-spotify-backdrop absolute inset--8 [background:center_/_cover_no-repeat] [filter:blur(32px)_saturate(1.3)] opacity-32 pointer-events-none", "aria-hidden": "true" });
    const art = artBox(entryId, "player-dock-spotify-art", title);
    const showBackdrop = (src) => (backdrop.style.backgroundImage = `url("${src}")`);
    let libraryArtMissing = entryId == null;
    let spotifyArt = null;
    const libraryImg = art.querySelector("img");
    libraryImg?.addEventListener("load", () => showBackdrop(libraryImg.src));
    libraryImg?.addEventListener("error", () => {
      libraryArtMissing = true;
      useSpotifyArt();
    });
    function useSpotifyArt() {
      if (!libraryArtMissing || !spotifyArt || art.querySelector("img")) return;
      const img = el("img", { alt: "", decoding: "async" });
      img.onload = () => {
        art.classList.add("has-art");
        showBackdrop(img.src);
      };
      img.onerror = () => img.remove();
      img.src = spotifyArt;
      art.appendChild(img);
    }
    surfaceEl.appendChild(
      el("div", { className: "player-dock-spotify flex items-center gap-3.5 [#player-dock.stage_&]:py-9 [#player-dock.stage_&]:px-6 [#player-dock.stage_&]:gap-7 max-[560px]:[#player-dock.stage_&]:gap-4 max-[560px]:[#player-dock.stage_&]:py-6 max-[560px]:[#player-dock.stage_&]:px-4" }, [
        backdrop,
        art,
        el("div", { className: "player-dock-spotify-text" }, [
          el("p", { className: "player-dock-spotify-title font-medium [overflow-wrap:anywhere] mt-0 mr-0 mb-1 ml-0 [#player-dock.stage_&]:text-[22px]", text: title || "(untitled)" }),
          byline,
          status,
        ]),
      ])
    );
    const setArt = (url) => {
      spotifyArt = url;
      useSpotifyArt();
    };
    return { status, byline, setArt };
  }

  // ---- Spotify from the edge server's stream (`edge-spotify.js`) ----

  // The quality to stream at, or null to use the in-browser Spotify player:
  // no edge, the setting off, or a browser that can't play the stream.
  function edgeSpotifyQuality() {
    if (!Server.spotifyStream() || !getSpotifyEdgeStream()) return null;
    edgeAudio ??= new Audio();
    return playableQuality(getSpotifyEdgeQuality(), (type) => !!edgeAudio.canPlayType(type));
  }

  function mountEdgeSpotify(spotifyId, title, entryId, durationMs, { startAt, autoplay }) {
    const token = mountToken;
    spotifyMountedId = spotifyId;
    const { status } = spotifySurface(title, entryId, "Paused");
    const say = (text, failed = false) => {
      status.textContent = text;
      status.classList.toggle("failed", failed);
    };
    const live = (fn) => () => {
      if (token === mountToken) fn();
    };
    // The bar, and what the session hears, at the track's own position.
    const show = (playing) => {
      const duration = track.durationMs / 1000 || progress.duration;
      progress = { pos: track.position() / 1000, at: performance.now(), playing: progress.playing, duration };
      engineState(playing, true);
      renderProgress();
    };
    const track = new EdgeSpotifyTrack({
      audio: edgeAudio,
      url: (path) => Backend.url(path),
      trackId: spotifyId,
      positionMs: startAt * 1000,
      durationMs,
      quality: () => edgeSpotifyQuality() || "160k",
      volume: effectiveVolume() / 100,
      on: {
        connecting: live(() => {
          say("Connecting to your edge server…");
          show(true);
        }),
        playing: live(() => {
          say("Streaming through your edge server");
          show(true);
        }),
        paused: live(() => {
          say("Paused");
          show(false);
        }),
        blocked: live(() => {
          say("Press play to start");
          show(false);
        }),
        cut: live(() => {
          const message = "The edge stream stopped early; another device may have taken it. Press play to resume.";
          say(message);
          setStatus(message);
          show(false);
        }),
        ended: live(() => reportEnded(token)),
        failed: live(() => {
          const message = "Couldn't stream this track from your edge server.";
          say(message, true);
          setStatus(message);
          // No "paused" report first: the next source carries on playing
          // (`sourceFailed` reports it if there is none).
          sourceFailed(token);
        }),
      },
    });
    edgeTrack = track;
    stopProgressPolling();
    progressTimer = setInterval(() => {
      if (token !== mountToken || track.state !== "open") return;
      engineProgress(track.position() / 1000, track.durationMs / 1000);
    }, 500);
    if (autoplay) track.play();
    else engineState(false, true);
  }

  function startSpotify(spotifyIds, positionMs, token) {
    const status = surfaceEl.querySelector(".player-dock-spotify-sub");
    Spotify.play(spotifyIds, positionMs, () => token === mountToken)
      .then(() => {
        // The user may have moved on while this request was in flight —
        // the device would otherwise start playing this track anyway,
        // underneath whatever's mounted now.
        if (token !== mountToken) {
          Spotify.pause().catch(() => {});
          return;
        }
        if (status) status.textContent = "Playing via your Spotify account";
        applyVolume();
      })
      .catch((err) => {
        if (token !== mountToken) return;
        if (status) {
          status.textContent = err.message;
          status.classList.add("failed");
        }
        sourceFailed(token);
      });
  }

  // Spotify plays through a Connect device, with nothing to show in the
  // DOM: the dock shows the cover (the library's, else the album art
  // Spotify reports) over a blurred copy of itself, the title, and the
  // artist and album once Spotify's player state names them.
  //
  // `run` is the album run to hand Spotify after this track
  // (`spotifyRunFor`); `adopt` says Spotify is already playing this track
  // as the next of the current run, so nothing is sent at all.
  function mountSpotify(spotifyId, title, entryId, { startAt, autoplay, run = [], adopt = false }) {
    const token = mountToken;
    spotifyMountedId = spotifyId;
    if (adopt && spotifyRun) spotifyRun.idx += 1;
    else if (run.length) {
      spotifyRun = {
        ids: [spotifyId, ...run.map((it) => it.source.slice(SPOTIFY_TRACK_PREFIX.length))],
        items: [{ entry_id: entryId, source: SPOTIFY_TRACK_PREFIX + spotifyId }, ...run],
        idx: 0,
      };
    }
    const ids = spotifyRun ? spotifyRun.ids : [spotifyId];
    const { status, byline, setArt } = spotifySurface(title, entryId, autoplay ? "Connecting to Spotify…" : "Paused");
    const onState = (state) => {
      if (!state || token !== mountToken) return;
      const track = state.track_window?.current_track;
      if (!isSpotifyTrack(track, spotifyId)) {
        const nextIdx = spotifyRun ? spotifyRun.idx + 1 : -1;
        if (nextIdx > 0 && nextIdx < spotifyRun.ids.length && isSpotifyTrack(track, spotifyRun.ids[nextIdx])) {
          reportAdvanced(token, spotifyRun.items[nextIdx]);
        }
        return;
      }
      const artists = (track.artists || []).map((a) => a.name).join(", ");
      setEngineArtist(artists);
      byline.textContent = [snap?.artist || artists, track.album?.name].filter(Boolean).join(" · ");
      setArt((track.album?.images || []).reduce((a, b) => ((b.width || 0) > (a?.width || 0) ? b : a), null)?.url);
      engineState(!state.paused, true);
      status.textContent = state.paused ? "Paused" : "Playing via your Spotify account";
      status.classList.remove("failed");
    };
    Spotify.setStateListener(onState);
    if (adopt) {
      // Spotify's state changed before this mount was listening.
      Spotify.getCurrentState().then(onState).catch(() => {});
    } else if (autoplay) {
      startSpotify(ids, startAt * 1000, token);
    } else {
      spotifyPending = { ids, positionMs: startAt * 1000, token };
      engineState(false, true);
    }
  }

  // ---- SoundCloud: Widget JS API over an iframe pointed at the widget
  // embed URL `embed_for` built server-side (`https://w.soundcloud.com
  // /player/?url=<canonical track URL>`) ----
  //
  // Mirrors the YouTube adapter above: `SC.Widget` wraps an iframe we
  // create ourselves (rather than a bare `<iframe>` with no JS hook) so
  // play/pause/seek/volume and the FINISH/ERROR events are all available,
  // same shape as `mountYoutube`/plst4's `SoundCloud` player.
  let scApiPromise = null;
  function loadSoundcloudApi() {
    if (window.SC && window.SC.Widget) return Promise.resolve(window.SC);
    if (scApiPromise) return scApiPromise;
    scApiPromise = new Promise((resolve) => {
      const script = document.createElement("script");
      script.src = "https://w.soundcloud.com/player/api.js";
      script.onload = () => resolve(window.SC);
      document.head.appendChild(script);
    });
    return scApiPromise;
  }

  function mountSoundcloud(embedUrl, { startAt, autoplay }) {
    const wrapper = el("div", { className: "yt-mount [.player-dock-surface.video_&]:absolute [.player-dock-surface.video_&]:inset-0 [.player-dock-surface.video_&]:w-full [.player-dock-surface.video_&]:h-full [.player-dock-surface.video_&]:border-0 [.player-dock-surface.video_&]:flex [.player-dock-surface.video_&]:flex-col [.player-dock-surface.video_&]:items-center [.player-dock-surface.video_&]:justify-center [.player-dock-surface.video_&]:gap-2.5 [.player-dock-surface.video_&]:p-4 [.player-dock-surface.video_&]:text-center" });
    const iframe = el("iframe", {
      src: embedUrl,
      allow: "autoplay",
      scrolling: "no",
      frameborder: "no",
    });
    wrapper.appendChild(iframe);
    surfaceEl.appendChild(wrapper);
    const token = mountToken;
    loadSoundcloudApi().then((SC) => {
      // Same staleness guard as `mountYoutube` — the user may have moved
      // on to a different source before the widget API script loaded.
      if (!wrapper.isConnected || token !== mountToken) return;
      const widget = new SC.Widget(iframe);
      widget.bind(SC.Widget.Events.READY, () => {
        if (token !== mountToken) return;
        scWidget = widget;
        applyVolume();
        if (startAt > 0) widget.seekTo(startAt * 1000);
        if (autoplay) widget.play();
        else engineState(false, true);
      });
      widget.bind(SC.Widget.Events.PLAY, () => token === mountToken && engineState(true, true));
      widget.bind(SC.Widget.Events.PAUSE, () => token === mountToken && engineState(false, true));
      widget.bind(SC.Widget.Events.FINISH, () => reportEnded(token));
      widget.bind(SC.Widget.Events.ERROR, () => sourceFailed(token));
    });
    return wrapper;
  }

  // ---- NicoNico: `postMessage`-based `jsapi=1` protocol over a plain
  // iframe (no widget object — unlike YouTube/SoundCloud there's no JS
  // library to load, just a message contract with the embed) ----
  //
  // Unofficial reference (no first-party docs exist —
  // https://gist.github.com/wkurosawa/903630fbcd01b300672053564c3a2916,
  // matches plst4's `Niconico` player): the embed posts `playerStatusChange`
  // ({ data: { playerStatus } }, 2 = playing / 3 = paused / 4 = ended) and
  // `playerMetadataChange` ({ data: { currentTime, duration, ... } }) events,
  // and accepts `play`/`pause`/`seek` ({ data: { time } }) and `volumeChange`
  // ({ data: { volume } }) commands. Every message is tagged with a
  // `playerId` both sides echo back — `nicoPlayerId` is bumped per mount so
  // a message from a since-replaced iframe (still in flight when the user
  // skips tracks) is ignored rather than corrupting the new one's state.
  // `currentTime`/`duration`/`seek`'s `time` are all **milliseconds** —
  // confirmed by watching a live embed's messages, not documented anywhere
  // (the gist above, and plst4, only ever pass/observe `time: 0`, which is
  // unit-ambiguous). `volumeChange`'s `volume` is 0..1 and does change the
  // audio, but the `volume`/`muted` fields `playerMetadataChange` reports
  // don't follow it — so don't read those back as the embed's state.
  const NICONICO_ORIGIN = "https://embed.nicovideo.jp";

  window.addEventListener("message", (e) => {
    if (e.origin !== NICONICO_ORIGIN || !nicoIframe) return;
    const msg = e.data;
    if (!msg || String(msg.playerId) !== String(nicoPlayerId)) return;
    const token = mountToken;
    if (msg.eventName === "loadComplete") {
      // The player is only ready now, possibly after the iframe's `load`
      // — re-send the volume in case the earlier one was dropped.
      applyVolume();
    } else if (msg.eventName === "playerStatusChange") {
      const status = msg.data?.playerStatus;
      if (status === 2) {
        nicoPlaying = true;
        engineState(true, true);
      } else if (status === 3) {
        nicoPlaying = false;
        engineState(false, true);
      } else if (status === 4) {
        nicoPlaying = false;
        reportEnded(token);
      }
    } else if (msg.eventName === "playerMetadataChange") {
      // `currentTime`/`duration` are milliseconds, confirmed against a
      // live embed (undocumented — see the adapter's module doc above);
      // `engineProgress` takes seconds, same as every other provider.
      const { currentTime, duration } = msg.data || {};
      if (typeof currentTime === "number" && typeof duration === "number" && duration > 0) {
        engineProgress(currentTime / 1000, duration / 1000);
      }
    } else if (msg.eventName === "error") {
      sourceFailed(token);
    }
  });

  function nicoPostMessage(msg) {
    if (!nicoIframe) return;
    nicoIframe.contentWindow?.postMessage(
      Object.assign({ sourceConnectorType: 1, playerId: String(nicoPlayerId) }, msg),
      NICONICO_ORIGIN
    );
  }

  function mountNicovideo(embedUrl, { startAt, autoplay }) {
    nicoPlayerId++;
    nicoPlaying = false;
    const myPlayerId = nicoPlayerId;
    const wrapper = el("div", { className: "yt-mount [.player-dock-surface.video_&]:absolute [.player-dock-surface.video_&]:inset-0 [.player-dock-surface.video_&]:w-full [.player-dock-surface.video_&]:h-full [.player-dock-surface.video_&]:border-0 [.player-dock-surface.video_&]:flex [.player-dock-surface.video_&]:flex-col [.player-dock-surface.video_&]:items-center [.player-dock-surface.video_&]:justify-center [.player-dock-surface.video_&]:gap-2.5 [.player-dock-surface.video_&]:p-4 [.player-dock-surface.video_&]:text-center" });
    const iframe = el("iframe", {
      src: `${embedUrl}&playerId=${myPlayerId}`,
      allow: "autoplay; fullscreen",
    });
    wrapper.appendChild(iframe);
    surfaceEl.appendChild(wrapper);
    iframe.addEventListener("load", () => {
      if (!wrapper.isConnected || myPlayerId !== nicoPlayerId) return;
      nicoIframe = iframe;
      localControllable = true;
      renderPlayPause();
      applyVolume();
      if (autoplay) nicoPostMessage({ eventName: "play" });
      if (startAt > 0) nicoPostMessage({ eventName: "seek", data: { time: startAt * 1000 } });
      if (!autoplay) engineState(false, true);
    });
    return wrapper;
  }

  // Tears down whatever the engine has mounted. Spotify plays via a
  // Connect device, not the DOM — clearing the surface doesn't stop it
  // like it would an iframe, so it has to be released explicitly (which
  // also covers a play request still in flight) unless `keepSpotify`:
  // a run's next track it's already playing, being adopted.
  function clearSurface(keepSpotify = false) {
    // Before the element is reused: closing it stops the edge.
    edgeTrack?.close();
    edgeTrack = null;
    if (!keepSpotify) {
      if (provider === "spotify") Spotify.release();
      spotifyRun = null;
      adoptPending = null;
    }
    mountToken++;
    surfaceEl.innerHTML = "";
    ytPlayer = null;
    scWidget = null;
    nicoIframe = null;
    spotifyPending = null;
    provider = null;
    engineArtist = "";
    lastMounted = null;
    stopProgressPolling();
  }

  function unmountEngine() {
    clearSurface();
    PlayLog.finish();
    mountedKey = null;
    mountedTrackSeq = null;
    localPlaying = null;
    localControllable = false;
    remoteCardKey = null;
  }

  function mountSource(source, opts) {
    PlayLog.sourceChanged();
    const isTrack = source.provider === "spotify" && source.identifier.startsWith(SPOTIFY_TRACK_PREFIX);
    // The edge stream needs no Spotify sign-in here. Not for a track the
    // in-browser player already went on to by itself.
    const viaEdge = isTrack && !opts.adopt && !!edgeSpotifyQuality();
    const isSpotify = viaEdge || (isTrack && Spotify.isConnected());
    clearSurface(isSpotify && !!opts.adopt);
    const token = mountToken;
    // The source's own provider (a Spotify track without a Spotify
    // connection is still "Spotify" to a remote, just as a bare preview
    // embed), plus whether this engine can actually control it.
    const mounted = () => {
      lastMounted = {
        provider: source.provider,
        identifier: source.identifier,
        controllable: provider !== "other",
      };
      reportMounted();
    };
    surfaceEl.className =
      "player-dock-surface relative overflow-hidden [&_iframe]:absolute [&_iframe]:inset-0 [&_iframe]:w-full [&_iframe]:h-full [&_iframe]:border-0 [&_iframe]:block " +
      (isSpotify
        ? "compact [&.player-dock-surface]:py-5 [&.player-dock-surface]:px-4 [&.player-dock-surface]:bg-base-200 [&.player-dock-surface]:text-base-content"
        : "video [&.player-dock-surface]:aspect-[16_/_9] [&.player-dock-surface.soundcloud]:aspect-[auto] [&.player-dock-surface.soundcloud]:h-[120px]") +
      (source.provider === "soundcloud" ? " soundcloud" : "");
    if (isSpotify) {
      provider = "spotify";
      const spotifyId = source.identifier.slice(SPOTIFY_TRACK_PREFIX.length);
      if (viaEdge) {
        const durationMs = source.duration_ms || snap?.duration_ms || 0;
        mountEdgeSpotify(spotifyId, currentTitle, snap?.current?.entry_id, durationMs, opts);
        mounted();
      } else {
        mountSpotify(spotifyId, currentTitle, snap?.current?.entry_id, opts);
        mounted();
        startSpotifyProgressPolling(token, spotifyId);
      }
    } else if (source.provider === "youtube") {
      provider = "youtube";
      const videoId = source.embed_url.split("/").pop();
      mountYoutube(videoId, source.identifier, opts);
      mounted();
      startYoutubeProgressPolling();
    } else if (source.provider === "soundcloud") {
      provider = "soundcloud";
      mountSoundcloud(source.embed_url, opts);
      mounted();
      startSoundcloudProgressPolling();
    } else if (source.provider === "nicovideo") {
      provider = "nicovideo";
      mountNicovideo(source.embed_url, opts);
      mounted();
    } else {
      provider = "other";
      surfaceEl.appendChild(
        el("iframe", { src: source.embed_url, allow: "autoplay; encrypted-media", allowFullscreen: true })
      );
      mounted();
      // No programmatic control over a bare embed at all — it has
      // whatever built-in controls it ships with, if any.
      engineState(true, false);
    }
    // The player dial is per-provider — refresh it to whichever value is
    // stored for the provider just mounted.
    setVolumeUI();
  }

  // Playable sources per entry, for both the engine (what to mount) and
  // the switcher (what else there is). Small and per-session.
  const sourcesCache = new Map();
  function loadSources(entryId) {
    if (!sourcesCache.has(entryId)) {
      const p = api(`/api/entries/${entryId}/playable-sources`)
        .then((r) => r.sources)
        .catch(() => {
          sourcesCache.delete(entryId);
          return [];
        });
      sourcesCache.set(entryId, p);
    }
    return sourcesCache.get(entryId);
  }

  // `loadSources`, fetched again if the cached list lacks `identifier`: a
  // source the finder just attached, maybe from another device.
  function loadSourcesWith(entryId, identifier) {
    return loadSources(entryId).then((list) => {
      if (!identifier || list.some((x) => x.identifier === identifier)) return list;
      sourcesCache.delete(entryId);
      return loadSources(entryId);
    });
  }

  // The album run after the current track (`s.run_ahead`), as far as
  // each one plays from Spotify: its picked source if that's a Spotify
  // track, else its first Spotify track. Empty unless smart transitions
  // are on and this device plays Spotify.
  async function spotifyRunFor(s) {
    if (!isProviderAllowed("spotify")) return [];
    const ahead = s.run_ahead || [];
    if (!ahead.length || !getSmartTransitions()) return [];
    await Promise.all([Spotify.ready, Server.ready]);
    // Smart transitions are the in-browser player's: a stream is one track.
    if (edgeSpotifyQuality() || !Spotify.isConnected()) return [];
    const isTrack = (identifier) => !!identifier?.startsWith(SPOTIFY_TRACK_PREFIX);
    const lists = await Promise.all(ahead.map((it) => (it.source ? null : loadSources(it.entry_id))));
    const run = [];
    for (const [i, it] of ahead.entries()) {
      const source = it.source ?? lists[i].find((x) => x.provider === "spotify" && isTrack(x.identifier))?.identifier;
      if (!isTrack(source)) break;
      run.push({ entry_id: it.entry_id, source });
    }
    return run;
  }

  // Mounts what the snapshot says is current, picking up where the
  // session is (a transfer, or a reload resuming): from its position, and
  // playing only if the session is. `adopt`: Spotify is already playing
  // it, as the next track of a run (`reportAdvanced`).
  function mountEngine(s, key, adopt = false) {
    clearSurface(adopt);
    if (s.track_seq !== mountedTrackSeq) PlayLog.start(s.current.entry_id, s.play_key, s.current.origin?.youtube_list);
    mountedKey = key;
    mountedTrackSeq = s.track_seq;
    lastSeekSeq = s.seek_seq;
    lastSnapPlaying = s.playing;
    localPlaying = null;
    localControllable = false;
    endedReported = false;
    remoteCardKey = null;
    const startAt = s.position_ms > 1500 ? s.position_ms / 1000 : 0;
    const opts = { startAt, autoplay: s.playing, adopt };
    progress = { pos: startAt, at: performance.now(), playing: false, duration: (s.duration_ms || 0) / 1000 };
    renderPlayPause();
    // `Spotify.ready`: a reload resuming a Spotify track must know the
    // server's login before `mountSource` checks `isConnected()`.
    Promise.all([
      loadSourcesWith(s.current.entry_id, s.source),
      Spotify.ready,
      adopt ? [] : spotifyRunFor(s),
      Server.ready,
    ]).then(([list, , run]) => {
      if (mountedKey !== key) return;
      // Ordered by this device's Settings-mode source preference, not
      // playable-sources' own (DB-row) order — see
      // `sortByProviderPreference` — starting from an explicit pick if
      // there is one. `sourceFailed` walks on down the list. A track
      // with a Spotify run after it plays from Spotify first.
      const ordered = sortByProviderPreference(list);
      const spotifyIdx = run.length
        ? ordered.findIndex((x) => x.provider === "spotify" && x.identifier.startsWith(SPOTIFY_TRACK_PREFIX))
        : -1;
      if (spotifyIdx > 0) ordered.unshift(...ordered.splice(spotifyIdx, 1));
      // This device's allow-list (Settings): sources it can't keep playing
      // are left out, unless one was picked by hand.
      const playable = ordered.filter((x) => isProviderAllowed(x.provider) || x.identifier === handPicked);
      if (ordered.length && !playable.length) {
        // Sources exist, just none allowed here: say so and move on rather
        // than offering the finder.
        surfaceEl.className = "player-dock-surface compact [&.player-dock-surface]:py-5 [&.player-dock-surface]:px-4 [&.player-dock-surface]:bg-base-200 [&.player-dock-surface]:text-base-content relative overflow-hidden [&_iframe]:absolute [&_iframe]:inset-0 [&_iframe]:w-full [&_iframe]:h-full [&_iframe]:border-0 [&_iframe]:block";
        surfaceEl.appendChild(
          el("p", { className: "player-dock-spotify-sub", text: "Skipped: no source allowed on this device (Settings → Playback)." })
        );
        const token = mountToken;
        setTimeout(() => reportEnded(token), 700);
        return;
      }
      ordered.splice(0, ordered.length, ...playable);
      if (!ordered.length) {
        // Nothing this device can play: offer the finder, then skip,
        // same as when every source fails.
        surfaceEl.className = "player-dock-surface compact [&.player-dock-surface]:py-5 [&.player-dock-surface]:px-4 [&.player-dock-surface]:bg-base-200 [&.player-dock-surface]:text-base-content relative overflow-hidden [&_iframe]:absolute [&_iframe]:inset-0 [&_iframe]:w-full [&_iframe]:h-full [&_iframe]:border-0 [&_iframe]:block";
        surfaceEl.appendChild(el("p", { className: "player-dock-spotify-sub", text: "No playable source." }));
        offerFinder(mountToken, "This track has no playable source.");
        return;
      }
      currentSources = ordered;
      const picked = s.source ? ordered.findIndex((x) => x.identifier === s.source) : -1;
      mountSourceAt(Math.max(picked, 0), { ...opts, run });
    });
  }

  // Mounts `currentSources[idx]`: the preferred (or explicitly picked)
  // source, or the next one after a failure. Its `mounted` report moves
  // the switcher's pressed button on every device.
  function mountSourceAt(idx, opts) {
    currentSourceIdx = idx;
    mountSource(currentSources[idx], opts);
  }

  // Unticking the playing source in Settings takes effect now: the track
  // is mounted again from an allowed source, or skipped if there is none.
  window.addEventListener("allowedchange", () => {
    const cur = currentSources?.[currentSourceIdx];
    if (!isActive() || !snap?.current || !cur) return;
    if (isProviderAllowed(cur.provider) || cur.identifier === handPicked) return;
    mountedKey = null;
    reconcileEngine(snap);
  });

  // Brings the engine in line with a snapshot while this tab is active:
  // remount on a new track/source, seek on a new `seek_seq`, and
  // play/pause only when the server's `playing` *changes* — a level
  // check would undo a pause made in the embed itself if any other
  // snapshot arrived before that pause's report did.
  function reconcileEngine(s) {
    if (!s.current) {
      if (mountedKey !== null) unmountEngine();
      return;
    }
    const key = `${s.track_seq}|${s.source || ""}`;
    if (key !== mountedKey) {
      // What Spotify already went on to (`reportAdvanced`) is adopted;
      // anything else the server says is mounted afresh.
      const adopt =
        provider === "spotify" &&
        adoptPending?.entry_id === s.current.entry_id &&
        adoptPending.source === s.source;
      adoptPending = null;
      mountEngine(s, key, adopt);
      return;
    }
    if (s.seek_seq !== lastSeekSeq) {
      lastSeekSeq = s.seek_seq;
      // A seek made here (`seekToSeconds`) has already landed.
      const target = s.position_ms / 1000;
      if (Math.abs(progressNow() - target) > SEEK_TOLERANCE) engineSeek(target);
    }
    if (s.playing !== lastSnapPlaying) {
      lastSnapPlaying = s.playing;
      if (s.playing !== localPlaying) s.playing ? enginePlay() : enginePause();
    }
    applyVolume();
  }

  function deviceLabel(id) {
    if (id === Remote.playHereId) return Native.available ? "this phone" : "this device";
    const d = snap?.devices.find((x) => x.id === id);
    if (!d) return "another device";
    // Two tabs in the same browser share a name; tell them apart.
    const twins = snap.devices.filter((x) => x.name === d.name).length > 1;
    return twins ? `${d.name} (${d.id.slice(0, 4)})` : d.name;
  }

  // What the dock shows on a device that isn't playing: the track, where
  // it's playing (if anywhere), and a way to take it over.
  let remoteCardKey = null;
  function renderRemoteCard() {
    const s = snap;
    const where = s.active_device
      ? `${s.playing ? "Playing" : "Paused"} on ${deviceLabel(s.active_device)}`
      : "Not playing on any device";
    const here = isHere();
    const key = [s.current.entry_id, where, here].join("|");
    if (key === remoteCardKey) return;
    remoteCardKey = key;
    surfaceEl.className = "player-dock-surface compact [&.player-dock-surface]:py-5 [&.player-dock-surface]:px-4 [&.player-dock-surface]:bg-base-200 [&.player-dock-surface]:text-base-content relative overflow-hidden [&_iframe]:absolute [&_iframe]:inset-0 [&_iframe]:w-full [&_iframe]:h-full [&_iframe]:border-0 [&_iframe]:block";
    surfaceEl.innerHTML = "";
    surfaceEl.appendChild(
      el("div", { className: "player-dock-remote flex gap-3.5 items-center [&_img]:flex-none [&_img]:w-16 [&_img]:h-16 [&_img]:object-cover [&_img]:border [&_img]:border-base-300 [&_button]:mt-2.5 [&_button]:border [&_button]:border-base-300 [&_button]:bg-base-100 [&_button]:py-1 [&_button]:px-2.5 [&_button]:text-[12px] [&_button]:cursor-pointer [&_button:hover]:border-base-content/68" }, [
        el("img", { src: coverUrl(s.current.entry_id), alt: "", onerror: (e) => e.target.remove() }),
        el("div", { className: "player-dock-remote-text" }, [
          el("p", { className: "player-dock-spotify-title font-medium [overflow-wrap:anywhere] mt-0 mr-0 mb-1 ml-0 [#player-dock.stage_&]:text-[22px]", text: s.current.title || "(untitled)" }),
          el("p", { className: "player-dock-spotify-sub", text: where }),
          ...(here
            ? []
            : [
                el("button", {
                  type: "button",
                  text: "Play here",
                  onclick: () => Remote.command({ type: "transfer", to: Remote.playHereId }).catch(() => {}),
                }),
              ]),
        ]),
      ].filter(Boolean))
    );
  }

  // ---- video mirror: audio is Spotify-Connect-style (one device), but
  // video is just a view — every other screen shows a muted copy of the
  // active device's video, steered to the session position ----
  //
  // YouTube only: a mirror must be muted, or it would just be a second
  // audio device (NicoNico could be, via `volumeChange` 0, but isn't
  // mirrored yet). Anything else shows
  // `renderRemoteCard` instead. Only loaded while this tab is visible and
  // its dock is showing; a hidden or collapsed one doesn't need to stream.
  const MIRROR_DRIFT = 0.75; // seconds off before re-seeking while playing
  const MIRROR_SEEK_COOLDOWN = 2000; // ms: let a seek land before judging it
  let mirror = null; // { key, wrapper, player, ready, lastSeekAt }

  function mirrorVideoId(s) {
    const m = s?.mounted;
    if (!m || m.provider !== "youtube" || !getMirrorVideo()) return null;
    const match = /youtu\.be\/([\w-]+)/.exec(m.identifier) || /[?&]v=([\w-]+)/.exec(m.identifier);
    return match ? match[1] : null;
  }

  function teardownMirror() {
    if (!mirror) return;
    mirror.wrapper.remove();
    mirror = null;
    remoteCardKey = null;
    remoteStripEl.hidden = true;
  }

  function mountMirror(key, videoId) {
    teardownMirror();
    surfaceEl.innerHTML = "";
    surfaceEl.className = "player-dock-surface video [&.player-dock-surface]:aspect-[16_/_9] [&.player-dock-surface.soundcloud]:aspect-[auto] [&.player-dock-surface.soundcloud]:h-[120px] relative overflow-hidden [&_iframe]:absolute [&_iframe]:inset-0 [&_iframe]:w-full [&_iframe]:h-full [&_iframe]:border-0 [&_iframe]:block";
    const wrapper = el("div", { className: "yt-mount [.player-dock-surface.video_&]:absolute [.player-dock-surface.video_&]:inset-0 [.player-dock-surface.video_&]:w-full [.player-dock-surface.video_&]:h-full [.player-dock-surface.video_&]:border-0 [.player-dock-surface.video_&]:flex [.player-dock-surface.video_&]:flex-col [.player-dock-surface.video_&]:items-center [.player-dock-surface.video_&]:justify-center [.player-dock-surface.video_&]:gap-2.5 [.player-dock-surface.video_&]:p-4 [.player-dock-surface.video_&]:text-center" });
    const placeholder = el("div");
    wrapper.appendChild(placeholder);
    surfaceEl.appendChild(wrapper);
    const m = { key, wrapper, player: null, ready: false, lastSeekAt: 0 };
    mirror = m;
    Promise.all([loadYoutubeApi(), YouTubeMode.ready]).then(([YT]) => {
      if (mirror !== m) return;
      m.player = new YT.Player(placeholder, {
        videoId,
        host: YouTubeMode.host,
        // No controls: the mirror follows the session, so its own
        // play/seek UI would only fight `syncMirror`.
        playerVars: { playsinline: 1, mute: 1, controls: 0, disablekb: 1, start: Math.floor(progressNow()) },
        events: {
          onReady: (e) => {
            if (mirror !== m) return;
            e.target.mute();
            m.ready = true;
            syncMirror();
          },
          onStateChange: () => mirror === m && syncMirror(),
        },
      });
    });
  }

  // Steers the mirror to the session: play/pause to match, and re-seek
  // when it has drifted (a remote's position is the snapshot
  // extrapolated, re-anchored whenever the server rebroadcasts).
  function syncMirror() {
    const m = mirror;
    if (!m?.ready) return;
    const p = m.player;
    const S = window.YT.PlayerState;
    const st = p.getPlayerState();
    if (st === S.ENDED) return;
    const want = progressNow();
    if (progress.playing && st !== S.PLAYING && st !== S.BUFFERING) p.playVideo();
    else if (!progress.playing && st === S.PLAYING) p.pauseVideo();
    if (st === S.BUFFERING) return;
    const now = performance.now();
    const drift = Math.abs(p.getCurrentTime() - want);
    if (drift > (progress.playing ? MIRROR_DRIFT : 0.3) && now - m.lastSeekAt > MIRROR_SEEK_COOLDOWN) {
      m.lastSeekAt = now;
      p.seekTo(want, true);
    }
  }

  setInterval(syncMirror, 1000);

  // "Playing on … / Play here", under the mirror (the card carries it
  // otherwise).
  function renderRemoteStrip() {
    const s = snap;
    const where = s.active_device
      ? `${s.playing ? "Playing" : "Paused"} on ${deviceLabel(s.active_device)}`
      : "Not playing on any device";
    // Nothing to take over when playback is already here.
    remoteStripEl.hidden = isHere();
    remoteStripEl.querySelector(".player-dock-remote-strip-where").textContent = where;
  }

  // The dock surface on a device that isn't playing: the mirror when
  // there's a video to mirror and somewhere to show it, the card
  // otherwise.
  function renderRemoteSurface() {
    if (!snap?.current || isActive()) return;
    const videoId =
      !dockEl.hidden && document.visibilityState === "visible" ? mirrorVideoId(snap) : null;
    if (!videoId) {
      teardownMirror();
      renderRemoteCard();
      return;
    }
    const key = `${snap.track_seq}|${videoId}`;
    if (mirror?.key !== key) mountMirror(key, videoId);
    syncMirror();
    renderRemoteStrip();
  }

  document.addEventListener("visibilitychange", renderRemoteSurface);
  document.addEventListener("mirrorvideochange", () => {
    remoteCardKey = null; // the card is cached: redraw it when the mirror goes
    if (snap?.current && !isActive()) renderRemoteSurface();
  });

  // Source switcher: every playable source of the current track, the
  // mounted one pressed. Picking one is a command, so a remote can switch
  // what the active device plays too.
  let switcherKey = null;
  // ★ Prefer on either dock strip: their pills show −/+ weights instead
  // of switching, until Done.
  let preferEditing = false;
  function renderSwitcher() {
    const s = snap;
    if (finder && finder.trackSeq !== (s?.track_seq ?? null)) closeFinder();
    if (!s?.current) {
      switchEl.innerHTML = "";
      switcherKey = null;
      return;
    }
    const entryId = s.current.entry_id;
    const picked = s.mounted?.identifier || s.source || null;
    loadSourcesWith(entryId, picked).then((list) => {
      if (snap?.current?.entry_id !== entryId) return;
      const ordered = sortByProviderPreference(list);
      const key = [
        entryId,
        picked,
        preferEditing,
        dockFinderOpen(),
        ordered.map((x) => `${x.identifier}=${x.preferred_weight || 0}`).join(","),
      ].join("|");
      if (key === switcherKey) return;
      switcherKey = key;
      switchEl.innerHTML = "";
      const findBtn = el("button", {
        className: "btn btn-xs find-btn [.player-dock-switch_&]:ml-auto [.player-dock-switch_&]:border [.player-dock-switch_&]:border-dashed [.player-dock-switch_&]:border-base-300 [.player-dock-switch_&]:py-1 [.player-dock-switch_&]:px-2.5 [.player-dock-switch_&]:cursor-pointer [.player-dock-switch_&]:bg-transparent [.player-dock-switch_&]:text-base-content/68 [.player-dock-switch_&]:font-sans [.player-dock-switch_&]:text-[11px] [.player-dock-switch_&[aria-expanded=true]]:border-solid [.player-dock-switch_&[aria-expanded=true]]:text-base-content",
        type: "button",
        text: "Find source",
        title: "Search YouTube Music and Spotify for this track",
        "aria-expanded": String(dockFinderOpen()),
        onclick: () => (dockFinderOpen() ? closeFinder() : findForCurrent()),
      });
      if (ordered.length <= 1) {
        switchEl.appendChild(findBtn);
        return;
      }
      for (const src of ordered) {
        switchEl.appendChild(
          preferPill({
            className: "",
            label: providerBadge(src.provider),
            title: providerLabel(src.provider),
            current: src.identifier === picked,
            weight: src.preferred_weight || 0,
            editing: preferEditing,
            onPick: () => {
              handPicked = src.identifier;
              Remote.command({ type: "select_source", identifier: src.identifier }).catch(() => {});
            },
            setWeight: (w) => setSourceWeight(src, w),
          })
        );
      }
      switchEl.appendChild(findBtn);
      switchEl.appendChild(preferToggle(preferEditing, togglePreferEditing));
    });
  }

  function togglePreferEditing() {
    preferEditing = !preferEditing;
    renderSwitcher();
    fillDockEditions();
  }

  // `src` is the cached `loadSources` row, so updating it in place keeps
  // the switcher right without refetching.
  function setSourceWeight(src, weight) {
    const before = src.preferred_weight || 0;
    src.preferred_weight = weight;
    renderSwitcher();
    postJson("/api/preferred-source", { source: src.provider, identifier: src.identifier, weight }).catch((err) => {
      src.preferred_weight = before;
      renderSwitcher();
      setStatus(err.message);
    });
  }

  // Edition switcher (the dock strip under the source switcher): the
  // current track's other editions, e.g. the instrumental. Picking one
  // replaces it in the queue for every device. Editions aren't all
  // playable, so look before replacing.
  let editionsEntryId = null;
  let dockEditions = [];
  let editionsRequest = 0;
  // `reload` refetches the current track's editions (the library
  // changed), keeping the strip shown until they arrive.
  function renderEditions(reload = false) {
    const entryId = snap?.current?.entry_id ?? null;
    if (entryId === editionsEntryId && !reload) return;
    if (entryId !== editionsEntryId) {
      editionsEntryId = entryId;
      dockEditions = [];
      fillDockEditions();
    }
    if (entryId == null) return;
    const my = ++editionsRequest;
    api(`/api/entries/${entryId}`)
      .then((entry) => {
        if (my !== editionsRequest) return;
        dockEditions = entry.editions || [];
        fillDockEditions();
      })
      .catch(() => {});
  }

  LibraryChanges.subscribe(() => {
    sourcesCache.clear();
    renderSwitcher();
    renderEditions(true);
  });

  function fillDockEditions() {
    fillEditions(dockEditionsEl, dockEditions, switchEdition, {
      editing: preferEditing,
      setWeight: setEditionWeight,
      toggle: togglePreferEditing,
    });
  }

  function setEditionWeight(ed, weight) {
    const before = ed.preferred_weight || 0;
    ed.preferred_weight = weight;
    fillDockEditions();
    postJson(`/api/entries/${ed.entry_id}/preferred-edition`, { weight }).catch((err) => {
      ed.preferred_weight = before;
      fillDockEditions();
      setStatus(err.message);
    });
  }

  async function switchEdition(ed) {
    const current = snap?.current;
    if (!current) return;
    const sources = await loadSources(ed.entry_id);
    if (snap?.current?.entry_id !== current.entry_id) return;
    const item = { entry_id: ed.entry_id, title: ed.title || current.title || null };
    const play = () => Remote.command({ type: "replace_current", item }).catch((err) => setStatus(err.message));
    if (!sources.length) {
      // An unlinked edition: find it a source, then play it.
      openFinder({
        entryId: ed.entry_id,
        title: ed.title || current.title,
        artist: ed.artists?.[0] ?? null,
        reason: `The ${friendlyType(editionKind(ed))} edition has nothing to play yet.`,
        onAttached: () => {
          sourcesCache.delete(ed.entry_id);
          if (snap?.current?.entry_id === current.entry_id) play();
        },
      });
      return;
    }
    play();
  }

  // ---- source finder (`find_source.rs`) ----
  //
  // Searches YouTube Music and Spotify for a track and attaches the pick
  // as one of its sources (imported, then linked as the same recording).
  // Opened by hand from the source strip's "Find source" or an unlinked
  // edition, and by itself when every source of the playing track failed
  // here (a geoblocked upload): the track then still skips after
  // `FIND_SKIP_S`, unless the finder is touched first. An entry page with
  // nothing to play opens it in its own `host` instead of the dock, which
  // only shows while a track is loaded. One finder is open at a time.
  const findEl = document.getElementById("player-dock-find");
  const FIND_SKIP_S = 15;
  // Off by more than this from the track's own length: probably another cut.
  const FIND_LENGTH_SLACK_MS = 5000;
  let finder = null;

  function openFinder({ entryId, title, artist = null, reason = null, skipToken = null, onAttached = null, host = findEl }) {
    closeFinder();
    const query = [title, artist].filter(Boolean).join(" ");
    finder = {
      host,
      entryId,
      title,
      reason,
      onAttached,
      trackSeq: snap?.track_seq ?? null,
      input: el("input", {
        type: "search",
        value: query,
        placeholder: "Search YouTube Music and Spotify",
        "aria-label": "Search for a source",
      }),
      results: null,
      errors: [],
      durationMs: null,
      searching: false,
      attaching: null,
      status: null,
      request: 0,
      skipToken,
      skipLeft: skipToken != null ? FIND_SKIP_S : null,
      skipEl: null,
      timer: null,
    };
    if (skipToken != null) {
      const f = finder;
      f.timer = setInterval(() => {
        if (finder !== f || f.skipLeft == null) return;
        f.skipLeft -= 1;
        if (f.skipLeft > 0) {
          if (f.skipEl) f.skipEl.textContent = `skipping in ${f.skipLeft}s`;
          return;
        }
        closeFinder();
        reportEnded(f.skipToken);
      }, 1000);
    }
    renderFinder();
    renderSwitcher();
    runFind();
  }

  function findForCurrent() {
    const cur = snap?.current;
    if (!cur) return;
    openFinder({
      entryId: cur.entry_id,
      title: cur.title,
      artist: snap.artist || null,
      onAttached: (res) => playAttached(cur.entry_id, res),
    });
  }

  // Every source of the playing track failed on this device (or it has
  // none): open the finder on it, with the skip counting down.
  function offerFinder(token, reason) {
    const cur = snap?.current;
    if (!cur) {
      setTimeout(() => reportEnded(token), 1200);
      return;
    }
    openFinder({
      entryId: cur.entry_id,
      title: cur.title,
      artist: snap.artist || null,
      reason,
      skipToken: token,
      onAttached: (res) => playAttached(cur.entry_id, res),
    });
    setExpanded(true);
  }

  function playAttached(entryId, res) {
    sourcesCache.delete(entryId);
    if (snap?.current?.entry_id !== entryId) return;
    handPicked = res.identifier;
    Remote.command({ type: "select_source", identifier: res.identifier }).catch((err) => setStatus(err.message));
  }

  function stopFinderSkip() {
    if (!finder) return;
    clearInterval(finder.timer);
    finder.timer = null;
    finder.skipLeft = null;
    if (finder.skipEl) finder.skipEl.textContent = "skip paused";
  }

  function closeFinder() {
    if (!finder) return;
    const { host } = finder;
    clearInterval(finder.timer);
    finder = null;
    host.hidden = true;
    host.innerHTML = "";
    renderSwitcher();
  }

  function dockFinderOpen() {
    return finder?.host === findEl;
  }

  // Touching the finder means someone's looking: hold the skip. Only the
  // countdown text changes, so the press still lands on its button.
  for (const type of ["pointerdown", "keydown", "focusin"]) {
    findEl.addEventListener(type, () => {
      if (finder?.skipLeft != null) stopFinderSkip();
    });
  }

  async function runFind() {
    const f = finder;
    if (!f) return;
    const q = f.input.value.trim();
    if (!q) return;
    const my = ++f.request;
    f.searching = true;
    f.status = null;
    renderFinder();
    try {
      const r = await api(`/api/entries/${f.entryId}/find-sources?q=${encodeURIComponent(q)}`);
      if (finder !== f || my !== f.request) return;
      f.results = r.results || [];
      f.errors = r.errors || [];
      f.durationMs = r.duration_ms ?? null;
    } catch (err) {
      if (finder !== f || my !== f.request) return;
      f.results = [];
      f.status = err.message;
    }
    f.searching = false;
    renderFinder();
  }

  async function attachPick(c) {
    const f = finder;
    if (!f || f.attaching) return;
    stopFinderSkip();
    f.attaching = c.identifier;
    f.status = c.entry_id ? "Linking…" : "Importing…";
    renderFinder();
    try {
      const { job_id } = await postJson(`/api/entries/${f.entryId}/attach-source`, { url: c.identifier });
      let view;
      for (;;) {
        view = await api(`/api/jobs/${job_id}`);
        if (view.status !== "pending" && view.status !== "running") break;
        if (finder === f && view.progress?.message) {
          f.status = view.progress.message;
          renderFinder();
        }
        await new Promise((r) => setTimeout(r, 700));
      }
      if (view.status !== "succeeded") throw new Error(view.error?.message || `Attaching ${view.status}.`);
      LibraryChanges.changed();
      if (finder === f) closeFinder();
      f.onAttached?.(view.result);
    } catch (err) {
      if (finder !== f) {
        setStatus(err.message);
        return;
      }
      f.attaching = null;
      f.status = err.message;
      renderFinder();
    }
  }

  function renderFinder() {
    const f = finder;
    if (!f) return;
    f.host.hidden = false;
    f.skipEl =
      f.skipToken != null
        ? el("span", { className: "find-skip [.find-head_&]:font-sans [.find-head_&]:text-[11px] [.find-head_&]:text-(color:--brass-ink)", text: f.skipLeft != null ? `skipping in ${f.skipLeft}s` : "skip paused" })
        : null;
    const head = el("div", { className: "find-head flex items-baseline gap-2 text-[12px] [&_button]:border [&_button]:border-base-300 [&_button]:bg-base-100 [&_button]:text-base-content/68 [&_button]:font-sans [&_button]:text-[11px] [&_button]:py-[3px] [&_button]:px-2 [&_button]:cursor-pointer [&_button:hover]:text-base-content [&_button:hover]:border-base-content/68" }, [
      el("span", { className: "find-title [.find-head_&]:flex-1 [.find-head_&]:min-w-0 [.find-head_&]:overflow-hidden [.find-head_&]:text-ellipsis [.find-head_&]:whitespace-nowrap", text: `Find a source · ${f.title || "this track"}`, title: f.title || null }),
      f.skipEl,
      f.skipToken != null
        ? el("button", {
            type: "button",
            text: "Skip",
            onclick: () => {
              const token = f.skipToken;
              closeFinder();
              reportEnded(token);
            },
          })
        : null,
      el("button", { type: "button", text: "Close", onclick: closeFinder }),
    ]);
    const form = el(
      "form",
      {
        className: "find-form flex gap-1.5 [&_button]:border [&_button]:border-base-300 [&_button]:bg-base-100 [&_button]:text-base-content/68 [&_button]:font-sans [&_button]:text-[11px] [&_button]:py-[3px] [&_button]:px-2 [&_button]:cursor-pointer [&_button:hover]:text-base-content [&_button:hover]:border-base-content/68 [&_input]:flex-1 [&_input]:min-w-0",
        onsubmit: (e) => {
          e.preventDefault();
          runFind();
        },
      },
      [f.input, el("button", { type: "submit", text: f.searching ? "Searching…" : "Search", disabled: f.searching })]
    );
    const notes = [];
    if (f.durationMs) notes.push(`Track length ${formatTime(f.durationMs / 1000)}`);
    for (const e of f.errors) notes.push(`${e.provider}: ${e.message}`);
    const rows = (f.results || []).map((c) => {
      const tags = [c.provider === "spotify" ? "spotify" : `yt ${c.kind}`];
      if (c.linked) tags.push("this track");
      else if (c.entry_id) tags.push("in library");
      const off = f.durationMs && c.duration_ms && Math.abs(c.duration_ms - f.durationMs) > FIND_LENGTH_SLACK_MS;
      return el(
        "button",
        {
          className: "find-row grid grid-cols-[36px_minmax(0,_1fr)_auto] gap-2 items-center p-1 border border-transparent bg-transparent text-base-content [font:inherit] text-left cursor-pointer [&:hover:not(:disabled)]:border-base-300 [&:hover:not(:disabled)]:bg-base-100 disabled:cursor-default disabled:opacity-50 [&[aria-busy=true]]:opacity-100 [&[aria-busy=true]]:border-primary",
          type: "button",
          disabled: c.linked || !!f.attaching,
          "aria-busy": String(f.attaching === c.identifier),
          title: c.linked ? "Already a source of this track" : c.identifier,
          onclick: () => attachPick(c),
        },
        [
          c.thumbnail
            ? el("img", { className: "find-thumb w-9 h-9 object-cover bg-(--paper-deeper)", src: c.thumbnail, alt: "", loading: "lazy", referrerpolicy: "no-referrer" })
            : el("span", { className: "find-thumb w-9 h-9 object-cover bg-(--paper-deeper)" }),
          el("div", {}, [
            el("div", { className: "find-name overflow-hidden text-ellipsis whitespace-nowrap text-[12px]", text: c.title || c.identifier }),
            el("div", { className: "find-sub overflow-hidden text-ellipsis whitespace-nowrap text-[11px] text-base-content/68" }, [
              el("span", { className: "badge badge-sm badge-ghost find-tag normal-case mr-1.5 tracking-[0]", text: tags.join(" · ") }),
              el("span", { text: [c.artists.join(", "), c.album].filter(Boolean).join(" · ") }),
            ]),
          ]),
          el("span", {
            className: "find-len font-sans text-[11px] text-base-content/68 [&[data-off]]:text-(color:--brass-ink)",
            "data-off": off ? "" : null,
            title: off ? "Not the track's length: maybe another cut" : null,
            text: c.duration_ms ? formatTime(c.duration_ms / 1000) : "",
          }),
        ]
      );
    });
    f.host.replaceChildren(
      ...[
        head,
        f.reason ? el("p", { className: "find-reason text-[12px] text-error", text: f.reason }) : null,
        form,
        notes.length ? el("p", { className: "find-note text-[11px] text-base-content/48", text: notes.join(" · ") }) : null,
        f.status ? el("p", { className: "find-note text-[11px] text-base-content/48", text: f.status }) : null,
        rows.length
          ? el("div", { className: "find-results flex flex-col gap-0.5" }, rows)
          : f.results && !f.searching
            ? el("p", { className: "find-note text-[11px] text-base-content/48", text: "No results. Try other words." })
            : null,
      ].filter(Boolean)
    );
  }

  // Renders either "up next" (default, floating dock) or the full queue
  // with the current track marked (stage mode, Player mode's big screen)
  // — same panel, reused rather than duplicated. Only rebuilt when the
  // queue's shape actually changed, not on every progress snapshot, so
  // it doesn't flicker under the pointer.
  let lastQueueKey = null;
  function renderDockQueue() {
    const rows = snap?.queue || [];
    const pos = rows.findIndex((r) => r.is_current);
    const items = stageMode ? rows : rows.slice(pos + 1);
    const finding = !!snap?.wants_recommend || S.recommendInFlight;
    const failed = finding && !S.recommendInFlight && S.recommendFailed;
    const key = [stageMode, hasTrack(), finding, failed, JSON.stringify(items)].join("|");
    if (key === lastQueueKey) return;
    lastQueueKey = key;
    dockQueueEl.innerHTML = "";
    if (!hasTrack()) {
      dockQueueEl.hidden = true;
      return;
    }
    dockQueueEl.hidden = false;
    dockQueueEl.appendChild(el("p", { className: "player-dock-queue-label m-0 pt-2 pr-2.5 pb-1 pl-2.5 font-sans text-[10px] tracking-[0] normal-case text-base-content/68", text: stageMode ? "Queue" : "Up next" }));
    if (!items.length && !finding) {
      dockQueueEl.appendChild(el("p", { className: "player-dock-queue-empty m-0 pt-0 pr-2.5 pb-2.5 pl-2.5 text-[11px] text-base-content/68", text: "Nothing queued." }));
      return;
    }
    // Divider between the explicitly-queued layer and Post-queue (the
    // background playlist — shuffle-all/tracklist continuation/
    // auto-recommend filler): shown once, right before the first
    // Post-queue row, and only if something (current or queued) actually
    // preceded it — otherwise the panel's own header already says it all.
    let sawNonPostQueueRow = false;
    for (const item of items) {
      const isCurrent = !!item.is_current;
      if (isCurrent || !item.is_post_queue) {
        sawNonPostQueueRow = true;
      } else if (sawNonPostQueueRow) {
        dockQueueEl.appendChild(el("p", { className: "player-dock-queue-divider m-0 pt-1.5 pr-2.5 pb-0.5 pl-2.5 font-sans text-[9px] tracking-[0] normal-case text-base-content/48 border-t border-t-base-300", text: "Post-queue" }));
        sawNonPostQueueRow = false;
      }
      const removeBtn = el("button", {
        type: "button",
        className: "player-dock-queue-remove",
        "aria-label": "Remove from queue",
        disabled: isCurrent,
        onclick: isCurrent
          ? null
          : () => Remote.command({ type: "remove", order_index: item.order_index }).catch(() => {}),
      });
      removeBtn.innerHTML = svgIcon("x", 12);
      dockQueueEl.appendChild(
        el("div", { className: "player-dock-queue-row flex items-center gap-1 border-b border-b-base-300 last:border-b-0" + (isCurrent ? " is-current" : "") }, [
          artBox(item.entry_id, "queue-thumb w-7 h-7 ml-1.5 rounded-[3px]", item.title),
          el("button", {
            type: "button",
            className: "player-dock-queue-jump",
            text: item.title || "(untitled)",
            onclick: () => Remote.command({ type: "jump", order_index: item.order_index }).catch(() => {}),
          }),
          originTag(item.origin),
          removeBtn,
        ])
      );
    }
    if (finding) dockQueueEl.appendChild(recommendRow(failed));
  }

  // The queue is running low and a top-up is on its way (or just failed).
  function recommendRow(failed) {
    return el("div", { className: "player-dock-queue-recommend flex items-center gap-2 py-2 px-2.5 font-sans text-[11px] text-base-content/68 border-t border-t-base-300", role: "status" }, [
      failed ? null : el("span", { className: "loading loading-spinner loading-xs text-primary", "aria-hidden": "true" }),
      el("span", { text: failed ? "Couldn't find more tracks. Trying again soon…" : "Finding more tracks…" }),
    ]);
  }

  document.addEventListener("recommend-state", () => renderDockQueue());

  function renderDevices() {
    devicesBtn.classList.toggle("is-remote", !!snap?.active_device && !isActive() && !isHere());
    if (devicesEl.hidden || !snap) return;
    devicesEl.innerHTML = "";
    devicesEl.appendChild(el("li", { className: "menu-title", text: "Play on" }));
    for (const d of snap.devices) {
      // The shell's own page never plays: only its native device is offered.
      if (Native.available && d.id === Remote.deviceId) continue;
      const self = d.id === Remote.playHereId;
      const active = d.id === snap.active_device;
      devicesEl.appendChild(
        el("li", {}, [el(
          "button",
          {
            type: "button",
            role: "menuitemradio",
            className: active ? "menu-active" : "",
            "aria-checked": String(active),
            onclick: () => {
              closeDevices();
              if (!active) Remote.command({ type: "transfer", to: d.id }).catch(() => {});
            },
          },
          [
            el("span", { text: deviceLabel(d.id) }),
            self ? el("span", { className: "badge badge-ghost badge-xs", text: "this tab" }) : null,
          ].filter(Boolean)
        )])
      );
    }
  }

  function closeDevices() {
    devicesEl.hidden = true;
    devicesBtn.setAttribute("aria-expanded", "false");
  }

  devicesBtn.addEventListener("click", (e) => {
    e.stopPropagation();
    devicesEl.hidden = !devicesEl.hidden;
    devicesBtn.setAttribute("aria-expanded", String(!devicesEl.hidden));
    renderDevices();
  });
  document.addEventListener("click", (e) => {
    if (!devicesEl.hidden && !devicesEl.contains(e.target)) closeDevices();
  });

  // The player view's line on where the playing recommendation came from
  // (`Recommend` tags each one): "From Auto-recommend › YouTube Music
  // radio · radio of …". Hidden for tracks queued by hand.
  const originEl = document.getElementById("player-origin");
  /// "From Auto-recommend › YouTube mix · Mix - …", or null.
  function originText(origin) {
    const path = (origin?.path ?? []).filter(Boolean);
    if (!path.length) return null;
    return `From ${path.join(" › ")}` + (origin.detail ? ` · ${origin.detail}` : "");
  }
  /// A queue row's short tag: the profile the track came from (the full
  /// origin in its tooltip); nothing for tracks queued by hand.
  function originTag(origin) {
    const text = originText(origin);
    if (!text) return null;
    const leaf = origin.path.filter(Boolean).at(-1);
    return el("span", { className: "badge badge-sm badge-ghost queue-origin flex-none max-w-[9em] justify-start", title: text, "aria-label": text }, [el("span", { className: "min-w-0 overflow-hidden text-ellipsis whitespace-nowrap", text: leaf })]);
  }
  let originKey = null;
  function showOrigin(origin) {
    const key = origin ? JSON.stringify(origin) : null;
    if (key === originKey) return;
    originKey = key;
    const path = (origin?.path ?? []).filter(Boolean);
    originEl.hidden = !path.length;
    if (!path.length) return originEl.replaceChildren();
    originEl.replaceChildren(
      document.createTextNode("From "),
      ...path.flatMap((name, i) => [i ? document.createTextNode(" › ") : null, el("b", { text: name })]).filter(Boolean),
      ...(origin.detail ? [document.createTextNode(` · ${origin.detail}`)] : [])
    );
  }

  function onSnapshot(s) {
    snap = s;
    currentTitle = s.current?.title || "";
    showOrigin(s.current?.origin);
    if (s.volume) {
      if (performance.now() - volumeEditedAt > 600) {
        volumeGlobal = s.volume.global;
        volumeByProvider = { ...s.volume.by_provider };
        muted = s.volume.muted;
      }
    } else {
      seedVolume();
    }

    if (isActive()) {
      teardownMirror();
      reconcileEngine(s);
    } else {
      if (mountedKey !== null) unmountEngine();
      progress = {
        pos: s.position_ms / 1000,
        at: performance.now(),
        playing: s.playing,
        duration: (s.duration_ms || 0) / 1000,
      };
      if (!s.current) {
        teardownMirror();
        surfaceEl.innerHTML = "";
        remoteCardKey = null;
      }
    }

    const has = hasTrack();
    barEl.hidden = !has;
    document.body.classList.toggle("has-player", has);
    if (!has) dockEl.hidden = true;
    else if (dockEl.hidden && (expanded || stageMode)) setExpanded(expanded);
    // After the dock's visibility is settled — the mirror only loads
    // into a dock that's showing.
    renderRemoteSurface();
    if (has) {
      const p = s.mounted?.provider;
      const artists = s.artists || [];
      const rest = artists.length ? [] : [currentArtist() || (p ? providerLabel(p) : null)];
      if (!isActive() && !isHere()) {
        rest.push(s.active_device ? `on ${deviceLabel(s.active_device)}` : "not playing");
      }
      updateBarMeta(currentTitle, artists, rest.filter(Boolean), coverUrl(s.current.entry_id), s.context);
    }
    prevBtn.disabled = !s.has_prev;
    nextBtn.disabled = !s.has_next;
    shuffleBtn.setAttribute("aria-pressed", String(s.shuffled));
    repeatBtn.setAttribute("aria-pressed", String(s.repeat !== "off"));
    repeatBtn.innerHTML = svgIcon(s.repeat === "one" ? "repeat-1" : "repeat", 13);
    repeatBtn.setAttribute(
      "aria-label",
      s.repeat === "off" ? "Repeat off" : s.repeat === "all" ? "Repeat all" : "Repeat one"
    );
    renderPlayPause();
    renderProgress();
    syncMediaSession(true);
    setVolumeUI();
    renderSwitcher();
    renderEditions();
    renderDockQueue();
    renderDevices();
    if (stageMode) syncStagePosition();
    onChangeCallback?.();
  }

  // Play/pause. On the active device this drives the embed directly
  // (inside the click's user gesture, which autoplay policies want) and
  // the embed's report updates everyone else; anywhere else it's a
  // command — and with nobody playing, "play" makes this tab the player.
  function togglePlay() {
    if (isActive() && localControllable) {
      if (localPlaying) enginePause();
      else enginePlay();
      return;
    }
    if (!snap?.current) return;
    Remote.command({ type: snap.active_device ? "toggle" : "play" }, { el: playPauseBtn }).catch(() => {});
  }

  function isPlayingEntry(entryId) {
    return snap?.current?.entry_id === entryId;
  }

  prevBtn.addEventListener("click", () => Remote.command({ type: "prev" }, { el: prevBtn }).catch(() => {}));
  nextBtn.addEventListener("click", () => Remote.command({ type: "next" }, { el: nextBtn }).catch(() => {}));
  playPauseBtn.addEventListener("click", togglePlay);
  // The guesses mirror the server (playback.rs: toggle_shuffle, cycle_repeat).
  const NEXT_REPEAT = { off: "all", all: "one", one: "off" };
  shuffleBtn.addEventListener("click", () =>
    Remote.command({ type: "toggle_shuffle" }, { el: shuffleBtn, predict: (s) => ({ ...s, shuffled: !s.shuffled }) }).catch(() => {})
  );
  repeatBtn.addEventListener("click", () =>
    Remote.command({ type: "cycle_repeat" }, { el: repeatBtn, predict: (s) => ({ ...s, repeat: NEXT_REPEAT[s.repeat] ?? "off" }) }).catch(() => {})
  );

  // ---- Media Session: the OS media controls of this device (a phone's
  // lock screen and notification, headset keys) ----
  //
  // Describes the session's track from the library rather than the
  // embed's own idea of it (a YouTube embed publishes its video title and
  // channel), and routes the OS buttons through the bar's paths. Which
  // session the OS shows when the audio comes from a cross-origin iframe
  // is still the browser's call. On the machine running the server, the
  // server publishes the session itself (`media_controls.rs`), whichever
  // device plays.
  function isPlayingNow() {
    return isActive() ? !!localPlaying : !!snap?.playing;
  }

  // Browsers hand the OS controls to a frame that's playing audio, and
  // the audio is in the embed's cross-origin iframe, whose own session
  // (the video's title, no queue) wins over this frame's. A looping,
  // effectively silent clip here, playing while the engine plays, makes
  // this frame a playing one too.
  let silentAudio = null;

  function silentClipUrl() {
    const rate = 8000;
    const samples = rate;
    const buf = new ArrayBuffer(44 + samples * 2);
    const v = new DataView(buf);
    const ascii = (at, s) => [...s].forEach((c, i) => v.setUint8(at + i, c.charCodeAt(0)));
    ascii(0, "RIFF");
    v.setUint32(4, 36 + samples * 2, true);
    ascii(8, "WAVE");
    ascii(12, "fmt ");
    v.setUint32(16, 16, true);
    v.setUint16(20, 1, true); // PCM
    v.setUint16(22, 1, true); // mono
    v.setUint32(24, rate, true);
    v.setUint32(28, rate * 2, true);
    v.setUint16(32, 2, true);
    v.setUint16(34, 16, true);
    ascii(36, "data");
    v.setUint32(40, samples * 2, true);
    // ±1 LSB rather than zeros: about −90 dBFS, inaudible, but a browser
    // that treats digitally silent media as not playing still counts it.
    for (let i = 0; i < samples; i++) v.setInt16(44 + i * 2, i % 2 ? 1 : -1, true);
    return URL.createObjectURL(new Blob([buf], { type: "audio/wav" }));
  }

  function syncSilentAudio() {
    if (!(isActive() && localPlaying)) {
      silentAudio?.pause();
      return;
    }
    if (!silentAudio) {
      silentAudio = new Audio(silentClipUrl());
      silentAudio.loop = true;
    }
    // Refused without a user gesture yet; a later sync retries.
    if (silentAudio.paused) silentAudio.play().catch(() => {});
  }

  // The library's credits, else what the playing source says (this
  // device's embed first: it knows before the session does).
  function currentArtist() {
    return snap?.artist || engineArtist || snap?.mounted?.artist || "";
  }

  function setEngineArtist(artist) {
    if ((artist || "") === engineArtist) return;
    engineArtist = artist || "";
    reportMounted();
    syncMediaSession();
  }

  /// What this device mounted, with the source's artist once it's known
  /// (often after mounting): the session hands it on to remotes and the
  /// server's OS media controls.
  function reportMounted() {
    if (lastMounted) report({ mounted: { ...lastMounted, artist: engineArtist || null } });
  }

  /// Sets an action's handler only when it changes, so the OS's buttons
  /// enable and disable with the bar's.
  function setMediaAction(action, fn) {
    if (mediaActions[action] === fn) return;
    mediaActions[action] = fn;
    try {
      mediaSession.setActionHandler(action, fn);
    } catch {
      // An action this browser doesn't support.
    }
  }

  const mediaPrev = () => Remote.command({ type: "prev" }).catch(() => {});
  const mediaNext = () => Remote.command({ type: "next" }).catch(() => {});

  /// `force` sends the position now; otherwise at most every few seconds,
  /// since the OS extrapolates it between updates.
  function syncMediaSession(force) {
    if (!mediaSession) return;
    syncSilentAudio();
    if (!hasTrack()) {
      mediaSession.metadata = null;
      mediaSession.playbackState = "none";
      mediaMetaKey = null;
      return;
    }
    const art = new URL(coverUrl(snap.current.entry_id), location.href).href;
    const artist = currentArtist();
    const key = JSON.stringify([snap.current.entry_id, currentTitle, artist, art]);
    if (key !== mediaMetaKey) {
      mediaMetaKey = key;
      mediaSession.metadata = new MediaMetadata({
        title: currentTitle || "(untitled)",
        artist,
        artwork: [{ src: art }],
      });
      force = true;
    }
    mediaSession.playbackState = isPlayingNow() ? "playing" : "paused";
    setMediaAction("previoustrack", snap.has_prev ? mediaPrev : null);
    setMediaAction("nexttrack", snap.has_next ? mediaNext : null);
    const now = performance.now();
    if (!force && now - mediaPositionAt < 5000) return;
    mediaPositionAt = now;
    const duration = progress.duration;
    if (!(duration > 0) || !mediaSession.setPositionState) return;
    try {
      mediaSession.setPositionState({ duration, position: Math.min(progressNow(), duration), playbackRate: 1 });
    } catch {}
  }

  if (mediaSession) {
    const pauseIfPlaying = () => {
      if (isPlayingNow()) togglePlay();
    };
    const handlers = {
      play: () => {
        if (!isPlayingNow()) togglePlay();
      },
      pause: pauseIfPlaying,
      stop: pauseIfPlaying,
      seekto: (d) => seekToSeconds(d.seekTime),
      seekbackward: (d) => seekToSeconds(progressNow() - (d.seekOffset || 10)),
      seekforward: (d) => seekToSeconds(progressNow() + (d.seekOffset || 10)),
    };
    for (const [action, fn] of Object.entries(handlers)) setMediaAction(action, fn);
  }
  expandBtn.addEventListener("click", () => setExpanded(!expanded));
  artBtn.addEventListener("click", () => setExpanded(!expanded));
  titleBtn.addEventListener("click", () => {
    if (snap?.current) viewEntry(snap.current.entry_id);
  });

  Remote.subscribe(onSnapshot);

  // Spotify radio (`SpotifyRadio`) plays its station on the account's
  // Soloist device, which takes the account's playback from this tab's
  // Spotify engine. `holdSpotify` notes where the engine was; the function
  // it resolves to puts the track back there, playing or paused as it was.
  // An album run handed to Spotify ends (the rest plays track by track).
  async function holdSpotify() {
    if (provider !== "spotify" || spotifyPending || !spotifyMountedId) return null;
    const token = mountToken;
    const id = spotifyMountedId;
    const track = edgeTrack;
    if (track) {
      if (!localPlaying) return null;
      const at = track.position();
      return () => {
        if (token !== mountToken) return;
        track.seek(at);
        track.play();
      };
    }
    const state = await Spotify.getCurrentState().catch(() => null);
    if (!state || token !== mountToken) return null;
    const heldAt = performance.now();
    return () => {
      if (token !== mountToken) return;
      spotifyRun = null;
      if (state.paused) {
        spotifyPending = { ids: [id], positionMs: state.position, token };
      } else {
        startSpotify([id], state.position + (performance.now() - heldAt), token);
      }
    };
  }

  return {
    holdSpotify,
    togglePlay,
    isPlayingEntry,
    openFinder,
    closeFinder,
    setStageMode,
    syncStagePosition,
    hasTrack,
    onChange: (fn) => {
      onChangeCallback = fn;
    },
  };
})();

export function refreshPlayIndicators() {
  const cta = document.getElementById("play-cta");
  if (cta) {
    const playing = Player.isPlayingEntry(Number(cta.dataset.entryId));
    cta.classList.toggle("is-playing", playing);
    cta.querySelector(".play-cta-icon").innerHTML = svgIcon(playing ? "pause" : "play", 13);
    cta.querySelector(".play-cta-label").textContent = playing ? "Playing" : "Play";
  }
  for (const row of document.querySelectorAll(".manifest-row[data-entry-id]")) {
    const playing = Player.isPlayingEntry(Number(row.dataset.entryId));
    row.classList.toggle("is-playing", playing);
    const icon = row.querySelector(".manifest-play-icon");
    if (icon) icon.innerHTML = svgIcon(playing ? "pause" : "play", 12);
    const playBtn = row.querySelector(".manifest-play");
    if (playBtn) playBtn.setAttribute("aria-label", playing ? "Pause" : "Play");
  }
}

// Player mode's empty state ("nothing playing") vs. its stage/queue
// wrapper — kept in sync on every session change rather than only when
// the mode switch happens, so playback started from Library/the rail (or
// from another device) while Player mode is open updates it live.
export function refreshPlayerStageVisibility() {
  const has = Player.hasTrack();
  playerStageWrapEl.hidden = !has;
  playerStageEmptyEl.hidden = has;
  // Unhiding the wrap just now is what gives `#player-stage-mount` its
  // real on-page size/position — re-sync the overlay against it.
  Player.syncStagePosition();
}
