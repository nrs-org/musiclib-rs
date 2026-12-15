// @ts-check
import { Backend } from "./backend.js";
import { S } from "./state.js";
import { api } from "./api.js";
import { el } from "./util.js";

export function coverUrl(entryId) {
  return Backend.url(`/api/entries/${entryId}/cover?rev=${S.coverRev}`);
}

// A picture box: the entry's cover, faded in once loaded, over the title's
// first letter, which stays when there's no cover. `loading="lazy"`
// defers covers far down a long list.
export function artBox(entryId, className, title) {
  const initial = [...(title || "").trim()][0] || "♪";
  const box = el("span", { className: `art ${className} relative flex-none flex items-center justify-center overflow-hidden bg-(--paper-deeper) text-base-content/48 [&.has-art_img]:opacity-100`, "aria-hidden": "true" }, [
    el("span", { className: "art-initial [.result-thumb_&]:text-[14px] [.release-cover_&]:text-[60px] [.release-cover_&]:opacity-50 [.art.has-art_&]:invisible [.track-thumb_&]:text-[15px] [.hero-art_&]:text-[72px] max-[560px]:[.hero-art_&]:text-[40px] [.player-dock-spotify-art_&]:text-[30px] [.queue-thumb_&]:text-[12px] [#player-dock.stage_.player-dock-spotify-art_&]:text-[64px] max-[560px]:[#player-dock.stage_.player-dock-spotify-art_&]:text-[40px] max-[760px]:[.playlist-row_.track-thumb_&]:text-[20px] [font-family:var(--serif)] leading-[1]", text: initial }),
  ]);
  if (entryId == null) return box;
  const img = el("img", { className: "absolute inset-0 w-full h-full object-cover opacity-0 transition-opacity duration-200", alt: "", loading: "lazy", decoding: "async" });
  img.onload = () => box.classList.add("has-art");
  img.onerror = () => img.remove();
  img.src = coverUrl(entryId);
  box.appendChild(img);
  return box;
}
