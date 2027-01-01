// @ts-check
// Spotify through the edge server's stream (`/api/spotify/stream`, see
// docs/plan-edge-server.md): an `<audio>` element plays what the edge's own
// Spotify player plays. No imports, so the tests can drive it with fakes.
//
// The stream is live and cannot be seeked or held: seeking opens another one
// at the new position, pausing drops it (the edge pauses Spotify a moment
// after the connection closes) and resuming opens one at the saved position.
// Dropping rather than calling `/api/spotify/stream/pause` matters: the edge
// has one player, and that call would also stop what another device has
// started on it since.

/** How long a seek waits for the next one before it opens a stream. */
export const SEEK_DEBOUNCE_MS = 250;
/** Longest wait for the first audio: the edge may have to load the track. */
export const START_STALL_MS = 30_000;
/** Longest the audio may stand still once it plays. */
export const STALL_MS = 12_000;
/** A stream ending this far before the track does was taken over or cut. */
export const END_SLACK_MS = 5000;
/** Audio played after which the one retry is available again. */
const HEALTHY_MS = 30_000;

const OPUS = 'audio/ogg; codecs="opus"';
const FLAC = "audio/flac";

/**
 * The `quality` to ask for in this browser: the chosen one if it can play it,
 * else the other codec, else `null` (the edge stream can't be used).
 * @param {string} quality
 * @param {(type: string) => boolean} canPlay
 */
export function playableQuality(quality, canPlay) {
  if (quality === "flac" && canPlay(FLAC)) return "flac";
  if (canPlay(OPUS)) return quality === "flac" ? "256k" : quality;
  return canPlay(FLAC) ? "flac" : null;
}

let sid = 0;

/**
 * One track's playback. `state`: "idle" (no stream: paused), "pending" (a
 * seek waiting to open one), "open", "done" (played to the end), "closed".
 */
export class EdgeSpotifyTrack {
  /**
   * @param {object} o
   * @param {HTMLAudioElement} o.audio
   * @param {(path: string) => string} o.url
   * @param {string} o.trackId
   * @param {number} o.positionMs
   * @param {number} o.durationMs 0 if unknown
   * @param {() => string} o.quality
   * @param {number} o.volume 0..1
   * @param {object} o.on
   * @param {() => void} o.on.connecting a stream was asked for
   * @param {() => void} o.on.playing
   * @param {() => void} o.on.paused
   * @param {() => void} o.on.blocked the browser refused to start
   * @param {() => void} o.on.cut the stream ended well before the track did
   * @param {() => void} o.on.ended
   * @param {() => void} o.on.failed after the retry failed too
   */
  constructor({ audio, url, trackId, positionMs, durationMs, quality, volume, on }) {
    this.audio = audio;
    this.url = url;
    this.trackId = trackId;
    this.durationMs = durationMs;
    this.quality = quality;
    this.volume = volume;
    this.on = on;
    this.state = "idle";
    this.positionMs = positionMs;
    this.startMs = 0;
    this.started = false;
    this.retried = false;
    this.listeners = null;
    this.debounce = null;
    this.watchdog = null;
  }

  /** Where playback is, in ms. */
  position() {
    const at = this.state === "open" && this.started ? this.startMs + this.audio.currentTime * 1000 : this.positionMs;
    return this.durationMs > 0 ? Math.min(at, this.durationMs) : at;
  }

  play() {
    if (this.state === "open" || this.state === "pending" || this.state === "closed") return;
    if (this.state === "done") this.positionMs = 0;
    this.retried = false;
    this.open();
  }

  pause() {
    if (this.state === "closed") return;
    if (this.state === "open" || this.state === "pending") {
      this.positionMs = this.position();
      this.drop();
      this.state = "idle";
    }
    this.on.paused();
  }

  /** @param {number} ms */
  seek(ms) {
    if (this.state === "closed") return;
    const playing = this.state === "open" || this.state === "pending";
    this.drop();
    this.positionMs = Math.max(0, ms);
    this.retried = false;
    this.state = playing ? "pending" : "idle";
    if (playing) this.debounce = setTimeout(() => this.open(), SEEK_DEBOUNCE_MS);
  }

  /** @param {number} volume 0..1 */
  setVolume(volume) {
    this.volume = volume;
    if (this.state !== "closed") this.audio.volume = volume;
  }

  /** For good: the element belongs to the next track afterwards. */
  close() {
    if (this.state === "closed") return;
    this.positionMs = this.position();
    this.drop();
    this.state = "closed";
  }

  /** Closes the connection, which is what stops the edge. */
  drop() {
    clearTimeout(this.debounce);
    clearInterval(this.watchdog);
    this.started = false;
    if (!this.listeners) return;
    // First, so that what emptying the element fires is not heard.
    this.listeners.abort();
    this.listeners = null;
    this.audio.pause();
    this.audio.removeAttribute("src");
    this.audio.load();
  }

  open() {
    this.drop();
    // The edge starts at 0 below 1.5 s, and stays clear of the end.
    let start = this.positionMs > 1500 ? Math.round(this.positionMs) : 0;
    if (this.durationMs > 2000) start = Math.min(start, Math.round(this.durationMs) - 1500);
    this.startMs = this.positionMs = start;
    this.state = "open";

    const query = new URLSearchParams({
      track: this.trackId,
      pos_ms: String(start),
      quality: this.quality(),
      // A new URL each time, so nothing answers it from a cache.
      sid: String((sid = Math.max(sid + 1, Date.now()))),
    });
    const audio = this.audio;
    const listeners = new AbortController();
    this.listeners = listeners;
    const listen = (type, fn) => audio.addEventListener(type, fn, { signal: listeners.signal });
    listen("playing", () => {
      this.started = true;
      this.on.playing();
    });
    // Paused by something other than us (headphones unplugged, the OS).
    listen("pause", () => {
      if (!audio.ended && !audio.error) this.pause();
    });
    listen("ended", () => this.finish());
    listen("error", () => this.fail());
    audio.src = this.url(`/api/spotify/stream?${query}`);
    audio.volume = this.volume;
    this.watch();
    this.on.connecting();
    Promise.resolve(audio.play()).catch((err) => {
      // Other rejections fire `error` too, or come from `drop`.
      if (listeners.signal.aborted || err?.name !== "NotAllowedError") return;
      this.drop();
      this.state = "idle";
      this.on.blocked();
    });
  }

  watch() {
    let last = 0;
    let since = Date.now();
    this.watchdog = setInterval(() => {
      const at = this.audio.currentTime;
      if (at > last) {
        last = at;
        since = Date.now();
        if (at * 1000 >= HEALTHY_MS) this.retried = false;
      } else if (Date.now() - since > (last > 0 ? STALL_MS : START_STALL_MS)) {
        this.fail();
      }
    }, 1000);
  }

  finish() {
    const at = this.position();
    const early = this.durationMs > 0 && at < this.durationMs - END_SLACK_MS;
    this.drop();
    this.positionMs = at;
    if (early) {
      this.state = "idle";
      this.on.cut();
    } else {
      this.state = "done";
      this.on.ended();
    }
  }

  fail() {
    this.positionMs = this.position();
    if (!this.retried) {
      this.retried = true;
      this.open();
      return;
    }
    this.drop();
    this.state = "idle";
    this.on.failed();
  }
}
