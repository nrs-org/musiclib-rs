// @ts-check
import { S } from "./state.js";
import { api, postJson } from "./api.js";
import { el } from "./util.js";

/// One song bound to several NRS entries (each bound on its own, then
/// linked in the library): pick the one to keep, preview, and merge the
/// rest into it (`POST /api/nrs/merge`). The drawer and entry pages both
/// show it; `onMerged` reloads whichever asked.
export function nrsDuplicatesPanel(dupes, onMerged) {
  const weight = (e) => e.impacts + e.relations;
  let keep = dupes.reduce((best, e) => (weight(e) > weight(best) ? e : best)).id;
  let previewed = null;
  const name = `nrs-keep-${++S.dupePanels}`;
  const summary = el("div");
  const statusEl = el("p", { className: "np-status text-[12px] text-base-content/48 [&.is-error]:text-error" });
  const previewBtn = el("button", { className: "btn btn-sm", type: "button", text: "Preview merge" });
  const mergeBtn = el("button", { className: "btn btn-sm", type: "button", text: "Merge", hidden: true });
  const picks = dupes.map((e) =>
    el("label", { className: "np-dupe block font-sans text-[11px] mt-0 mr-0 mb-1 ml-0 [overflow-wrap:anywhere] [&_a]:text-(color:--brass-ink)" }, [
      el("input", {
        type: "radio",
        name,
        value: e.id,
        checked: e.id === keep,
        onchange: () => {
          keep = e.id;
          previewed = null;
          mergeBtn.hidden = true;
          summary.replaceChildren();
          statusEl.textContent = "";
        },
      }),
      el("span", { text: ` keep ${e.title || e.id} · ${e.impacts} impact${e.impacts === 1 ? "" : "s"} · ${e.relations} relation${e.relations === 1 ? "" : "s"} · ` }),
      el("a", { href: e.link, target: "_blank", rel: "noopener", text: "Open in NRS ↗" }),
      el("span", { className: "np-dupe-bind block pl-5 text-base-content/48", text: e.store_id || e.id }),
    ])
  );
  const others = () => dupes.filter((e) => e.id !== keep);
  const describe = (from, r) => {
    const plan = r.plan;
    const c = r.cleanup;
    const lines = [`${from.title || from.id}: moves ${plan.impacts.length} impact(s), ${plan.relations.length} relation(s)`];
    const params = (i) => Object.entries(i.params).filter(([k]) => k !== "source" && k !== "kind").map(([k, v]) => `${k} ${v}`).join(", ");
    for (const i of c.drop_impacts) lines.push(`drops its ${i.kind} (${params(i)})`);
    if (c.consumed) lines.push(`listening ${c.consumed.minutes_before.toFixed(2)} → ${c.consumed.minutes_after.toFixed(2)} min`);
    for (const rel of c.drop_relations) lines.push(`drops a repeated ${rel.kind} with ${rel.other}`);
    for (const conflict of plan.conflicts) lines.push(`blocked: ${conflict}`);
    return lines;
  };
  const busy = async (btn, text, run) => {
    if (btn.getAttribute("aria-busy") === "true") return;
    btn.setAttribute("aria-busy", "true");
    statusEl.className = "np-status text-[12px] text-base-content/48 [&.is-error]:text-error";
    statusEl.textContent = text;
    try {
      statusEl.textContent = (await run()) || "";
    } catch (e) {
      statusEl.className = "np-status is-error text-[12px] text-base-content/48 [&.is-error]:text-error";
      statusEl.textContent = e.message;
    } finally {
      btn.removeAttribute("aria-busy");
    }
  };
  previewBtn.onclick = () =>
    busy(previewBtn, "Previewing…", async () => {
      const results = [];
      for (const from of others()) results.push([from, await postJson("/api/nrs/merge", { from: from.id, into: keep })]);
      summary.replaceChildren(...results.flatMap(([from, r]) => describe(from, r)).map((line) => el("p", { className: "np-sub", text: line })));
      previewed = keep;
      mergeBtn.hidden = results.some(([, r]) => r.plan.conflicts.length);
    });
  mergeBtn.onclick = () =>
    busy(mergeBtn, "Merging…", async () => {
      if (previewed !== keep) throw new Error("Preview first.");
      for (const from of others()) await postJson("/api/nrs/merge", { from: from.id, into: keep, apply: true });
      await onMerged();
      return "Merged.";
    });
  return el("div", { className: "nrs-dupes" }, [...picks, summary, el("div", { className: "np-actions flex items-center gap-2 flex-wrap mt-2.5" }, [previewBtn, mergeBtn]), statusEl]);
}

/// The entry page's warning when what it ranks as in NRS is several NRS
/// entries. Stays hidden without NRS, or with one entry or none.
export async function loadNrsDuplicates(entryId, box) {
  let data = null;
  try {
    data = await api(`/api/nrs/duplicates/${entryId}`);
  } catch {}
  const dupes = data?.duplicates || [];
  box.hidden = dupes.length < 2;
  if (box.hidden) return;
  box.replaceChildren(
    el("p", { className: "nrs-dupes-title font-sans text-[12px] text-error mt-0 mr-0 mb-1 ml-0", text: `${dupes.length} NRS entries for this ${box.dataset.kind || "entry"}` }),
    el("p", { className: "np-sub", text: "Each was added to NRS before the library linked them, so scores and listening time are split between them. Merge them into one:" }),
    nrsDuplicatesPanel(dupes, () => loadNrsDuplicates(entryId, box))
  );
}
