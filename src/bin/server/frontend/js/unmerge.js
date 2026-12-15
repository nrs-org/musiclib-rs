// @ts-check
import { S } from "./state.js";
import { api, catalogNo, del, friendlyType, postJson, setStatus } from "./api.js";
import { PLATFORM_COLOR } from "./consts.js";
import { entryLink, refreshAfterEdit } from "./entry-edit.js";
import { CATALOG_ORDER, CODE_SOURCES, LINK_SOURCES, SOURCE_LABEL, hostOf, shortSourceId } from "./entry-sources.js";
import { strokeCrosses, svgEl, truncateLabel } from "./graph.js";
import { el } from "./util.js";

// ---------- splitting an entry's sources apart (see `unmerge.rs`) ----------
//
// An entry's own sources and the links that merged them (with what stated
// each), so the ones that belong to something else can be split off. A
// split is stored as a barrier: the two sides stay apart from then on,
// re-imports included, until it's undone from the list below.
export function mountUnmerge(host, entry) {
  const entryId = entry.entry_id;
  const panel = el("div", { className: "merge-picker mt-2.5 border border-base-300 bg-base-200 p-2.5", hidden: true });
  const toggle = el("button", {
    className: "btn btn-sm",
    type: "button",
    text: "Unmerge…",
    onclick: () => {
      panel.hidden = !panel.hidden;
      if (!panel.hidden) loadUnmerge(panel, entryId);
    },
  });
  host.replaceChildren(toggle, panel);
}

export async function loadUnmerge(panel, entryId) {
  panel.replaceChildren(el("p", { className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0", text: "Loading…" }));
  let data;
  try {
    data = await api(`/api/entries/${entryId}/identity`);
  } catch (err) {
    panel.replaceChildren(el("p", { className: "merge-picker-error text-error text-[12px] mt-2 mr-0 mb-0 ml-0", text: err.message }));
    return;
  }
  panel.replaceChildren();
  const key = (p) => `${p.source}\u0000${p.identifier}`;
  const names = new Map(data.pairs.map((p) => [key(p), p.name]));
  // The same tag `fillSources` gives a stamp: an ISRC in full, a link's host.
  const tagOf = (p) =>
    CODE_SOURCES.includes(p.source)
      ? p.identifier
      : LINK_SOURCES.includes(p.source)
        ? hostOf(p.identifier)
        : shortSourceId(p.identifier);
  const pairLabel = (p) => {
    const source = SOURCE_LABEL[p.source] || friendlyType(p.source);
    const name = names.get(key(p));
    return name ? `${source} “${name}”` : `${source} ${tagOf(p)}`;
  };
  const errorEl = el("p", { className: "merge-picker-error text-error text-[12px] mt-2 mr-0 mb-0 ml-0", hidden: true });

  if (data.pairs.length < 2) {
    panel.appendChild(el("p", { className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0", text: "Only one source here; nothing to split off." }));
  } else {
    panel.appendChild(
      el("p", {
        className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0",
        text: "Cut the lines that shouldn't be there: click one, or drag across several. Each part left becomes its own entry and stays apart, re-imports included.",
      })
    );
    if (!data.links_complete) {
      panel.appendChild(
        el("p", {
          className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0",
          text: "This library's links aren't all recorded yet, so a split re-fetches these sources and may take a while.",
        })
      );
    }
    panel.appendChild(
      identityGraph(data, {
        key,
        pairLabel,
        tagOf,
        onSplit: async (groups) => {
          errorEl.hidden = true;
          try {
            const res = await postJson(`/api/entries/${entryId}/split`, { groups });
            const others = res.entry_ids.filter((id) => id != null && id !== entryId);
            setStatus(`Split into ${res.entry_ids.length} entries: ${others.map(catalogNo).join(", ")} split off`);
            await refreshAfterEdit(entryId);
            await loadUnmerge(panel, entryId);
          } catch (err) {
            errorEl.textContent = err.message;
            errorEl.hidden = false;
            throw err;
          }
        },
      })
    );
  }

  if (data.barriers.length) {
    panel.appendChild(el("p", { className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0", text: "Kept apart" }));
    for (const b of data.barriers) {
      const others = [
        ...new Set(
          b.anchors.flatMap((a) => a.pairs.map((p) => p.entry_id)).filter((id) => id != null && id !== entryId)
        ),
      ];
      const origin = b.origin === "ui"
        ? `split ${new Date(b.created_at * 1000).toLocaleDateString()}`
        : b.origin.replace(/^yaml:/, "from ");
      const undo = el("button", { className: "btn btn-sm", type: "button", text: "Undo" });
      undo.onclick = async () => {
        undo.disabled = true;
        errorEl.hidden = true;
        try {
          await del(`/api/barriers/${b.id}`);
          setStatus(`Removed “${b.name}”; whatever links still join them is merged back`);
          await refreshAfterEdit(entryId);
          await loadUnmerge(panel, entryId);
        } catch (err) {
          errorEl.textContent = err.message;
          errorEl.hidden = false;
          undo.disabled = false;
        }
      };
      panel.appendChild(
        el("div", { className: "unmerge-barrier flex flex-wrap gap-y-1 gap-x-2.5 items-baseline py-[5px] px-0 border-t border-t-base-300 text-[12px]" }, [
          el("span", { className: "unmerge-barrier-name [overflow-wrap:anywhere]", text: b.name }),
          el("span", { className: "unmerge-flag font-sans text-[11px] text-base-content/48", text: origin }),
          ...others.map((id) => entryLink(id, catalogNo(id))),
          undo,
        ])
      );
    }
  }
  panel.appendChild(errorEl);
}

// The entry's sources as a graph: a node per source, a line per recorded
// identity link. Cutting lines (click one, or drag a stroke across
// several; click a cut line to restore it) breaks the graph into parts,
// each tinted, and Split stores one barrier with an anchor per part. A
// part of nothing but bare web links isn't pinned anywhere: it follows
// whatever links it has left. Wheel zooms, the middle button pans,
// nodes drag.
export const UNMERGE_W = 640;

export const UNMERGE_H = 380;

export const UNMERGE_GROUP_COLORS = [
  "var(--verdigris)",
  "var(--type-artist)",
  "var(--brass)",
  "var(--type-track)",
  "var(--type-release-group)",
  "var(--type-release)",
  "var(--danger)",
];

export function unmergeNodeColor(source) {
  if (PLATFORM_COLOR[source]) return PLATFORM_COLOR[source];
  if (CATALOG_ORDER.includes(source)) return "var(--brass-ink)";
  if (CODE_SOURCES.includes(source)) return "var(--type-track)";
  if (LINK_SOURCES.includes(source)) return "var(--ink-faint)";
  return "var(--verdigris)";
}

export function identityGraph(data, { key, pairLabel, tagOf, onSplit }) {
  const nodes = data.pairs.map((p) => ({ id: key(p), pair: p, bare: LINK_SOURCES.includes(p.source) }));
  const byId = new Map(nodes.map((n) => [n.id, n]));
  const links = data.links
    .filter((l) => byId.has(key(l.a)) && byId.has(key(l.b)))
    .map((l) => ({ source: key(l.a), target: key(l.b), link: l, cut: false }));
  const nameOf = (n) => n.pair.name || tagOf(n.pair);

  // The parts the uncut lines leave: the one keeping the entry's id (and
  // so its plays and playlist spots) first, then biggest first. `loose`
  // marks a part of only bare links.
  function parts() {
    const parent = new Map(nodes.map((n) => [n.id, n.id]));
    const find = (x) => {
      while (parent.get(x) !== x) x = parent.get(x);
      return x;
    };
    for (const l of links) {
      if (!l.cut) parent.set(find(l.source.id), find(l.target.id));
    }
    const byRoot = new Map();
    for (const n of nodes) {
      const root = find(n.id);
      if (!byRoot.has(root)) byRoot.set(root, []);
      byRoot.get(root).push(n);
    }
    const rank = (n) => (n.bare ? 2 : 0) + (n.pair.fetched ? 0 : 1);
    return [...byRoot.values()]
      .map((members) => ({
        members: members.sort((x, y) => rank(x) - rank(y)),
        loose: members.every((n) => n.bare),
      }))
      .sort(
        (x, y) =>
          x.loose - y.loose ||
          y.members.includes(keeper) - x.members.includes(keeper) ||
          y.members.length - x.members.length
      );
  }

  const wrap = el("div", { className: "unmerge-graph h-[380px] border border-base-300 bg-base-100 mb-2 [touch-action:none] cursor-crosshair" });
  const svg = svgEl("svg", { class: "graph-svg", viewBox: `0 0 ${UNMERGE_W} ${UNMERGE_H}` });
  const viewport = svgEl("g");
  const hullLayer = svgEl("g");
  const edgeLayer = svgEl("g");
  const nodeLayer = svgEl("g", { class: "nodes" });
  const labelLayer = svgEl("g");
  const cutPath = svgEl("polyline", { class: "cut-path" });
  viewport.append(hullLayer, edgeLayer, nodeLayer, labelLayer, cutPath);
  svg.appendChild(viewport);
  wrap.appendChild(svg);
  const info = el("p", { className: "merge-picker-hint unmerge-info min-h-[1.5em] [overflow-wrap:anywhere] text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0" });
  const partsEl = el("ul", { className: "unmerge-parts list-none mt-0 mr-0 mb-2.5 ml-0 p-0 text-[13px] [&_li]:flex [&_li]:flex-wrap [&_li]:gap-y-1 [&_li]:gap-x-2 [&_li]:items-baseline [&_li]:py-[3px] [&_li]:px-0" });
  const submit = el("button", { className: "btn btn-sm", type: "button", text: "Split" });
  const reset = el("button", { className: "btn btn-sm", type: "button", text: "Restore all lines" });
  const box = el("div", {}, [
    wrap,
    info,
    partsEl,
    el("div", { className: "unmerge-actions flex gap-2" }, [submit, reset]),
  ]);

  let selected = null;
  let keeper = null;
  let pressedAt = null;
  let current = [];
  let baseline = 0;
  const partOf = new Map();

  const sim = d3
    .forceSimulation(nodes)
    .force(
      "link",
      d3
        .forceLink(links)
        .id((n) => n.id)
        .distance((l) => (l.source.bare || l.target.bare ? 34 : 60))
    )
    .force("charge", d3.forceManyBody().strength(-110).distanceMax(260))
    .force("x", d3.forceX(UNMERGE_W / 2).strength(0.05))
    .force("y", d3.forceY(UNMERGE_H / 2).strength(0.05))
    .force("collide", d3.forceCollide(12))
    .stop();
  sim.tick(300);
  sim.on("tick", render);

  const zoom = d3
    .zoom()
    .scaleExtent([0.2, 4])
    .filter((event) => event.type === "wheel" || event.button === 1)
    .on("zoom", (event) => viewport.setAttribute("transform", event.transform.toString()));
  d3.select(svg).call(zoom).on("dblclick.zoom", null);
  svg.addEventListener("mousedown", (event) => event.button === 1 && event.preventDefault(), true);
  function fit() {
    const xs = nodes.map((n) => n.x);
    const ys = nodes.map((n) => n.y);
    const pad = 40;
    const [x0, x1, y0, y1] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)];
    const k = Math.min(1, (UNMERGE_W - 2 * pad) / Math.max(1, x1 - x0), (UNMERGE_H - 2 * pad) / Math.max(1, y1 - y0));
    const t = d3.zoomIdentity
      .translate(UNMERGE_W / 2 - (k * (x0 + x1)) / 2, UNMERGE_H / 2 - (k * (y0 + y1)) / 2)
      .scale(k);
    d3.select(svg).call(zoom.transform, t);
  }

  const edgeSel = d3
    .select(edgeLayer)
    .selectAll("g")
    .data(links)
    .join("g")
    .attr("class", "unmerge-edge")
    .on("click", (event, l) => {
      l.cut = !l.cut;
      regroup();
    })
    .on("mouseenter", (event, l) => showLink(l))
    .on("mouseleave", () => showSelected());
  edgeSel.append("line").attr("class", "edge");
  edgeSel.append("line").attr("class", "edge-hit");

  const nodeSel = d3
    .select(nodeLayer)
    .selectAll("g")
    .data(nodes)
    .join("g")
    .attr("class", (n) => `node${n.pair.fetched ? "" : " only-linked"}`)
    .on("mouseenter", (event, n) => showNode(n))
    .on("mouseleave", () => showSelected())
    .call(
      d3
        .drag()
        .filter((event) => event.button === 0)
        .on("start", (event, n) => {
          if (!event.active) sim.alphaTarget(0.2).restart();
          pressedAt = [event.x, event.y];
          n.fx = n.x;
          n.fy = n.y;
        })
        .on("drag", (event, n) => {
          n.fx = event.x;
          n.fy = event.y;
        })
        .on("end", (event, n) => {
          if (!event.active) sim.alphaTarget(0);
          n.fx = null;
          n.fy = null;
          // A press that didn't move is a click: select the node.
          if (Math.hypot(event.x - pressedAt[0], event.y - pressedAt[1]) < 3) select(n);
        })
    );
  nodeSel
    .append("circle")
    .attr("r", (n) => (n.bare ? 4.5 : 8))
    .style("--node-color", (n) => unmergeNodeColor(n.pair.source));
  nodeSel.append("title").text((n) => `${pairLabel(n.pair)}\n${n.pair.identifier}`);
  const labelSel = d3
    .select(labelLayer)
    .selectAll("text")
    .data(nodes.filter((n) => !n.bare))
    .join("text")
    .attr("class", "node-label")
    .attr("dy", -12)
    .attr("text-anchor", "middle")
    .text((n) => truncateLabel(nameOf(n), 24));

  function render() {
    edgeSel
      .selectAll("line")
      .attr("x1", (l) => l.source.x)
      .attr("y1", (l) => l.source.y)
      .attr("x2", (l) => l.target.x)
      .attr("y2", (l) => l.target.y);
    nodeSel.attr("transform", (n) => `translate(${n.x},${n.y})`);
    labelSel.attr("x", (n) => n.x).attr("y", (n) => n.y);
    const hulls = current
      .map((part, i) => ({ i, points: part.members.map((n) => [n.x, n.y]) }))
      .filter((h, i) => !current[i].loose && current.length > 1);
    d3.select(hullLayer)
      .selectAll("path")
      .data(hulls)
      .join("path")
      .attr("class", "unmerge-hull")
      .style("--group-color", (h) => UNMERGE_GROUP_COLORS[h.i % UNMERGE_GROUP_COLORS.length])
      .attr("d", (h) => {
        const ring = (h.points.length > 2 && d3.polygonHull(h.points)) || h.points;
        return `M${ring.map((point) => point.join(",")).join("L")}Z`;
      });
  }

  function regroup() {
    current = parts();
    partOf.clear();
    current.forEach((part, i) => part.members.forEach((n) => partOf.set(n, i)));
    edgeSel.classed("cut", (l) => l.cut);
    const groups = current.filter((part) => !part.loose);
    const splitting = groups.length >= 2 && groups.length > baseline;
    submit.disabled = !splitting;
    submit.textContent = splitting ? `Split into ${groups.length} entries` : "Split";
    reset.disabled = !links.some((l) => l.cut);
    partsEl.replaceChildren(
      ...(current.length > 1
        ? current.map((part, i) => {
            const named = part.members.find((n) => n.pair.name) || part.members[0];
            const n = part.members.length;
            const swatch = el("span", { className: "unmerge-swatch flex-none w-2.5 h-2.5 border border-base-content/48 rounded-[50%]" });
            swatch.style.background = part.loose ? "transparent" : UNMERGE_GROUP_COLORS[i % UNMERGE_GROUP_COLORS.length];
            const keep =
              part.loose || i === 0
                ? null
                : el("button", {
                    className: "btn btn-sm unmerge-keep [.unmerge-parts_&]:py-px [.unmerge-parts_&]:px-1.5 [.unmerge-parts_&]:text-[11px]",
                    type: "button",
                    text: "keep the entry here",
                    onclick: () => {
                      keeper = part.members[0];
                      regroup();
                    },
                  });
            return el("li", {}, [
              swatch,
              el("span", { text: part.loose ? `${n} bare link${n === 1 ? "" : "s"}` : nameOf(named) }),
              el("span", {
                className: "unmerge-flag font-sans text-[11px] text-base-content/48",
                text: part.loose
                  ? "not pinned; follows its other links"
                  : `${n} source${n === 1 ? "" : "s"}${i === 0 ? " · keeps this entry" : ""}`,
              }),
              keep,
            ]);
          })
        : [])
    );
    render();
    showSelected();
  }

  function statedBy(l) {
    return l.link.stated_by
      .map((s) => `${pairLabel(s)}${s.via === "listing" ? " (listing)" : ""}`)
      .join(", ");
  }
  function showLink(l) {
    info.replaceChildren(
      `${pairLabel(l.source.pair)} ↔ ${pairLabel(l.target.pair)}, stated by ${statedBy(l)}${l.cut ? " (cut; click to restore)" : " (click to cut)"}`
    );
  }
  function showNode(n) {
    const own = links.filter((l) => l.source === n || l.target === n);
    info.replaceChildren(
      `${pairLabel(n.pair)}${n.pair.fetched ? "" : " (only linked)"}: ${own.length} line${own.length === 1 ? "" : "s"}, ${own.filter((l) => l.cut).length} cut`
    );
  }
  // The selected node's actions: cut every line it stated (what a bad
  // source like a band page listing its members' links needs), or every
  // line touching it.
  function showSelected() {
    nodeSel.classed("selected", (n) => n === selected);
    if (!selected) {
      info.replaceChildren(
        links.length
          ? "Hover a line to see what stated it. Click a source for more."
          : "No recorded links join these sources."
      );
      return;
    }
    const n = selected;
    const own = links.filter((l) => l.source === n || l.target === n);
    const stated = links.filter((l) => l.link.stated_by.some((s) => key(s) === n.id));
    const action = (text, lines, cut) =>
      lines.length && lines.some((l) => l.cut !== cut)
        ? el("button", {
            className: "btn btn-sm",
            type: "button",
            text,
            onclick: () => {
              for (const l of lines) l.cut = cut;
              regroup();
            },
          })
        : null;
    const href = n.pair.identifier.startsWith("http") ? n.pair.identifier : null;
    info.replaceChildren(
      el("span", { className: "unmerge-selected flex flex-wrap gap-y-1.5 gap-x-2.5 items-baseline" }, [
        href
          ? el("a", { href, target: "_blank", rel: "noopener noreferrer", text: pairLabel(n.pair) })
          : el("span", { text: pairLabel(n.pair) }),
        n.pair.fetched ? null : el("span", { className: "unmerge-flag font-sans text-[11px] text-base-content/48", text: "only linked" }),
        action(`Cut the ${stated.length} line${stated.length === 1 ? "" : "s"} it stated`, stated, true),
        action(`Cut all ${own.length} of its lines`, own, true),
        action("Restore its lines", own, false),
      ])
    );
  }
  function select(n) {
    selected = selected === n ? null : n;
    showSelected();
  }

  // ---- drag a stroke across lines to cut them ----
  let cutting = null;
  function drawCut() {
    cutPath.setAttribute("points", (cutting || []).map((p) => p.join(",")).join(" "));
    cutPath.classList.toggle("visible", Boolean(cutting));
  }
  svg.addEventListener("pointerdown", (event) => {
    if (event.button !== 0 || event.target.closest(".node, .unmerge-edge")) return;
    cutting = [d3.pointer(event, viewport)];
    svg.setPointerCapture(event.pointerId);
    drawCut();
  });
  svg.addEventListener("pointermove", (event) => {
    if (!cutting) return;
    cutting.push(d3.pointer(event, viewport));
    drawCut();
  });
  svg.addEventListener("pointerup", () => {
    if (!cutting) return;
    const stroke = cutting;
    cutting = null;
    drawCut();
    if (stroke.length < 2) {
      // A click on the background clears the selection.
      if (selected) select(selected);
      return;
    }
    const crossed = links.filter((l) => strokeCrosses(stroke, l));
    for (const l of crossed) l.cut = true;
    if (crossed.length) regroup();
  });

  reset.onclick = () => {
    for (const l of links) l.cut = false;
    regroup();
  };
  submit.onclick = async () => {
    submit.disabled = true;
    const groups = current
      .filter((part) => !part.loose)
      .map((part) => part.members.map((n) => ({ source: n.pair.source, identifier: n.pair.identifier })));
    try {
      await onSplit(groups);
    } catch {
      regroup();
    }
  };

  baseline = parts().filter((part) => !part.loose).length;
  regroup();
  // Fit once the panel is in the page; the viewBox keeps it fitted as
  // the panel resizes.
  requestAnimationFrame(fit);
  return box;
}

// Who can see a YouTube source, as the server decides what it may share
// (the player's Discord status): the user's call, else YouTube's. Only
// "public" is shared; every other provider's sources always are.
// Clicking flips it between public and private; flipping back to what
// YouTube says drops the user's call.
export function privacyChip(row) {
  const byProvider = row.provider;
  const effective = row.manual || byProvider;
  const shared = effective === "public";
  const said = byProvider ? `YouTube says ${byProvider}` : "Privacy unknown";
  const lines = [
    shared ? "Shared (Discord status)" : "Not shared (Discord status)",
    row.manual ? `Set by you; ${said.charAt(0).toLowerCase()}${said.slice(1)}` : said,
    `Click to mark ${shared ? "private" : "public"}`,
  ];
  const chip = el("button", {
    type: "button",
    className:
      "privacy-chip border border-base-300 bg-base-100 py-1 px-2 font-sans text-[11px] text-secondary cursor-pointer hover:text-base-content hover:border-base-content/68 [&.is-hidden]:text-error [&.is-unknown]:text-base-content/48 [&.is-manual]:border-primary" +
      (shared ? "" : effective ? " is-hidden" : " is-unknown") +
      (row.manual ? " is-manual" : ""),
    text: effective || "unknown",
    title: lines.join("\n"),
    "aria-label": `${effective || "unknown"} — click to mark ${shared ? "private" : "public"}`,
  });
  chip.onclick = () => {
    const want = shared ? "private" : "public";
    const providerShared = byProvider === "public";
    // Back to the provider's word when it already agrees.
    const manual = byProvider && (want === "public") === providerShared ? null : want;
    const before = row.manual;
    row.manual = manual;
    const next = privacyChip(row);
    chip.replaceWith(next);
    next.focus();
    postJson("/api/source-privacy", { source: row.source, identifier: row.identifier, privacy: manual }).catch((err) => {
      row.manual = before;
      next.replaceWith(privacyChip(row));
      setStatus(err.message);
    });
  };
  return chip;
}

export function sourceStamp(s, tag, via) {
  const href = s.identifier.startsWith("http") ? s.identifier : null;
  const dot = el("span", { className: "dot [.rail-foot-label_&]:w-1.5 [.rail-foot-label_&]:h-1.5 [.rail-foot-label_&]:rounded-[50%] [.rail-foot-label_&]:bg-base-content/48 [.rail-foot-label_&]:flex-none [.rail-foot-label_&.on]:bg-secondary [.stamp_&]:w-[7px] [.stamp_&]:h-[7px] [.stamp_&]:rounded-[50%] [.stamp_&]:bg-base-content/48 [.stamp_&]:flex-none [.edition-dots_&]:w-[7px] [.edition-dots_&]:h-[7px] [.edition-dots_&]:rounded-[50%]" });
  dot.style.background = PLATFORM_COLOR[s.source] || "var(--verdigris)";
  const name = LINK_SOURCES.includes(s.source) ? null : SOURCE_LABEL[s.source] || friendlyType(s.source);
  const children = [
    dot,
    name ? el("span", { text: name }) : null,
    tag ? el("span", { className: "badge badge-sm badge-ghost stamp-tag", text: tag }) : null,
  ];
  const gone = s.gone_at != null ? `\ndeleted upstream (seen ${new Date(s.gone_at * 1000).toLocaleDateString()})` : "";
  const title = s.identifier + (via != null ? `\nvia ${catalogNo(via)}` : "") + gone;
  const className = "stamp" + (via != null ? " is-via" : "") + (gone ? " is-gone" : "");
  if (href) {
    return el("a", { className, href, target: "_blank", rel: "noopener noreferrer", title }, children);
  }
  return el("span", { className, title }, children);
}
