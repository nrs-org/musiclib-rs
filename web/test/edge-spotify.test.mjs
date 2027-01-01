// The edge Spotify stream, against a fake <audio>: `node --test web/test/*.mjs`.
import assert from "node:assert/strict";
import { beforeEach, mock, test } from "node:test";

import {
  EdgeSpotifyTrack,
  SEEK_DEBOUNCE_MS,
  STALL_MS,
  START_STALL_MS,
  playableQuality,
} from "../../src/bin/server/frontend/js/edge-spotify.js";

class FakeAudio extends EventTarget {
  opened = [];
  src = "";
  currentTime = 0;
  volume = 1;
  ended = false;
  error = null;
  refuse = null;

  set source(url) {
    this.src = url;
  }
  play() {
    if (this.src) this.opened.push(new URL(this.src, "http://pc"));
    return this.refuse ? Promise.reject(this.refuse) : Promise.resolve();
  }
  pause() {
    this.fire("pause");
  }
  load() {
    this.currentTime = 0;
    this.ended = false;
    this.error = null;
    this.fire("emptied");
  }
  removeAttribute() {
    this.src = "";
  }
  fire(type) {
    this.dispatchEvent(new Event(type));
  }
}

beforeEach(() => {
  mock.timers.reset();
  mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
});

function make(over = {}) {
  const audio = new FakeAudio();
  const events = [];
  const names = ["connecting", "playing", "paused", "blocked", "cut", "ended", "failed"];
  const track = new EdgeSpotifyTrack({
    audio,
    url: (path) => path,
    trackId: "3zTtxetvDIMMREHrj4MhKm",
    positionMs: 0,
    durationMs: 200_000,
    quality: () => "160k",
    volume: 0.5,
    on: Object.fromEntries(names.map((n) => [n, () => events.push(n)])),
    ...over,
  });
  const pos = () => audio.opened.at(-1).searchParams.get("pos_ms");
  return { audio, track, events, pos };
}

// A second at a time: the watchdog reads the clock at each of its ticks.
function wait(ms) {
  for (; ms > 0; ms -= 1000) mock.timers.tick(Math.min(ms, 1000));
}

function playTo(audio, seconds) {
  audio.currentTime = seconds;
  audio.fire("playing");
}

test("a track mounted paused asks the edge for nothing", () => {
  const { audio, track, events } = make({ positionMs: 60_000 });
  track.pause();
  track.seek(90_000);
  wait(60_000);
  assert.equal(audio.opened.length, 0);
  assert.equal(track.position(), 90_000);
  assert.deepEqual(events, ["paused"]);
});

test("starts at a position, which counts from the stream's start", () => {
  const { audio, track, pos } = make({ positionMs: 60_000 });
  track.play();
  assert.equal(pos(), "60000");
  assert.equal(audio.opened[0].pathname, "/api/spotify/stream");
  assert.equal(audio.opened[0].searchParams.get("quality"), "160k");
  assert.equal(audio.volume, 0.5);
  assert.equal(track.position(), 60_000);
  playTo(audio, 5);
  assert.equal(track.position(), 65_000);
});

test("pause drops the stream and resume opens one where it was", () => {
  const { audio, track, events, pos } = make();
  track.play();
  playTo(audio, 30);
  track.pause();
  assert.equal(audio.src, "");
  assert.equal(track.position(), 30_000);
  track.play();
  assert.equal(pos(), "30000");
  assert.deepEqual(events, ["connecting", "playing", "paused", "connecting"]);
});

test("a pause from outside is a pause", () => {
  const { audio, track, events } = make();
  track.play();
  playTo(audio, 10);
  audio.pause();
  assert.equal(track.state, "idle");
  assert.equal(events.at(-1), "paused");
});

test("seeks in a row open one stream", () => {
  const { audio, track, pos } = make();
  track.play();
  playTo(audio, 10);
  track.seek(50_000);
  mock.timers.tick(SEEK_DEBOUNCE_MS - 1);
  track.seek(80_000);
  assert.equal(track.position(), 80_000);
  mock.timers.tick(SEEK_DEBOUNCE_MS);
  assert.equal(audio.opened.length, 2);
  assert.equal(pos(), "80000");
});

test("the end is reported once", () => {
  const { audio, track, events } = make();
  track.play();
  playTo(audio, 199);
  audio.ended = true;
  audio.fire("pause");
  audio.fire("ended");
  audio.fire("ended");
  assert.deepEqual(events.slice(2), ["ended"]);
  assert.equal(track.state, "done");
});

test("an early end pauses: no retry, no next track", () => {
  const { audio, track, events, pos } = make();
  track.play();
  playTo(audio, 40);
  audio.ended = true;
  audio.fire("ended");
  wait(120_000);
  assert.deepEqual(events.slice(2), ["cut"]);
  assert.equal(audio.opened.length, 1);
  track.play();
  assert.equal(pos(), "40000");
});

test("an error is retried once at the same position, then reported", () => {
  const { audio, track, events, pos } = make();
  track.play();
  playTo(audio, 20);
  audio.fire("error");
  assert.equal(audio.opened.length, 2);
  assert.equal(pos(), "20000");
  audio.fire("error");
  assert.equal(events.at(-1), "failed");
  assert.equal(audio.opened.length, 2);
  assert.equal(audio.src, "");
});

test("a stall is retried once, then reported", () => {
  const { audio, track, events } = make();
  track.play();
  wait(START_STALL_MS - 2000);
  assert.equal(audio.opened.length, 1);
  wait(4000);
  assert.equal(audio.opened.length, 2);
  playTo(audio, 3);
  wait(STALL_MS + 3000);
  assert.equal(events.at(-1), "failed");
  assert.equal(audio.opened.length, 2);
});

test("a blocked autoplay closes the stream", async () => {
  const { audio, track, events } = make();
  audio.refuse = Object.assign(new Error("no gesture"), { name: "NotAllowedError" });
  track.play();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(events.at(-1), "blocked");
  assert.equal(audio.src, "");
});

test("a closed track is silent", () => {
  const { audio, track, events } = make();
  track.play();
  playTo(audio, 10);
  track.close();
  const seen = events.length;
  audio.fire("ended");
  audio.fire("error");
  track.play();
  track.seek(1000);
  wait(120_000);
  assert.equal(audio.src, "");
  assert.equal(audio.opened.length, 1);
  assert.equal(events.length, seen);
});

test("picks a quality the browser can play", () => {
  const only = (...types) => (type) => types.some((t) => type.startsWith(t));
  assert.equal(playableQuality("160k", only("audio/ogg", "audio/flac")), "160k");
  assert.equal(playableQuality("flac", only("audio/ogg", "audio/flac")), "flac");
  assert.equal(playableQuality("flac", only("audio/ogg")), "256k");
  assert.equal(playableQuality("96k", only("audio/flac")), "flac");
  assert.equal(playableQuality("96k", only()), null);
});
