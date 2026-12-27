// @ts-check
import { api, postJson } from "./api.js";
import { LibraryChanges } from "./library-changes.js";
import { rowMenuButton } from "./row-menu.js";
import { Server } from "./server.js";
import { el } from "./util.js";

// "Get full info" in a name-only song's row menu: imports it now, as pasting
// its link would (POST /api/entries/{id}/full-info). Only on a server that
// can import (not the edge copy).

/** Whether the row offers it. @param {{ stub?: boolean }} track */
export const offersFullInfo = (track) => !!track.stub && Server.canIngest();

/** @param {number} entryId */
async function run(entryId) {
  const started = await postJson(`/api/entries/${entryId}/full-info`, {});
  if (!started.job_id) return;
  for (;;) {
    await new Promise((r) => setTimeout(r, 1500));
    const job = await api(`/api/jobs/${started.job_id}`);
    if (job.status === "succeeded") return;
    if (job.status !== "pending" && job.status !== "running") throw new Error(job.error?.message || job.status);
  }
}

/**
 * The menu item; its progress shows under the row.
 * @param {{ entry_id: number, stub?: boolean }} track
 */
export function fullInfoItem(track) {
  return {
    label: "Get full info",
    /** @param {HTMLElement} opener */
    onclick: async (opener) => {
      const note = el("span", { className: "basis-full col-span-full text-[12px] text-base-content/68", role: "status", text: "Getting full info…" });
      opener.closest("li")?.appendChild(note);
      track.stub = false;
      try {
        await run(track.entry_id);
        note.textContent = "Full info added.";
        LibraryChanges.changed();
      } catch (err) {
        track.stub = true;
        note.textContent = `Couldn't get full info: ${err instanceof Error ? err.message : err}`;
        note.classList.add("text-error");
      }
    },
  };
}

/**
 * A "⋯" button holding only this item, for rows with no menu of their own.
 * @param {{ entry_id: number, stub?: boolean }} track
 */
export function fullInfoMenu(track) {
  if (!offersFullInfo(track)) return null;
  return rowMenuButton(
    "flex-none flex items-center justify-center w-6 h-6 p-0 bg-transparent border-0 rounded-[50%] text-base-content/68 cursor-pointer hover:text-base-content pointer-coarse:min-h-11 pointer-coarse:min-w-11 max-[760px]:[.playlist-row_&]:w-9 max-[760px]:[.playlist-row_&]:min-w-9",
    "More actions",
    () => (track.stub ? [fullInfoItem(track)] : [])
  );
}
