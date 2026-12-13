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
  const box = el("span", { className: `art ${className}`, "aria-hidden": "true" }, [
    el("span", { className: "art-initial", text: initial }),
  ]);
  if (entryId == null) return box;
  const img = el("img", { alt: "", loading: "lazy", decoding: "async" });
  img.onload = () => box.classList.add("has-art");
  img.onerror = () => img.remove();
  img.src = coverUrl(entryId);
  box.appendChild(img);
  return box;
}
