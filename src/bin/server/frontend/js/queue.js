// @ts-check
import { setStatus } from "./api.js";
import { Player } from "./player.js";
import { Recommend } from "./recommend.js";
import { Remote } from "./remote.js";

// ---------- queue actions: commands to the shared session ----------
//
// The queue itself (play order, shuffle/repeat, the Queue vs Post-queue
// layers, auto-recommend top-up) lives server-side now — see
// playback.rs's `Queue`. These just say what the library UI wants; the
// result arrives as a snapshot, on every device. They play on whichever
// device is active, or on this one if none is.
export async function playbackCommand(cmd) {
  try {
    await Remote.command(cmd);
    return true;
  } catch (err) {
    setStatus(err.message);
    return false;
  }
}

// What the server's queue stores of a track (`playback::QueueItem`);
// `release_id` is the album a tracklist was played from, for the
// now-playing drawer, and `release_pos` its place in that tracklist (for
// smart transitions).
export function queueItem(t) {
  return {
    entry_id: t.entry_id,
    title: t.title ?? null,
    release_id: t.release_id ?? null,
    release_pos: t.release_pos ?? null,
    origin: t.origin ?? null,
    // Only recommendations set it (`Recommend`): the source to play.
    source: t.play_source ?? null,
  };
}

export function startQueue(items, index) {
  playbackCommand({
    type: "set_queue",
    items: items.map(queueItem),
    start_index: index,
  });
}

export function playStandalone(entryId, title) {
  startQueue([{ entry_id: entryId, title }], 0);
}

// The "Queue" affordance on a track's play button / tracklist row: adds
// it to the Queue layer, ahead of Post-queue, without disturbing what's
// playing — or just starts it, if nothing is.
export async function queueTrack(entryId, title) {
  const wasPlaying = Player.hasTrack();
  if ((await playbackCommand({ type: "queue", item: { entry_id: entryId, title: title ?? null } })) && wasPlaying) {
    setStatus(`Queued "${title || "track"}".`);
  }
}

/// "Shuffle all" in the rail header — there's no playlist concept yet, so
/// this is the closest equivalent to Spotify's Liked-Songs shuffle: a
/// batch from the "Shuffle all" profile (see `Recommend`; the rail's
/// dropdown picks it), played on the shared session in its order.
export async function shuffleLibrary() {
  setStatus("Shuffling your library…");
  let tracks = [];
  try {
    const d = await Recommend.load();
    tracks = await Recommend.generate(d.shuffle, d.shuffleBatch, { use: "Shuffle all" });
  } catch (err) {
    setStatus(`Couldn't shuffle the library: ${err.message}`);
    return;
  }
  if (!tracks.length) {
    setStatus("No playable tracks found to shuffle.");
    return;
  }
  if (await playMixBatch(tracks)) setStatus("");
}

/// Plays a `ShuffleMix` batch ("Shuffle all", or the settings preview) on
/// the shared session, in the order the mix arranged it.
export function playMixBatch(tracks) {
  return playbackCommand({ type: "shuffle_library", items: tracks.map(queueItem) });
}

/// The radios' seeds: the playing track, then the queue from its end.
export function radioSeeds(s) {
  const queued = (s.queue ?? []).map((r) => r.entry_id).reverse();
  return [...new Set([s.current?.entry_id, ...queued].filter((id) => id != null))];
}

/// `lists` merged with each list's items spread evenly through the
/// result, in their own order; the first list's first item leads.
export function interleave(...lists) {
  const keyed = lists.flatMap((list, j) =>
    list.map((item, i) => ({ item, key: (i + j / lists.length) / list.length }))
  );
  return keyed.sort((x, y) => x.key - y.key).map((x) => x.item);
}

/// `total` split by `shares` ({key: fraction}) into whole counts summing
/// to `total`: floors, then the largest remainders get one more.
export function apportion(shares, total) {
  const exact = Object.entries(shares).map(([key, share]) => [key, share * total]);
  const counts = Object.fromEntries(exact.map(([key, x]) => [key, Math.floor(x)]));
  let left = total - Object.values(counts).reduce((a, b) => a + b, 0);
  for (const [key] of [...exact].sort((a, b) => (b[1] % 1) - (a[1] % 1))) {
    if (left-- <= 0) break;
    counts[key] += 1;
  }
  return counts;
}
