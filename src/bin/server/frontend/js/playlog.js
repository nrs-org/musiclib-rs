// @ts-check
import { Backend } from "./backend.js";
import { api, postJson } from "./api.js";
import { ShuffleMix } from "./shuffle-mix.js";

// ---------- play log: each track start reported to the server ----------
//
// One play per track the active device starts (`Player`'s `mountEngine`), reported to
// `/api/plays` (see `plays.rs`) with how much was actually heard: a
// position advance that keeps pace with the wall clock counts, a seek or
// a pause doesn't. Measuring against the wall clock rather than a fixed
// step keeps background tabs counted, whose timers the browser throttles
// to a tick a minute. Reports go out every REPORT_EVERY_S of new
// listening, when the track changes, and by beacon when the page closes.
// A play under MIN_COUNTED_S is a skip: logged, not noted for the shuffle
// cooldown. The server owns the log; the NRS extension reads it there.
//
// Each report also carries the stretches of the track heard since the
// last one (`segments`, [from, to] positions in seconds: a seek or a pause
// ends one) and the current position, and the last report of a play is
// `final`: the server passes them on as YouTube watch time
// (`youtube_history.rs`).
export const PlayLog = (() => {
  const MIN_COUNTED_S = 10;
  const REPORT_EVERY_S = 30;
  let cur = null;
  const listeners = new Set();
  const round = (s) => Math.round(s * 10) / 10;

  /// The stretches heard since the last report; an open one carries on
  /// from where it was cut.
  function drainSegments(play) {
    const segments = play.segments;
    if (play.segStart != null && play.lastPos > play.segStart) {
      segments.push([play.segStart, play.lastPos]);
      play.segStart = play.lastPos;
    }
    play.segments = [];
    return segments.map(([from, to]) => [round(from), round(to)]);
  }

  function report(play, useBeacon, final = false) {
    if (!play || play.playId == null || (play.listened <= play.reported && !final) || play.sentFinal) return;
    const segments = drainSegments(play);
    const body = JSON.stringify({
      listened_seconds: round(play.listened),
      reporter: play.reporter,
      segments,
      position: play.lastPos == null ? undefined : round(play.lastPos),
      final: final || undefined,
    });
    const url = `/api/plays/${play.playId}`;
    const previous = play.reported;
    play.reported = play.listened;
    if (final) play.sentFinal = true;
    if (useBeacon && navigator.sendBeacon) {
      navigator.sendBeacon(Backend.url(url), new Blob([body], { type: "application/json" }));
      return;
    }
    fetch(Backend.url(url), { method: "POST", headers: { "Content-Type": "application/json" }, body })
      .then((res) => {
        if (!res.ok) throw new Error(res.statusText);
      })
      .catch(() => {
        play.reported = previous;
        play.segments = segments.concat(play.segments);
        play.sentFinal = false;
      });
  }

  /// `youtubeList`: the YouTube playlist the track was queued from (a
  /// radio's), `{id, history}`, or null.
  function start(entryId, sessionKey, youtubeList) {
    finish();
    const reporter = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
    const play = {
      entryId, reporter, playId: null, listened: 0, base: 0, reported: 0, lastPos: null, lastAt: 0, counted: false,
      segments: [], segStart: null, finished: false, sentFinal: false,
    };
    cur = play;
    postJson("/api/plays", { entry_id: entryId, session_key: sessionKey || undefined, youtube_list: youtubeList || undefined })
      .then((res) => {
        play.playId = res.play_id;
        play.base = res.listened_seconds || 0;
        // Heard before the id arrived, or already replaced: report now.
        if (play.finished) report(play, false, true);
        else if (play.listened - play.reported >= REPORT_EVERY_S) report(play);
      })
      .catch(() => {});
  }

  /// Ends the stretch being heard, if any.
  function cut(play) {
    if (play.segStart != null && play.lastPos > play.segStart) play.segments.push([play.segStart, play.lastPos]);
    play.segStart = null;
  }

  /// Fed every progress poll of whichever provider is mounted.
  function progress(position) {
    const play = cur;
    if (!play || !Number.isFinite(position)) return;
    const now = performance.now() / 1000;
    if (play.lastPos != null) {
      const step = position - play.lastPos;
      const wall = now - play.lastAt;
      if (step > 0 && step <= wall * 1.5 + 1) {
        play.listened += step;
        if (play.segStart == null) play.segStart = play.lastPos;
      } else if (step !== 0 || play.segStart != null) {
        cut(play);
      }
    }
    play.lastPos = position;
    play.lastAt = now;
    if (!play.counted && play.base + play.listened >= MIN_COUNTED_S) {
      play.counted = true;
      ShuffleMix.notePlayed(play.entryId);
    }
    if (play.listened - play.reported >= REPORT_EVERY_S) report(play);
    for (const fn of listeners) fn(play);
  }

  /// A different source of the same track was mounted: its position
  /// starts over, which isn't a step.
  function sourceChanged() {
    if (!cur) return;
    cut(cur);
    cur.lastPos = null;
  }

  function finish() {
    if (cur) {
      cut(cur);
      cur.finished = true;
      report(cur, false, true);
    }
    cur = null;
  }

  // A page kept for the back/forward cache may play on: not final then.
  window.addEventListener("pagehide", (e) => report(cur, true, !e.persisted));

  return {
    start,
    progress,
    sourceChanged,
    finish,
    current: () => cur,
    onProgress: (fn) => listeners.add(fn),
  };
})();
