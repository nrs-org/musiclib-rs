// @ts-check
import { S } from "./state.js";
import { api } from "./api.js";

// ---------- library changes: tell the player to reload ----------
//
// The dock and the now-playing drawer cache what they show per track, so
// a write that changes editions, titles, credits or sources has to tell
// them. `postJson`/`del` report such writes here; other tabs of this
// browser hear about them over a BroadcastChannel. A burst of writes
// (a batch merge) reloads once.
export const LibraryChanges = (() => {
  const WRITES = /^\/api\/(relations\/|songs\/edit|nrs\/merge|source-privacy|barriers\/|entries\/\d+\/(display-name|credits\/|split))/;
  const listeners = new Set();
  let timer = null;
  let channel = null;
  try {
    channel = new BroadcastChannel("musiclib-library");
    channel.onmessage = () => schedule();
  } catch {}
  function schedule() {
    clearTimeout(timer);
    timer = setTimeout(() => listeners.forEach((fn) => fn()), 100);
  }
  function changed() {
    schedule();
    channel?.postMessage("changed");
  }
  return {
    wrote(path) {
      if (WRITES.test(path)) changed();
    },
    // A change made by a job rather than one write (the source finder's
    // `attach-source`), reported once it's done.
    changed,
    subscribe: (fn) => listeners.add(fn),
  };
})();
