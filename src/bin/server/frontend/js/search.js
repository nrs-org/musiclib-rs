// @ts-check
import { S } from "./state.js";
import { api, friendlyType, setStatus } from "./api.js";
import { artBox } from "./art.js";
import { TYPE_LABEL, TYPE_ORDER } from "./consts.js";
import { resultsEl, searchEl } from "./dom.js";
import { editionKind } from "./editions.js";
import { viewEntry } from "./entry-view.js";
import { viewGraph } from "./graph.js";
import { Player } from "./player.js";
import { el } from "./util.js";

// The rail collapses to a strip; remembered per browser.
export const appEl = document.querySelector(".app");

export const railToggle = document.getElementById("rail-toggle");

export const RAIL_COLLAPSED_KEY = "rail_collapsed";

export function setRailCollapsed(collapsed) {
  appEl.classList.toggle("rail-collapsed", collapsed);
  railToggle.setAttribute("aria-expanded", String(!collapsed));
  const label = collapsed ? "Expand sidebar" : "Collapse sidebar";
  railToggle.title = label;
  railToggle.setAttribute("aria-label", label);
  try { localStorage.setItem(RAIL_COLLAPSED_KEY, collapsed ? "1" : "0"); } catch {}
  // Moves `#player-stage-mount` without a window resize.
  Player.syncStagePosition();
}

// A link/unlink edit can change which entries a live query matches (a
// newly-hidden duplicate, a newly-restored one) — re-run the visible
// search so the results list doesn't go stale next to a graph that just
// updated.
export function refreshSearchIfActive() {
  if (searchEl.value.trim()) runSearch();
}

export async function runSearch() {
  const q = searchEl.value.trim();
  const token = ++S.searchToken;
  resultsEl.innerHTML = "";
  if (!q) {
    setStatus("");
    return;
  }
  setStatus("Searching…");
  let data;
  try {
    data = await api(`/api/library/search?q=${encodeURIComponent(q)}`);
  } catch (err) {
    if (token !== S.searchToken) return;
    setStatus(`Couldn't search: ${err.message}`);
    return;
  }
  if (token !== S.searchToken) return;

  if (!data.results.length) {
    setStatus(`No matches for "${q}".`);
    return;
  }
  setStatus("");
  const groups = new Map();
  for (const r of data.results) {
    const key = r.entry_type || "unknown";
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(r);
  }
  const orderedKeys = [
    ...TYPE_ORDER.filter((k) => groups.has(k)),
    ...[...groups.keys()].filter((k) => !TYPE_ORDER.includes(k)),
  ];
  for (const key of orderedKeys) {
    resultsEl.appendChild(
      el("li", { className: "result-group-label", role: "presentation" }, [
        el("span", { text: TYPE_LABEL[key] || friendlyType(key) }),
      ])
    );
    for (const r of groups.get(key)) {
      // The row shows its group's default edition; when another edition's
      // name is what matched (`matched_edition`), name it under the title
      // and show that edition's cover and open it instead.
      const matched = r.matched_edition != null && (r.editions || []).find((ed) => ed.entry_id === r.matched_edition);
      const targetId = matched ? matched.entry_id : r.entry_id;
      resultsEl.appendChild(
        el(
          "li",
          {
            // Draggable so a graph view open elsewhere can pick this
            // entry up and drop it in as a node (see graph drop handler).
            draggable: "true",
            ondragstart: (e) => {
              e.dataTransfer.setData("text/plain", String(targetId));
              e.dataTransfer.effectAllowed = "copy";
            },
          },
          [
            el(
              "button",
              {
                className: "result",
                role: "option",
                type: "button",
                "data-entry-id": String(targetId),
                "aria-selected":
                  String(targetId) === String(S.currentMode === "graph" ? S.graphActiveId : S.activeId),
                // In Graph mode, a result re-anchors the open graph in
                // place instead of navigating away to Library mode — the
                // graph stays the thing on screen, just pointed at a
                // different entry.
                onclick: () => (S.currentMode === "graph" ? viewGraph(targetId) : viewEntry(targetId)),
              },
              [
                artBox(targetId, "result-thumb", r.title),
                el("span", { className: "result-text" }, [
                  el("span", { className: "result-title", text: r.title || "(untitled)" }),
                  matched ? el("span", { className: "result-edition", text: matchedEditionLabel(matched, r.title) }) : null,
                ]),
              ]
            ),
          ]
        )
      );
    }
  }
}

// "Arrangement · Truths, Ironies, The Secret Lyrics": the subtitle of a
// search result whose match was edition `ed` of the row titled `rowTitle`.
// The title is left out when it only repeats the row's.
export function matchedEditionLabel(ed, rowTitle) {
  const kind = friendlyType(editionKind(ed));
  const label = kind.charAt(0).toUpperCase() + kind.slice(1);
  const title = (ed.title || "").trim();
  return title && title.toLowerCase() !== (rowTitle || "").trim().toLowerCase() ? `${label} · ${title}` : label;
}
