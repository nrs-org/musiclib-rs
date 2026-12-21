// @ts-check
import { api, del, patchJson, postJson } from "./api.js";
import { viewEntry } from "./entry-view.js";
import { Jobs } from "./jobs.js";
import { rowMenuButton } from "./row-menu.js";
import { el } from "./util.js";

// The Roots tab of the Add page: the URLs the library update walks
// (docs/plan-update-roots.md). A table with search and tag filtering, bulk
// tagging, per-root actions in a menu, and a dialog for tags and tag
// implications. Import's form and preview stay in ingest.js, which hands this
// module its preset catalog and its preview through `init`.
export const Roots = (() => {
  const host = document.getElementById("view-roots");
  const importPanel = document.getElementById("add-import-panel");
  const countBadge = document.getElementById("add-roots-count");

  /** @type {{ presets: () => any[], preview: (root: any) => void } | null} */
  let deps = null;

  /** @type {any[]} */
  let roots = [];
  /** @type {{ tag: string, implies: string }[]} */
  let implications = [];
  let error = null;
  let loaded = false;

  let tab = "import";
  let query = "";
  let tagQuery = "";
  /** @type {Set<string>} A root needs all of these (own or implied). */
  const filter = new Set();
  /** @type {Set<number>} */
  const selected = new Set();
  let sort = { key: "added", dir: 1 };
  // Entry ids the library's search finds for `hitsFor` (names and aliases in
  // any script), so a root is found by what its entry is called anywhere.
  /** @type {Set<number> | null} */
  let entryHits = null;
  let hitsFor = "";
  let hitsTimer = 0;
  const PAGE = 50;
  let shown = PAGE;

  const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;
  // A root is named by its library entry (the title once imported), else its URL.
  const rootName = (r) => r.title || r.url;
  const effectiveTags = (r) => [...(r.tags || []), ...(r.implied_tags || [])];
  // Enter that confirms an IME candidate must not also act as Enter.
  const composingKey = (e) => e.isComposing || e.keyCode === 229;
  // The roots search is mid-composition: re-rendering would end it, so
  // renders wait for it to finish.
  let imeActive = false;

  // ---------- data ----------

  async function reload() {
    try {
      const data = await api("/api/roots");
      roots = data.roots || [];
      implications = data.implications || [];
      error = null;
    } catch (e) {
      error = e.message;
    }
    loaded = true;
    for (const id of selected) if (!roots.some((r) => r.id === id)) selected.delete(id);
    for (const t of filter) if (!roots.some((r) => effectiveTags(r).includes(t))) filter.delete(t);
    render();
    manageRefresh?.();
  }

  /** Runs `fn`, shows its error on the page, and reloads. */
  async function act(fn) {
    try {
      await fn();
      error = null;
    } catch (e) {
      error = e.message;
    }
    await reload();
  }

  /** Looks the search text up in the library, then re-renders with the hits. */
  function searchEntries() {
    clearTimeout(hitsTimer);
    const q = query.trim();
    if (!q) {
      entryHits = null;
      hitsFor = "";
      return;
    }
    hitsTimer = window.setTimeout(async () => {
      try {
        const data = await api(`/api/library/search?q=${encodeURIComponent(q)}`);
        if (q !== query.trim()) return;
        entryHits = new Set((data.results || []).flatMap((r) => [r.entry_id, ...(r.editions || []).map((e) => e.entry_id)]));
        hitsFor = q;
      } catch {
        entryHits = null;
      }
      render();
    }, 250);
  }

  async function startUpdate(list) {
    await act(() => postJson("/api/update", list ? { root_ids: list.map((r) => r.id) } : {}));
  }

  /** Patches roots a few at a time. */
  async function patchMany(list, change) {
    for (let i = 0; i < list.length; i += 8) {
      await Promise.all(list.slice(i, i + 8).map((r) => patchJson(`/api/roots/${r.id}`, change(r))));
    }
  }

  // ---------- tags ----------

  // A tag's color from its text: the namespace sets the hue (fixed for the
  // known ones, else hashed), the whole tag nudges it up to ±20° so siblings
  // differ; a plain tag's hue is its hash. daisyUI's soft badge colors from
  // `--badge-color`, which is set per theme here.
  const NS_HUE = { scene: 250, franchise: 335, project: 25, affiliation: 150, type: 85, role: 200 };
  function hash(text) {
    let h = 2166136261;
    for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 16777619);
    return h >>> 0;
  }
  function tagHue(tag) {
    const i = tag.indexOf(":");
    if (i < 0) return hash(tag) % 360;
    const ns = tag.slice(0, i);
    return ((NS_HUE[ns] ?? hash(ns) % 360) + (hash(tag) % 41) - 20 + 360) % 360;
  }
  const tagColor = (tag) => `--badge-color:light-dark(oklch(0.48 0.15 ${tagHue(tag)}),oklch(0.8 0.12 ${tagHue(tag)}))`;

  /**
   * A tag badge. With `onclick` it is a button; `onremove` adds a ×.
   * `implied`: dashed, the root has it through an implication.
   */
  function tagBadge(tag, { onclick, onremove, implied = false, title } = {}) {
    const node = el(onclick ? "button" : "span", {
      className: `badge badge-sm ${implied ? "badge-dash" : "badge-soft"} ${onclick ? "cursor-pointer" : ""}`,
      style: tagColor(tag),
      type: onclick ? "button" : null,
      title: title ?? (implied ? `${tag} (implied by another tag)` : tag),
      text: tag,
      onclick,
    });
    if (onremove) {
      node.appendChild(
        el("button", {
          className: "cursor-pointer opacity-60 hover:opacity-100",
          type: "button",
          "aria-label": `Remove ${tag}`,
          text: "×",
          onclick: (e) => {
            e.stopPropagation();
            onremove();
          },
        })
      );
    }
    return node;
  }

  /** Every tag in `list` (own, or with implied) with its root count. */
  function tagCounts(list, withImplied = true) {
    const counts = new Map();
    for (const r of list) for (const t of withImplied ? effectiveTags(r) : r.tags || []) counts.set(t, (counts.get(t) || 0) + 1);
    return [...counts].sort(([a], [b]) => a.localeCompare(b));
  }

  /** How well `tag` matches `q`, lower is better; null for no match. */
  function tagMatch(tag, q) {
    const t = tag.toLowerCase();
    if (t.startsWith(q)) return 0;
    if (t.slice(t.indexOf(":") + 1).startsWith(q)) return 1;
    return t.includes(q) ? 2 : null;
  }

  /**
   * A search box over tags with daisyUI's dropdown + menu: type to see the
   * matching tags (most-used first among equals); Enter or a click picks.
   * @param {{ id: string, placeholder: string, exclude?: Set<string>, onpick: (tag: string) => void }} opts
   */
  function tagPicker({ id, placeholder, exclude = new Set(), onpick }) {
    const counts = tagCounts(roots);
    let index = 0;
    /** @type {[string, number][]} */
    let matches = [];
    const menu = el("ul", { className: "dropdown-content menu menu-sm bg-base-100 border border-base-300 shadow-lg w-72 max-h-72 overflow-y-auto flex-nowrap z-30 mt-1" });
    const refresh = () => {
      const q = tagQuery.trim().toLowerCase();
      matches = counts
        .filter(([tag]) => !exclude.has(tag))
        .map(([tag, n]) => /** @type {[string, number, number | null]} */ ([tag, n, q ? tagMatch(tag, q) : 0]))
        .filter(([, , score]) => score !== null)
        .sort((a, b) => /** @type {number} */ (a[2]) - /** @type {number} */ (b[2]) || b[1] - a[1] || a[0].localeCompare(b[0]))
        .slice(0, 12)
        .map(([tag, n]) => [tag, n]);
      index = Math.min(index, Math.max(0, matches.length - 1));
      menu.replaceChildren(
        ...(matches.length
          ? matches.map(([tag, n], i) =>
              el("li", {}, [
                el(
                  "button",
                  {
                    type: "button",
                    className: `flex justify-between gap-3 ${i === index ? "menu-active" : ""}`,
                    onmousedown: (e) => {
                      e.preventDefault();
                      tagQuery = "";
                      onpick(tag);
                    },
                  },
                  [tagBadge(tag), el("span", { className: "text-xs opacity-60", text: plural(n, "root") })]
                ),
              ])
            )
          : [el("li", { className: "menu-disabled" }, [el("span", { text: "No matching tags" })])])
      );
    };
    const input = el("input", {
      id,
      className: "w-48",
      type: "text",
      placeholder,
      autocomplete: "off",
      "aria-label": placeholder,
      value: tagQuery,
      "data-bare": "",
      oninput: (e) => {
        tagQuery = e.target.value;
        index = 0;
        refresh();
      },
      onkeydown: (e) => {
        if (composingKey(e)) return;
        if (e.key === "ArrowDown" || e.key === "ArrowUp") {
          e.preventDefault();
          index = (index + (e.key === "ArrowDown" ? 1 : -1) + matches.length) % Math.max(1, matches.length);
          refresh();
        } else if (e.key === "Enter" && matches[index]) {
          e.preventDefault();
          tagQuery = "";
          onpick(matches[index][0]);
        } else if (e.key === "Backspace" && !tagQuery && exclude.size && id === "roots-tag-q") {
          onpick([...exclude].pop() ?? "");
        }
      },
    });
    refresh();
    return el("div", { className: "dropdown" }, [
      el("label", { className: "input input-sm" }, [tagIcon(), input]),
      menu,
    ]);
  }

  /**
   * A multi-tag pill editor with autocomplete for every tag.
   * @param {{
   *   tags?: string[],
   *   onChange?: (tags: string[]) => void,
   *   placeholder?: string,
   *   ariaLabel?: string,
   *   title?: string,
   *   className?: string,
   *   allowCreate?: boolean,
   *   sourceRoots?: any[],
   *   onEnterEmpty?: () => void,
   * }} [opts]
   */
  function tagEditor({
    tags = [],
    onChange,
    placeholder = "Tags (optional), e.g. scene:vtuber, type:solo",
    ariaLabel = "Tags",
    title,
    className = "w-full",
    allowCreate = true,
    sourceRoots,
    onEnterEmpty,
  } = {}) {
    /** @type {string[]} */
    const value = [...new Set(tags.map((t) => t.trim()).filter(Boolean))];
    let index = 0;
    let navigated = false;
    let closed = false;
    /** @type {{ tag: string, count: number | null, create?: boolean }[]} */
    let options = [];

    const menu = el("ul", {
      className: "dropdown-content menu menu-sm bg-base-100 border border-base-300 shadow-lg w-full min-w-64 max-h-64 overflow-y-auto flex-nowrap z-30 mt-1",
    });

    const input = el("input", {
      type: "text",
      autocomplete: "off",
      "aria-label": ariaLabel,
      "data-bare": "",
    });

    const fieldBox = el(
      "div",
      {
        className: "input input-sm tag-editor-field w-full cursor-text",
        title,
        onmousedown: (e) => {
          if (e.target !== input) {
            e.preventDefault();
            input.focus();
          }
        },
      },
      [input]
    );

    const root = el("div", { className: `dropdown ${className}` }, [fieldBox, menu]);

    const emit = () => onChange?.([...value]);

    const setClosed = (next) => {
      closed = next;
      root.classList.toggle("dropdown-close", closed);
    };

    const addTag = (raw) => {
      const tag = raw.trim();
      if (!tag || value.includes(tag)) return false;
      if (!allowCreate) {
        const valid = new Set(tagCounts(sourceRoots ?? roots, false).map(([t]) => t));
        if (!valid.has(tag)) return false;
      }
      value.push(tag);
      renderPills();
      emit();
      return true;
    };

    const addMany = (text) => {
      let changed = false;
      for (const part of text.split(",")) {
        if (addTag(part)) changed = true;
      }
      return changed;
    };

    const removeTag = (tag) => {
      const i = value.indexOf(tag);
      if (i < 0) return;
      value.splice(i, 1);
      renderPills();
      emit();
      refresh();
    };

    const renderPills = () => {
      while (fieldBox.firstChild && fieldBox.firstChild !== input) {
        fieldBox.removeChild(fieldBox.firstChild);
      }
      for (const tag of value) {
        fieldBox.insertBefore(
          tagBadge(tag, {
            onremove: () => {
              removeTag(tag);
              input.focus();
            },
          }),
          input
        );
      }
      input.placeholder = value.length ? "Add tag…" : placeholder;
    };

    const pick = (opt) => {
      if (!opt) return;
      addTag(opt.tag);
      input.value = "";
      index = 0;
      navigated = false;
      refresh();
    };

    const refresh = () => {
      const raw = input.value.trim();
      const q = raw.toLowerCase();
      const counts = tagCounts(sourceRoots ?? roots, false);
      const selectedSet = new Set(value);
      /** @type {{ tag: string, count: number | null, create?: boolean }[]} */
      const matched = counts
        .filter(([tag]) => !selectedSet.has(tag))
        .map(([tag, n]) => /** @type {[string, number, number | null]} */ ([tag, n, q ? tagMatch(tag, q) : 0]))
        .filter(([, , score]) => score !== null)
        .sort((a, b) => /** @type {number} */ (a[2]) - /** @type {number} */ (b[2]) || b[1] - a[1] || a[0].localeCompare(b[0]))
        .slice(0, 12)
        .map(([tag, n]) => ({ tag, count: n }));

      const exactExists = counts.some(([t]) => t === raw) || selectedSet.has(raw);
      if (allowCreate && raw && !exactExists) {
        matched.push({ tag: raw, count: null, create: true });
      }
      options = matched;
      index = Math.min(index, Math.max(0, options.length - 1));

      if (!options.length && !raw) {
        menu.replaceChildren();
        setClosed(true);
        return;
      }

      menu.replaceChildren(
        ...(options.length
          ? options.map((opt, i) =>
              el("li", {}, [
                el(
                  "button",
                  {
                    type: "button",
                    className: `flex justify-between gap-3 ${i === index && (raw || navigated) ? "menu-active" : ""}`,
                    onmousedown: (e) => {
                      e.preventDefault();
                      pick(opt);
                    },
                  },
                  opt.create
                    ? [
                        el("span", { className: "flex items-center gap-1.5" }, [
                          el("span", { className: "text-xs opacity-60", text: "Create" }),
                          tagBadge(opt.tag),
                        ]),
                      ]
                    : [tagBadge(opt.tag), el("span", { className: "text-xs opacity-60", text: plural(opt.count ?? 0, "root") })]
                ),
              ])
            )
          : [el("li", { className: "menu-disabled" }, [el("span", { text: "No matching tags" })])])
      );

      if (!closed) {
        menu.querySelector(".menu-active")?.scrollIntoView({ block: "nearest" });
      }
    };

    const flush = () => {
      if (input.value.trim()) {
        addMany(input.value);
        input.value = "";
        index = 0;
        navigated = false;
        refresh();
      }
      return [...value];
    };

    input.addEventListener("focus", () => {
      navigated = false;
      setClosed(false);
      refresh();
    });

    input.addEventListener("blur", () => {
      flush();
      setClosed(false);
    });

    input.addEventListener("input", () => {
      if (input.value.includes(",")) {
        const parts = input.value.split(",");
        const rest = parts.pop() ?? "";
        for (const p of parts) addTag(p);
        input.value = rest.trimStart();
      }
      index = 0;
      navigated = false;
      setClosed(false);
      refresh();
    });

    input.addEventListener("keydown", (e) => {
      if (composingKey(e)) return;
      if (e.key === "ArrowDown" || e.key === "ArrowUp") {
        if (!options.length) return;
        e.preventDefault();
        if (closed) {
          setClosed(false);
          navigated = true;
          index = e.key === "ArrowDown" ? 0 : options.length - 1;
        } else if (!navigated && !input.value.trim()) {
          navigated = true;
          index = e.key === "ArrowDown" ? 0 : options.length - 1;
        } else {
          navigated = true;
          index = (index + (e.key === "ArrowDown" ? 1 : -1) + options.length) % options.length;
        }
        refresh();
      } else if (e.key === ",") {
        e.preventDefault();
        if (input.value.trim()) {
          addMany(input.value);
          input.value = "";
          index = 0;
          navigated = false;
          refresh();
        }
      } else if (e.key === "Enter") {
        const hasText = !!input.value.trim();
        if (!closed && options[index] && (hasText || navigated)) {
          e.preventDefault();
          pick(options[index]);
        } else if (hasText) {
          e.preventDefault();
          flush();
        } else if (onEnterEmpty) {
          e.preventDefault();
          onEnterEmpty();
        }
      } else if (e.key === "Backspace" && !input.value && value.length) {
        removeTag(value[value.length - 1]);
      } else if (e.key === "Escape" && !closed && options.length) {
        e.preventDefault();
        e.stopPropagation();
        setClosed(true);
      }
    });

    renderPills();
    refresh();
    return { el: root, input, getTags: () => [...value], flush };
  }

  const tagIcon = () => svg('<path d="M3 3h8l8 8-8 8-8-8z"/><circle cx="7.5" cy="7.5" r="1.2" fill="currentColor"/>');
  const searchIcon = () => svg('<circle cx="8.5" cy="8.5" r="5.5"/><path d="m13 13 4.5 4.5"/>');
  function svg(inner) {
    const span = document.createElement("span");
    span.className = "opacity-60 flex";
    span.innerHTML = `<svg width="14" height="14" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${inner}</svg>`;
    return span;
  }

  // ---------- dialogs ----------

  /**
   * A daisyUI modal. `body` is built into the box; `actions` are buttons
   * for its footer (a plain Close when none). Returns the dialog and a
   * function to close it.
   * @param {string} title
   * @param {Node[]} body
   * @param {Node[]} actions
   * @param {string} [width]
   */
  function modal(title, body, actions, width = "") {
    const box = el("div", { className: `modal-box ${width}` }, [
      el("h3", { className: "text-lg font-bold mb-3", text: title }),
      ...body,
      el("div", { className: "modal-action" }, actions),
    ]);
    const dialog = el("dialog", { className: "modal" }, [
      box,
      el("form", { method: "dialog", className: "modal-backdrop" }, [el("button", { text: "close", "aria-label": "Close" })]),
    ]);
    dialog.addEventListener("close", () => dialog.remove());
    document.body.appendChild(dialog);
    dialog.showModal();
    return { dialog, box, close: () => dialog.close() };
  }

  const closeBtn = (close, text = "Cancel") => el("button", { className: "btn btn-sm", type: "button", text, onclick: close });

  function field(label, control) {
    return el("fieldset", { className: "fieldset" }, [el("legend", { className: "fieldset-legend", text: label }), control]);
  }

  const presetKey = (o) => JSON.stringify({ file: o.file, entry_point: o.entry_point || "main" });
  function presetLabel(options) {
    const match = deps?.presets().find((p) => presetKey(p) === presetKey(options));
    if (match?.label) return match.label;
    return options.entry_point && options.entry_point !== "main" ? `${options.file}.yaml · ${options.entry_point}` : `${options.file}.yaml`;
  }

  function editRoot(root) {
    const presets = deps?.presets() ?? [];
    const options = presets.some((p) => presetKey(p) === presetKey(root.fetch_options)) ? presets : [...presets, root.fetch_options];
    const select = el(
      "select",
      { className: "w-full", "aria-label": "Fetch preset" },
      options.map((p) => el("option", { value: presetKey(p), text: p.label || presetLabel(p) }))
    );
    select.value = presetKey(root.fetch_options);
    const tags = tagEditor({
      tags: root.tags || [],
      placeholder: "scene:vtuber, type:solo",
      ariaLabel: "Tags",
    });
    const m = modal(
      "Edit root",
      [el("p", { className: "text-xs opacity-60 mb-2 break-all", text: root.url }), field("Fetch preset", select), field("Tags", tags.el)],
      [
        closeBtn(() => m.close()),
        el("button", {
          className: "btn btn-sm btn-primary",
          type: "button",
          text: "Save",
          onclick: () => {
            const chosen = options[select.selectedIndex];
            const nextTags = tags.flush();
            m.close();
            act(() =>
              patchJson(`/api/roots/${root.id}`, {
                fetch_options: { file: chosen.file, entry_point: chosen.entry_point || "main" },
                tags: nextTags,
              })
            );
          },
        }),
      ],
      "overflow-visible"
    );
  }

  function removeRoots(list) {
    const m = modal(
      list.length === 1 ? "Remove root?" : `Remove ${plural(list.length, "root")}?`,
      [
        el("p", { className: "text-sm", text: list.length === 1 ? rootName(list[0]) : list.slice(0, 5).map(rootName).join(", ") + (list.length > 5 ? "…" : "") }),
        el("p", { className: "text-sm opacity-70 mt-2", text: "This only stops updating it. What it imported stays in the library." }),
      ],
      [
        closeBtn(() => m.close()),
        el("button", {
          className: "btn btn-sm btn-error",
          type: "button",
          text: "Remove",
          onclick: () => {
            m.close();
            act(async () => {
              for (const r of list) await del(`/api/roots/${r.id}`);
              for (const r of list) selected.delete(r.id);
            });
          },
        }),
      ]
    );
  }

  /** Adds or removes tags on `list` using the pill editor. */
  function bulkTag(list, adding) {
    let submitBtn;
    const editor = tagEditor({
      placeholder: adding ? "Pick or type tags to add" : "Pick tags to remove",
      ariaLabel: adding ? "Tags to add" : "Tags to remove",
      allowCreate: adding,
      sourceRoots: adding ? undefined : list,
      onEnterEmpty: () => submitBtn?.click(),
    });
    submitBtn = el("button", {
      className: "btn btn-sm btn-primary",
      type: "button",
      text: adding ? "Add" : "Remove",
      onclick: () => {
        const tags = editor.flush();
        if (!tags.length) return m.close();
        m.close();
        act(() => patchMany(list, (r) => ({ tags: adding ? [...new Set([...(r.tags || []), ...tags])] : (r.tags || []).filter((t) => !tags.includes(t)) })));
      },
    });
    const m = modal(
      adding ? "Add tags" : "Remove tags",
      [el("p", { className: "text-sm opacity-70 mb-2", text: plural(list.length, "root") }), editor.el],
      [closeBtn(() => m.close()), submitBtn],
      "overflow-visible"
    );
    editor.input.focus();
  }

  // ---------- tag management ----------

  /** @type {(() => void) | null} */
  let manageRefresh = null;

  function manageTags() {
    let nameFilter = "";
    let section = "tags";
    /** @type {{ tag: string, value: string } | null} */
    let renaming = null;
    /** @type {string | null} */
    let armed = null;
    const impl = { tag: "", implies: "" };
    // The search box is made once: rebuilding it while typing would drop the
    // cursor. Only `content` is replaced.
    const filterInput = el("input", {
      type: "search",
      className: "w-full",
      "aria-label": "Search tags",
      oninput: (e) => {
        nameFilter = e.target.value;
        refresh();
      },
    });
    const content = el("div", {});
    const tabsEl = el("div", { className: "tabs tabs-border mb-2", role: "tablist" });
    const body = el("div", {}, [tabsEl, filterInput, content]);
    const m = modal("Tags", [body], [closeBtn(() => m.close(), "Done")], "max-w-xl");
    const refresh = () => {
      const counts = tagCounts(roots, false);
      const q = nameFilter.trim().toLowerCase();
      const rows = counts.filter(([t]) => !q || t.toLowerCase().includes(q));
      filterInput.placeholder = `Search ${plural(counts.length, "tag")}`;
      const tagRow = ([tag, n]) => {
        const editing = renaming?.tag === tag;
        return el("tr", {}, [
          el("td", {}, [
            editing
              ? el("input", {
                  type: "text",
                  className: "w-full",
                  list: "root-tags",
                  value: renaming?.value ?? "",
                  oninput: (e) => {
                    if (renaming) renaming.value = e.target.value;
                  },
                  onkeydown: (e) => {
                    if (composingKey(e)) return;
                    if (e.key === "Enter") rename(tag);
                    if (e.key === "Escape") {
                      e.stopPropagation();
                      renaming = null;
                      refresh();
                    }
                  },
                })
              : tagBadge(tag),
          ]),
          el("td", { className: "text-right tabular-nums opacity-70", text: String(n) }),
          el("td", { className: "text-right whitespace-nowrap" }, [
            editing
              ? el("button", { className: "btn btn-xs btn-primary", type: "button", text: "Save", onclick: () => rename(tag) })
              : el("button", {
                  className: "btn btn-ghost btn-xs",
                  type: "button",
                  text: "Rename",
                  title: "Rename on every root; an existing tag with that name is merged into",
                  onclick: () => {
                    renaming = { tag, value: tag };
                    refresh();
                  },
                }),
            el("button", {
              className: `btn btn-xs ${armed === tag ? "btn-error" : "btn-ghost"}`,
              type: "button",
              text: armed === tag ? "Delete?" : "Delete",
              title: "Remove from every root, with its implications. The roots stay.",
              onclick: () => {
                if (armed !== tag) {
                  armed = tag;
                  return refresh();
                }
                armed = null;
                filter.delete(tag);
                act(() => postJson("/api/roots/tags/delete", { tag }));
              },
            }),
          ]),
        ]);
      };
      const rename = (tag) => {
        const to = renaming?.value.trim();
        renaming = null;
        if (!to || to === tag) return refresh();
        if (filter.delete(tag)) filter.add(to);
        act(() => postJson("/api/roots/tags/rename", { from: tag, to }));
      };
      const implField = (key, placeholder) =>
        el("input", {
          type: "text",
          className: "min-w-0 flex-1",
          list: "root-tags",
          placeholder,
          value: impl[key],
          oninput: (e) => {
            impl[key] = e.target.value;
          },
          onkeydown: (e) => !composingKey(e) && e.key === "Enter" && addImplication(),
        });
      const addImplication = () => {
        const tag = impl.tag.trim();
        const implies = impl.implies.trim();
        if (!tag || !implies) return;
        impl.tag = impl.implies = "";
        act(() => postJson("/api/roots/tags/implications", { tag, implies }));
      };
      const tab = (key, text) =>
        el("button", {
          type: "button",
          role: "tab",
          className: `tab ${section === key ? "tab-active" : ""}`,
          "aria-selected": String(section === key),
          text,
          onclick: () => {
            section = key;
            refresh();
          },
        });
      filterInput.hidden = section !== "tags";
      const tagsPane = [
        el("div", { className: "overflow-y-auto h-56 mt-2 border border-base-300" }, [
          el("table", { className: "table table-sm table-pin-rows" }, [
            el("thead", {}, [el("tr", {}, [el("th", { text: "Tag" }), el("th", { className: "text-right", text: "Roots" }), el("th", {})])]),
            el("tbody", {}, rows.length ? rows.map(tagRow) : [el("tr", {}, [el("td", { colspan: "3", className: "opacity-60 whitespace-normal", text: q ? "No tag matches." : "No tags yet." })])]),
          ]),
        ]),
        el("p", { className: "text-xs opacity-60 mt-2", text: "Tags exist on roots: add one with Edit… on a root, or select rows and use Add tag…." }),
      ];
      const implPane = [
        el("p", { className: "text-xs opacity-60 mt-2 mb-2", text: "A tag can imply another: roots with it count as having the other too, so filtering by the bigger tag finds them." }),
        el(
          "div",
          { className: "overflow-y-auto h-48 border border-base-300" },
          implications.length
            ? [
                el(
                  "ul",
                  { className: "list text-sm" },
                  implications.map((i) =>
                    el("li", { className: "list-row py-1 items-center" }, [
                      el("div", { className: "list-col-grow flex flex-wrap items-center gap-1.5" }, [tagBadge(i.tag), el("span", { className: "opacity-60", text: "→" }), tagBadge(i.implies)]),
                      el("button", {
                        className: "btn btn-ghost btn-xs btn-square",
                        type: "button",
                        "aria-label": `Remove ${i.tag} → ${i.implies}`,
                        text: "×",
                        onclick: () => act(() => postJson("/api/roots/tags/implications/remove", i)),
                      }),
                    ])
                  )
                ),
              ]
            : [el("p", { className: "p-3 text-sm opacity-60", text: "No implications yet." })]
        ),
        el("div", { className: "join mt-2 w-full" }, [
          implField("tag", "Tag, e.g. project:aqours"),
          el("span", { className: "join-item flex items-center px-2 border border-base-300", text: "→" }),
          implField("implies", "Implies, e.g. franchise:love-live"),
          el("button", { className: "btn btn-sm join-item", type: "button", text: "Add", onclick: addImplication }),
        ]),
      ];
      tabsEl.replaceChildren(tab("tags", `Tags · ${counts.length}`), tab("implications", `Implications · ${implications.length}`));
      content.replaceChildren(...(section === "tags" ? tagsPane : implPane));
    };
    manageRefresh = refresh;
    m.dialog.addEventListener("close", () => {
      manageRefresh = null;
    });
    refresh();
  }

  // ---------- the table ----------

  function visibleRoots() {
    const needle = query.trim().toLowerCase();
    const list = roots.filter(
      (r) =>
        [...filter].every((t) => effectiveTags(r).includes(t)) &&
        (!needle ||
          `${rootName(r)} ${r.url} ${effectiveTags(r).join(" ")} ${presetLabel(r.fetch_options)}`.toLowerCase().includes(needle) ||
          (entryHits !== null && hitsFor === query.trim() && (r.search_ids || []).some((id) => entryHits.has(id))))
    );
    const key = {
      added: (r) => r.id,
      name: (r) => rootName(r).toLowerCase(),
      last: (r) => r.last_run?.at ?? 0,
    }[sort.key];
    return list.sort((a, b) => (key(a) < key(b) ? -1 : key(a) > key(b) ? 1 : 0) * sort.dir);
  }

  function setSort(key) {
    sort = sort.key === key ? { key, dir: -sort.dir } : { key, dir: 1 };
    render();
  }

  function sortHead(key, text, extra = "") {
    const on = sort.key === key;
    return el("th", { className: extra, "aria-sort": on ? (sort.dir > 0 ? "ascending" : "descending") : "none" }, [
      el("button", { type: "button", className: "cursor-pointer font-semibold", text: `${text}${on ? (sort.dir > 0 ? " ↑" : " ↓") : ""}`, onclick: () => setSort(key) }),
    ]);
  }

  function rowActions(root) {
    return el("div", { className: "flex items-center justify-end gap-0.5" }, [
      el("button", { className: "btn btn-ghost btn-xs", type: "button", text: "Update", title: "Update just this root now", onclick: () => startUpdate([root]) }),
      rowMenuButton("btn btn-ghost btn-xs btn-square", "Root actions", () => [
        {
          label: "Preview",
          onclick: () => {
            show("import");
            deps?.preview(root);
          },
        },
        { label: "Edit…", onclick: () => editRoot(root) },
        { label: root.enabled ? "Disable" : "Enable", onclick: () => act(() => patchJson(`/api/roots/${root.id}`, { enabled: !root.enabled })) },
        { label: "Remove…", onclick: () => removeRoots([root]) },
      ]),
    ]);
  }

  function renderRow(root) {
    const last = root.last_run;
    const implied = root.implied_tags || [];
    return el("tr", { className: `hover:bg-base-200 ${root.enabled ? "" : "opacity-50"}` }, [
      el("td", {}, [
        el("input", {
          type: "checkbox",
          "aria-label": `Select ${rootName(root)}`,
          checked: selected.has(root.id),
          onchange: (e) => {
            if (e.target.checked) selected.add(root.id);
            else selected.delete(root.id);
            render();
          },
        }),
      ]),
      el("td", { className: "max-w-[22rem]" }, [
        root.entry_id
          ? el("a", {
              className: "link link-hover font-medium break-words",
              href: `/entry/${root.entry_id}`,
              text: rootName(root),
              onclick: (e) => {
                e.preventDefault();
                viewEntry(root.entry_id);
              },
            })
          : el("span", { className: "font-medium break-words", text: rootName(root) }),
        !root.enabled ? el("span", { className: "badge badge-ghost badge-xs ml-1.5", text: "disabled" }) : null,
        el("div", { className: "text-xs opacity-60 truncate", title: root.url, text: root.url }),
        el("div", { className: "text-xs opacity-60", text: presetLabel(root.fetch_options) }),
      ]),
      el("td", {}, [
        el("div", { className: "flex flex-wrap gap-1" }, [
          ...(root.tags || []).map((t) => tagBadge(t, { onclick: () => toggleFilter(t), title: `Show only roots tagged ${t}` })),
          implied.length ? el("span", { className: "badge badge-ghost badge-sm", title: `Implied: ${implied.join(", ")}`, text: `+${implied.length}` }) : null,
        ]),
      ]),
      el("td", { className: "max-sm:hidden whitespace-nowrap text-sm" }, [
        last
          ? el("div", { className: "flex items-center gap-1.5", title: last.error || "" }, [
              el("span", { className: `status ${last.status === "ok" ? "status-success" : "status-error"}`, "aria-hidden": "true" }),
              el("span", { text: new Date(last.at * 1000).toLocaleDateString() }),
              last.status === "ok" ? null : el("span", { className: "text-error", text: "failed" }),
            ])
          : el("span", { className: "opacity-60", text: "never" }),
      ]),
      el("td", {}, [rowActions(root)]),
    ]);
  }

  function toggleFilter(tag) {
    if (!filter.delete(tag)) filter.add(tag);
    shown = PAGE;
    render();
  }

  function renderToolbar(matching) {
    const enabled = matching.filter((r) => r.enabled);
    const updating = Jobs.isUpdating();
    const filtering = filter.size > 0 || query.trim();
    const searchInput = el("input", {
      id: "roots-q",
      type: "search",
      className: "w-52",
      placeholder: "Search roots",
      "aria-label": "Search roots by name or alias, URL, tag or preset",
      "data-bare": "",
      value: query,
      oninput: (e) => {
        if (e.isComposing) return;
        query = e.target.value;
        shown = PAGE;
        searchEntries();
        render();
      },
    });
    // An IME composition owns the field until it ends: no re-render before.
    searchInput.addEventListener("compositionstart", () => {
      imeActive = true;
    });
    searchInput.addEventListener("blur", () => {
      imeActive = false;
    });
    searchInput.addEventListener("compositionend", () => {
      imeActive = false;
      query = searchInput.value;
      shown = PAGE;
      searchEntries();
      render();
    });
    return el("div", { className: "flex flex-wrap items-center gap-2" }, [
      el("label", { className: "input input-sm" }, [searchIcon(), searchInput]),
      tagPicker({ id: "roots-tag-q", placeholder: "Filter by tag", exclude: filter, onpick: toggleFilter }),
      ...[...filter].map((t) => tagBadge(t, { onremove: () => toggleFilter(t), title: `Filtering by ${t}` })),
      el("span", { className: "flex-1" }),
      el("button", { className: "btn btn-sm", type: "button", text: "Manage tags", onclick: manageTags }),
      el("button", {
        className: "btn btn-sm",
        type: "button",
        text: updating ? "Updating…" : filtering ? `Update these (${enabled.length})` : "Update all",
        disabled: updating || !enabled.length,
        title: filtering ? "Update the enabled roots shown, within today's YouTube budget" : "Sync the MusicBrainz mirror, then refresh every enabled root's listings within today's YouTube budget",
        onclick: () => startUpdate(filtering ? enabled : null),
      }),
    ]);
  }

  function renderBulk(matching) {
    const chosen = roots.filter((r) => selected.has(r.id));
    const btn = (text, onclick, cls = "") => el("button", { className: `btn btn-xs ${cls}`, type: "button", text, onclick });
    return el("div", { className: "alert alert-soft py-2 sticky top-[var(--topbar-h,0px)] z-10 flex flex-wrap items-center gap-2", role: "status" }, [
      el("span", { className: "text-sm font-medium", text: `${chosen.length} selected` }),
      selected.size < matching.length ? btn(`Select all ${matching.length}`, () => {
        for (const r of matching) selected.add(r.id);
        render();
      }, "btn-ghost") : null,
      el("span", { className: "flex-1" }),
      btn("Add tag…", () => bulkTag(chosen, true)),
      btn("Remove tag…", () => bulkTag(chosen, false)),
      btn("Update", () => startUpdate(chosen.filter((r) => r.enabled)), ""),
      btn("Enable", () => act(() => patchMany(chosen, () => ({ enabled: true })))),
      btn("Disable", () => act(() => patchMany(chosen, () => ({ enabled: false })))),
      btn("Remove…", () => removeRoots(chosen), "btn-error btn-soft"),
      btn("Clear", () => {
        selected.clear();
        render();
      }, "btn-ghost"),
    ]);
  }

  function render() {
    if (imeActive) return;
    if (countBadge) countBadge.textContent = loaded ? String(roots.length) : "";
    const focusId = ["roots-q", "roots-tag-q"].includes(document.activeElement?.id ?? "") ? document.activeElement?.id : null;
    const restore = focusId ? /** @type {HTMLInputElement} */ (document.activeElement) : null;
    const start = restore?.selectionStart ?? null;
    if (!host) return;
    const matching = loaded ? visibleRoots() : [];
    const page = matching.slice(0, shown);
    const allSelected = matching.length > 0 && matching.every((r) => selected.has(r.id));
    host.replaceChildren(
      ...[
      el("datalist", { id: "root-tags" }, tagCounts(roots, false).map(([t]) => el("option", { value: t }))),
      Jobs.isUpdating()
        ? el("div", { className: "alert alert-info alert-soft mb-3 flex items-center gap-2", role: "status" }, [
            el("span", { className: "loading loading-spinner loading-sm" }),
            el("span", { className: "flex-1 text-sm", text: "A library update is running." }),
            el("button", { className: "btn btn-xs", type: "button", text: "Show progress", onclick: () => show("import") }),
          ])
        : null,
      error ? el("div", { className: "alert alert-error alert-soft mb-3", role: "alert" }, [el("span", { text: error })]) : null,
      !loaded
        ? el("div", { className: "flex items-center gap-2 py-8 opacity-70" }, [el("span", { className: "loading loading-spinner loading-sm" }), el("span", { text: "Loading roots…" })])
        : !roots.length
          ? el("div", { className: "py-10 text-center opacity-70 text-sm", text: "No update roots yet. Preview a URL on the Import tab, then add it as a root." })
          : el("div", { className: "flex flex-col gap-3" }, [
              renderToolbar(matching),
              selected.size ? renderBulk(matching) : null,
              matching.length
                ? el("div", { className: "overflow-x-auto border border-base-300" }, [
                    el("table", { className: "table table-sm table-pin-rows" }, [
                      el("thead", {}, [
                        el("tr", {}, [
                          el("th", { className: "w-8" }, [
                            el("input", {
                              type: "checkbox",
                              "aria-label": "Select all shown roots",
                              checked: allSelected,
                              onchange: (e) => {
                                for (const r of matching) e.target.checked ? selected.add(r.id) : selected.delete(r.id);
                                render();
                              },
                            }),
                          ]),
                          sortHead("name", "Root"),
                          el("th", { text: "Tags" }),
                          sortHead("last", "Last run", "max-sm:hidden"),
                          el("th", {}),
                        ]),
                      ]),
                      el("tbody", {}, page.map(renderRow)),
                    ]),
                  ])
                : el("p", { className: "py-6 text-center text-sm opacity-70", text: "No roots match." }),
              matching.length > shown
                ? el("button", { className: "btn btn-sm self-center", type: "button", text: `Show ${Math.min(PAGE, matching.length - shown)} more · ${matching.length - shown} left`, onclick: () => ((shown += PAGE), render()) })
                : null,
              el("p", { className: "text-xs opacity-60", text: `${plural(matching.length, "root")}${matching.length === roots.length ? "" : ` of ${roots.length}`} · ${roots.filter((r) => r.enabled).length} enabled` }),
            ])
      ].filter(Boolean)
    );
    if (focusId) {
      const input = /** @type {HTMLInputElement | null} */ (document.getElementById(focusId));
      input?.focus();
      if (start !== null) input?.setSelectionRange(start, start);
    }
  }

  // ---------- tabs ----------

  /** @param {string} next "import" | "roots" */
  function show(next) {
    tab = next;
    if (importPanel) importPanel.hidden = tab !== "import";
    if (host) host.hidden = tab !== "roots";
    for (const btn of document.querySelectorAll("[data-add-tab]")) {
      btn.setAttribute("aria-selected", String(/** @type {HTMLElement} */ (btn).dataset.addTab === tab));
      btn.classList.toggle("tab-active", /** @type {HTMLElement} */ (btn).dataset.addTab === tab);
    }
    const url = tab === "roots" ? "/add#roots" : "/add";
    if (location.pathname === "/add" && location.pathname + location.hash !== url) history.replaceState(history.state, "", url);
    if (tab === "roots") render();
  }

  /** @param {{ presets: () => any[], preview: (root: any) => void }} d */
  function init(d) {
    deps = d;
    for (const btn of document.querySelectorAll("[data-add-tab]")) {
      btn.addEventListener("click", () => show(/** @type {HTMLElement} */ (btn).dataset.addTab || "import"));
    }
    window.addEventListener("hashchange", () => location.pathname === "/add" && show(location.hash === "#roots" ? "roots" : "import"));
    // An update's progress and its end (the roots' last-run columns change).
    Jobs.subscribe((view) => {
      if (view && view.op === "update" && !["pending", "running"].includes(view.status)) reload();
      else if (tab === "roots") render();
    });
    show(location.pathname === "/add" && location.hash === "#roots" ? "roots" : "import");
    reload();
  }

  return { init, reload, show, tagEditor };
})();
