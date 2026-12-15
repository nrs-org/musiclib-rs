// @ts-check
import { api, del, patchJson, postJson } from "./api.js";
import { plural } from "./artist.js";
import { viewEntry } from "./entry-view.js";
import { Jobs } from "./jobs.js";
import { goToMode } from "./modes.js";
import { el } from "./util.js";

export const Ingest = (() => {
  const viewEl = document.getElementById("view-import");

  const quickPreset = { file: "__shallow__", entry_point: "main", label: "Quick (one level deep)" };
  let presets = [quickPreset];
  let selectedPreset = quickPreset;

  // Job records this page hid with ×; the record itself stays in Jobs.
  const dismissed = new Set();
  const RECENT_SHOWN = 8;
  // Where the recent-jobs list is drawn, so job updates redraw only it
  // (a full render would take focus from the URL field mid-typing).
  let jobsHost = null;
  let inputValue = "";
  let reimport = false;
  let submitting = null;
  let submitError = null;

  // Update roots (GET /api/roots): the URLs the library update walks.
  let roots = [];
  let rootsError = null;
  let rootsQuery = "";
  let rootsShown = 20;
  // The filtering preview of the URL in the form:
  // { url, loading } | { url, data } | { url, error }.
  let preview = null;
  // The root whose Remove was clicked once (a second click removes it).
  let armedRemove = null;
  // The root whose fetch options are being edited:
  // { id, preset }.
  let editing = null;

  function render() {
    const focused = document.activeElement?.id === "roots-search";
    viewEl.innerHTML = "";
    queueMicrotask(() => {
      if (!focused) return;
      const input = document.getElementById("roots-search");
      input?.focus();
      input?.setSelectionRange(input.value.length, input.value.length);
    });

    const urlInput = el("input", {
      className: "import-url-input",
      type: "text",
      placeholder: "Paste a URL (YouTube, Spotify, MusicBrainz, Discogs, SoundCloud, NicoNico…)",
      value: inputValue,
      oninput: (e) => {
        inputValue = e.target.value;
      },
      onkeydown: (e) => {
        if (e.key === "Enter") submit();
      },
    });
    const fetchPreset = presetSelect(selectedPreset, (preset) => {
      selectedPreset = preset;
      if (preview) {
        preview = null;
        render();
        viewEl.querySelector(".import-form .import-select")?.focus();
      }
    });

    const submitBtn = el("button", {
      className: "btn btn-primary play-cta",
      type: "button",
      text: submitting === "import" ? "Starting…" : reimport ? "Start reimport" : "Start import",
      disabled: !!submitting,
      onclick: () => submit(),
    });
    const previewBtn = el("button", {
      className: "btn btn-sm",
      type: "button",
      text: preview?.loading ? "Previewing…" : "Preview",
      title: "Show which of this URL's playlists, releases and tracks these fetch options would take, without importing anything",
      disabled: !!preview?.loading,
      onclick: () => previewUrl(),
    });
    const addRootBtn = el("button", {
      className: "btn btn-sm",
      type: "button",
      text: submitting === "root" ? "Adding…" : "Add as root",
      title: "Add this URL to library updates",
      disabled: !!submitting,
      onclick: () => submit("root"),
    });
    const addAndImportBtn = el("button", {
      className: "btn btn-sm",
      type: "button",
      text: submitting === "root-and-import" ? "Adding and importing…" : "Add as root and import",
      title: "Add this URL to library updates and start an import now",
      disabled: !!submitting,
      onclick: () => submit("root-and-import"),
    });

    jobsHost = el("div", { className: "import-recent-jobs" });
    renderRecentJobs();

    viewEl.appendChild(
      el("div", { className: "import-view" }, [
        el("h2", { className: "section-title font-(family-name:--font-display) text-[22px] font-bold tracking-[-.02em] leading-[1.15] mt-0 mr-0 mb-2 ml-0", text: reimport ? "Reimport entry" : "Import from a URL" }),
        el("p", {
          className: "card-meta text-base-content/68 mt-0 mr-0 mb-5 ml-0 text-[13.5px] leading-[1.5]",
          text: reimport
            ? "Choose the fetch options for this import. Preview shows which items those options will fetch."
            : "Paste a URL and choose a fetch preset. Preview shows what it will fetch. Add as root includes the URL in library updates.",
        }),
        el("div", { className: "import-form flex flex-wrap gap-2 mt-1 mr-0 mb-1.5 ml-0" }, [
          urlInput,
          fetchPreset,
          submitBtn,
          previewBtn,
          reimport ? null : addRootBtn,
          reimport ? null : addAndImportBtn,
        ]),
        submitError ? el("p", { className: "rail-foot-error mt-2 mr-0 mb-0 ml-0 text-error text-[12px]", text: submitError }) : null,
        renderPreview(),
        jobsHost,
        ...renderRoots(),
      ])
    );
  }

  // The Add page lists every job beside this form, so nothing repeats here.
  function renderRecentJobs() {
    if (!jobsHost) return;
    jobsHost.innerHTML = "";
    return;
    // eslint-disable-next-line no-unreachable
    const shown = Jobs.recent(["ingest", "update"], RECENT_SHOWN + dismissed.size)
      .filter((v) => !dismissed.has(v.job_id))
      .slice(0, RECENT_SHOWN);
    jobsHost.innerHTML = "";
    jobsHost.appendChild(
      el("div", { className: "roots-head flex items-baseline justify-between gap-2 mt-7" }, [
        el("p", { className: "manifest-label [.roots-head_&]:flex-1 font-sans text-[13px] text-base-content mt-4.5 mr-0 mb-1.5 ml-0 pt-2.5 border-t border-t-base-300 font-semibold", text: shown.length ? "Recent jobs" : "No imports yet" }),
        el("button", { className: "btn btn-sm", type: "button", text: "All jobs →", onclick: () => goToMode("add") }),
      ])
    );
    if (shown.length) {
      jobsHost.appendChild(
        el(
          "ul",
          { className: "ingest-jobs import-jobs list-none mt-2.5 mr-0 mb-0 ml-0 p-0 [.job-history-item_&]:mt-1.5" },
          shown.map((v) =>
            Jobs.renderCard(v, {
              onDismiss: () => {
                dismissed.add(v.job_id);
                renderRecentJobs();
              },
            })
          )
        )
      );
    }
  }

  // An update ending changes the roots' last-run columns.
  Jobs.subscribe((view) => {
    renderRecentJobs();
    if (view && view.op === "update" && !["pending", "running"].includes(view.status)) loadRoots();
  });

  const fetchOptions = ({ file, entry_point } = selectedPreset) => ({ file, entry_point: entry_point || "main" });
  const presetKey = (options) => JSON.stringify(fetchOptions(options));

  function presetLabel(options) {
    const match = presets.find((preset) => presetKey(preset) === presetKey(options));
    if (match?.label) return match.label;
    const { file, entry_point } = fetchOptions(options);
    return entry_point === "main" ? `${file}.yaml` : `${file}.yaml · ${entry_point}`;
  }

  function presetSelect(selected, onChange) {
    const key = presetKey(selected);
    const options = presets.some((preset) => presetKey(preset) === key) ? presets : [...presets, selected];
    const select = el(
      "select",
      {
        className: "import-select",
        "aria-label": "Fetch preset",
        onchange: (e) => onChange(options[e.target.selectedIndex]),
      },
      options.map((preset) =>
        el("option", { value: presetKey(preset), text: preset.label || presetLabel(preset) })
      )
    );
    select.value = key;
    return select;
  }

  const rootName = (r) => r.label || r.title || r.url;
  const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;

  async function loadRoots() {
    try {
      roots = (await api("/api/roots")).roots || [];
      rootsError = null;
    } catch (e) {
      rootsError = e.message;
    }
    render();
  }

  // `fetchChildren`: fetch the items whose deciding rule needs their own
  // data instead of leaving them undecided.
  async function previewUrl(fetchChildren = false) {
    const url = inputValue.trim();
    if (!url) return;
    const options = fetchOptions();
    const request = { url, loading: true };
    preview = request;
    render();
    try {
      const data = await postJson("/api/roots/preview", {
        url,
        fetch_options: options,
        fetch_children: fetchChildren === true,
      });
      if (preview !== request) return;
      preview = { url, data, preset: presetLabel(options) };
    } catch (e) {
      if (preview !== request) return;
      preview = { url, error: e.message };
    }
    render();
  }

  // Every enabled root, or just `root` (even a disabled one).
  async function startUpdate(root) {
    submitError = null;
    try {
      await postJson("/api/update", root ? { root_ids: [root.id] } : {});
    } catch (e) {
      submitError = e.message;
    }
    render();
  }

  async function editRoot(root, change) {
    try {
      await patchJson(`/api/roots/${root.id}`, change);
      rootsError = null;
    } catch (e) {
      rootsError = e.message;
    }
    editing = null;
    await loadRoots();
  }

  async function removeRoot(root) {
    if (armedRemove !== root.id) {
      armedRemove = root.id;
      render();
      return;
    }
    armedRemove = null;
    try {
      await del(`/api/roots/${root.id}`);
      rootsError = null;
    } catch (e) {
      rootsError = e.message;
    }
    await loadRoots();
  }

  function startEditing(root) {
    editing = { id: root.id, preset: root.fetch_options };
    render();
  }

  function renderRootEdit(root) {
    return el("div", { className: "root-edit flex flex-wrap gap-1.5 basis-[100%]" }, [
      presetSelect(editing.preset, (preset) => {
        editing.preset = preset;
      }),
      el("button", {
        className: "btn btn-sm",
        type: "button",
        text: "Save",
        onclick: () => editRoot(root, { fetch_options: fetchOptions(editing.preset) }),
      }),
      el("button", {
        className: "btn btn-sm",
        type: "button",
        text: "Cancel",
        onclick: () => {
          editing = null;
          render();
        },
      }),
    ]);
  }

  function renderRoot(root) {
    const last = root.last_run;
    const meta = [el("span", { text: presetLabel(root.fetch_options) })];
    if (last) {
      meta.push(el("span", { text: " · " }));
      meta.push(
        el("span", {
          className: last.status === "ok" ? "ok" : "failed",
          text: `${last.status === "ok" ? "updated" : "failed"} ${new Date(last.at * 1000).toLocaleString()}`,
          title: last.error || "",
        })
      );
    } else {
      meta.push(el("span", { text: " · never updated" }));
    }
    const main = el("div", { className: "root-main flex-[1_1_240px] min-w-0" }, [
      root.entry_id
        ? el("a", {
            className: "root-title [.root-row.disabled_&]:text-base-content/68 [.root-row.disabled_&]:line-through text-[14px] [overflow-wrap:anywhere]",
            href: "#",
            text: rootName(root),
            onclick: (e) => {
              e.preventDefault();
              viewEntry(root.entry_id);
            },
          })
        : el("span", { className: "root-title [.root-row.disabled_&]:text-base-content/68 [.root-row.disabled_&]:line-through text-[14px] [overflow-wrap:anywhere]", text: rootName(root) }),
      el("div", { className: "root-meta" }, [el("span", { text: root.url })]),
      el("div", { className: "root-meta" }, meta),
      last?.error ? el("div", { className: "root-meta failed", text: last.error }) : null,
    ]);
    const btn = (text, onclick, extra = {}) => el("button", { className: "btn btn-sm", type: "button", text, onclick, ...extra });
    const actions = el("div", { className: "root-actions flex flex-wrap gap-1.5 [.entry-import_.root-actions+&]:mt-1.5 [.entry-import_&[hidden]]:hidden [.entry-import_&]:gap-1.5" }, [
      btn("Update", () => startUpdate(root), { title: "Update just this root now" }),
      btn("Preview", () => {
        inputValue = root.url;
        selectedPreset = root.fetch_options;
        window.scrollTo({ top: 0, behavior: "smooth" });
        previewUrl();
      }),
      btn("Options", () => startEditing(root), { title: "Change this root's fetch options" }),
      btn(root.enabled ? "Disable" : "Enable", () => editRoot(root, { enabled: !root.enabled }), {
        title: root.enabled ? "Skip this root in library updates" : "Include this root in library updates",
      }),
      btn(armedRemove === root.id ? "Remove?" : "Remove", () => removeRoot(root), {
        className: `btn btn-sm btn-soft btn-error${armedRemove === root.id ? " btn-active" : ""}`,
        title: "Stop updating this root. What it imported stays in the library.",
      }),
    ]);
    return el("li", { className: `root-row${root.enabled ? "" : " disabled"} flex flex-wrap items-baseline gap-y-1 gap-x-2.5 py-[9px] px-0 border-t border-t-base-300 first:border-t-0` }, [
      main,
      actions,
      editing?.id === root.id ? renderRootEdit(root) : null,
    ]);
  }

  function renderRoots() {
    const enabled = roots.filter((r) => r.enabled).length;
    const updating = Jobs.isUpdating();
    const needle = rootsQuery.trim().toLowerCase();
    const shownRoots = needle
      ? roots.filter((r) => `${rootName(r)} ${r.url}`.toLowerCase().includes(needle))
      : roots;
    return [
      el("div", { className: "roots-head flex items-baseline justify-between gap-2 mt-7" }, [
        el("p", {
          className: "manifest-label [.roots-head_&]:flex-1 font-sans text-[13px] text-base-content mt-4.5 mr-0 mb-1.5 ml-0 pt-2.5 border-t border-t-base-300 font-semibold",
          text: roots.length
            ? `Update roots · ${enabled} of ${roots.length} enabled`
            : "No update roots yet: preview a URL above, then add it as a root",
        }),
        roots.length
          ? el("button", {
              className: "btn btn-sm",
              type: "button",
              text: updating ? "Updating…" : "Update all",
              disabled: updating || !enabled,
              title: "Sync the MusicBrainz mirror, then refresh every enabled root's listings within today's YouTube budget",
              onclick: () => startUpdate(null),
            })
          : null,
      ]),
      rootsError ? el("p", { className: "rail-foot-error mt-2 mr-0 mb-0 ml-0 text-error text-[12px]", text: rootsError }) : null,
      roots.length > 8
        ? el("input", {
            id: "roots-search",
            className: "list-search",
            type: "search",
            placeholder: "Search roots by name or URL",
            "aria-label": "Search update roots",
            value: rootsQuery,
            oninput: (e) => {
              rootsQuery = e.target.value;
              rootsShown = 20;
              render();
            },
          })
        : null,
      shownRoots.length ? el("ul", { className: "roots-list list-none m-0 p-0" }, shownRoots.slice(0, rootsShown).map(renderRoot)) : null,
      roots.length && !shownRoots.length ? el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]", text: `No roots match "${rootsQuery}".` }) : null,
      shownRoots.length > rootsShown
        ? el("button", {
            className: "btn btn-sm",
            type: "button",
            text: `Show ${Math.min(20, shownRoots.length - rootsShown)} more · ${shownRoots.length - rootsShown} left`,
            onclick: () => {
              rootsShown += 20;
              render();
            },
          })
        : null,
    ];
  }

  // How a child fares, from its decision and whether its listing is a
  // discography (where children not fetched are dropped) or structural
  // (they're kept as stubs).
  function decisionLabel(c, discography) {
    const rule = c.rule ? ` (rule ${c.rule})` : "";
    switch (c.decision) {
      case "fetch":
        return `fetch${rule}`;
      case "undecided":
        return `undecided${rule}`;
      case "skip":
        return `${discography ? "skip" : "stub"}${rule}`;
      default:
        return discography ? "no rule" : "stub";
    }
  }

  function describeRule(rule) {
    const fetch =
      rule.fetch === null || rule.fetch === undefined
        ? "skip"
        : typeof rule.fetch === "string"
          ? `fetch with ${rule.fetch}`
          : "fetch (inline options)";
    return `${JSON.stringify(rule.match)} → ${fetch}`;
  }

  const DECISION_ORDER = { fetch: 0, undecided: 1, skip: 2, no_rule: 3 };

  function renderPreview() {
    if (!preview) return null;
    const close = el("button", {
      className: "ingest-job-dismiss flex-none border-0 bg-none text-base-content/48 cursor-pointer text-[13px] py-0 px-0.5 leading-[1] hover:text-base-content",
      type: "button",
      "aria-label": "Close preview",
      text: "×",
      onclick: () => {
        preview = null;
        render();
      },
    });
    if (preview.loading) {
      return el("div", { className: "preview mt-2.5 mr-0 mb-1 ml-0 py-3 px-3.5 border border-base-300 bg-base-200 [&_details]:mt-2" }, [el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]", text: `Previewing ${preview.url}…` })]);
    }
    if (preview.error) {
      return el("div", { className: "preview mt-2.5 mr-0 mb-1 ml-0 py-3 px-3.5 border border-base-300 bg-base-200 [&_details]:mt-2" }, [
        el("div", { className: "preview-head flex gap-2 items-baseline justify-between" }, [el("p", { className: "rail-foot-error mt-2 mr-0 mb-0 ml-0 text-error text-[12px]", text: preview.error }), close]),
      ]);
    }
    const d = preview.data;
    const notes = [];
    if (d.existing_root_id != null) notes.push(`Already a root (#${d.existing_root_id}).`);
    if (d.errors?.length) notes.push(`Listing errors: ${d.errors.join("; ")}`);
    const rules = Array.isArray(d.rules) ? d.rules : [];
    const body = [
      el("div", { className: "preview-head flex gap-2 items-baseline justify-between" }, [
        el("p", { className: "preview-title text-[14px] m-0 [overflow-wrap:anywhere]", text: `${d.root.name || d.root.identifier} · ${d.root.entry_type}` }),
        close,
      ]),
      ...notes.map((n) => el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]", text: n })),
    ];
    if (!d.listings.length) {
      body.push(el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]", text: "These fetch options read none of its listings." }));
    }
    d.listings.forEach((l, i) => {
      if (l.skipped) {
        body.push(el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]", text: `Listing ${i + 1}: not read (${l.skipped}).` }));
        return;
      }
      const counts = {};
      for (const c of l.children) counts[c.decision] = (counts[c.decision] || 0) + 1;
      const types = [...new Set(l.children.map((c) => c.external_type))].join(", ");
      const summary =
        `Listing ${i + 1}${types ? ` (${types})` : ""}: ${plural(l.children.length, "item")} · ` +
        `${counts.fetch || 0} fetched` +
        (counts.undecided ? ` · ${counts.undecided} undecided` : "") +
        ` · ${(counts.skip || 0) + (counts.no_rule || 0)} ${l.discography ? "skipped" : "stubs"}`;
      const children = [...l.children].sort(
        (a, b) => DECISION_ORDER[a.decision] - DECISION_ORDER[b.decision] || a.index - b.index
      );
      const details = el("details", { open: l.children.length <= 40 }, [
        el("summary", { text: summary }),
        el(
          "ul",
          { className: "preview-children list-none mt-1.5 mr-0 mb-0 ml-0 p-0 [&_li]:flex [&_li]:gap-2 [&_li]:items-baseline [&_li]:text-[13px] [&_li]:py-0.5 [&_li]:px-0" },
          children.map((c) =>
            el("li", {}, [
              el("span", { className: `decision ${c.decision} flex-none min-w-[7.5em] font-sans text-[11px] text-base-content/68 [&.fetch]:text-secondary [&.undecided]:text-primary`, text: decisionLabel(c, l.discography) }),
              el("span", { className: "preview-child-name flex-1 min-w-0 [overflow-wrap:anywhere] [&_a]:text-inherit" }, [
                c.url
                  ? el("a", { href: c.url, target: "_blank", rel: "noopener", text: c.name || c.url })
                  : el("span", { text: c.name || "(untitled)" }),
              ]),
            ])
          )
        ),
      ]);
      body.push(details);
    });
    const undecided = d.listings.reduce(
      (n, l) => n + l.children.filter((c) => c.decision === "undecided").length,
      0
    );
    if (undecided) {
      body.push(
        el("p", { className: "preview-note text-[13.5px] text-base-content/68 my-1 mx-0 leading-[1.5]" }, [
          el("span", {
            text: "Undecided: the deciding rule needs the item's own data (its duration or description). ",
          }),
          el("button", {
            className: "btn btn-sm",
            type: "button",
            text: `Decide ${plural(undecided, "item")}`,
            title: "Fetch those items' details (YouTube: about 1 unit per 50 videos; the import reuses them)",
            onclick: () => previewUrl(true),
          }),
        ])
      );
    }
    if (rules.length) {
      body.push(
        el("details", {}, [
          el("summary", { text: `${plural(rules.length, "rule")} in ${preview.preset}` }),
          el(
            "ol",
            { className: "preview-rules list-none mt-1.5 mr-0 mb-0 ml-0 p-0 [&_li]:font-sans [&_li]:text-[11px] [&_li]:py-0.5 [&_li]:px-0 [&_li]:[overflow-wrap:anywhere]" },
            rules.map((r, i) => el("li", { text: `${i + 1}. ${describeRule(r)}` }))
          ),
        ])
      );
    }
    return el("div", { className: "preview mt-2.5 mr-0 mb-1 ml-0 py-3 px-3.5 border border-base-300 bg-base-200 [&_details]:mt-2" }, body);
  }

  async function submit(action = "import") {
    const query = inputValue.trim();
    if (!query || submitting) return;
    const options = fetchOptions();
    let rootAdded = false;
    submitting = action;
    submitError = null;
    render();
    try {
      if (action !== "import") {
        await postJson("/api/roots", { url: query, fetch_options: options });
        rootAdded = true;
      }
      if (action !== "root") {
        await postJson("/api/ingest", { query, fetch_options: options });
      }
      if (inputValue.trim() === query) {
        inputValue = "";
        preview = null;
        reimport = false;
      }
    } catch (e) {
      submitError = rootAdded
        ? `Root added. The import could not start (${e.message}). Use Start import to retry.`
        : e.message;
    } finally {
      submitting = null;
      if (rootAdded) await loadRoots();
      else render();
    }
  }

  async function loadPresets() {
    try {
      const data = await api("/api/fetch-options/files");
      if (Array.isArray(data.presets) && data.presets.length) {
        presets = data.presets;
      } else if (Array.isArray(data.files)) {
        // A running dev server may serve this HTML before its API is rebuilt.
        const legacy = await Promise.all(data.files.filter((file) => file.id !== quickPreset.file).map(async (file) => {
          const result = await api(`/api/fetch-options/entry-points?file=${encodeURIComponent(file.id)}`).catch(() => null);
          return (result?.entry_points || ["main"]).map((entry_point) => ({
            file: file.id,
            entry_point,
            label: entry_point === "main" ? file.label : null,
          }));
        }));
        presets = [quickPreset, ...legacy.flat()];
      }
    } catch {
      // Keep the last catalog if the request fails.
    }
    render();
  }

  function openForEntry(url, mode) {
    inputValue = url;
    reimport = mode === "reimport";
    preview = null;
    submitError = null;
    render();
    goToMode("add");
    viewEl.querySelector(".import-select")?.focus();
  }

  function init() {
    render();
    loadPresets();
    loadRoots();
  }

  return { render: init, openForEntry };
})();
