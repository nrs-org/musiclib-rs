// @ts-check
import { S } from "./state.js";
import { api, catalogNo, friendlyDate, friendlyType, postJson } from "./api.js";
import { providerLabel } from "./consts.js";
import { creditEditor } from "./credit-edit.js";
import { fillEditionList } from "./editions.js";
import { fillSources } from "./entry-sources.js";
import { viewEntry } from "./entry-view.js";
import { connectionControls, graphEditor } from "./graph.js";
import { svgIcon } from "./icons.js";
import { Player } from "./player.js";
import { sortByProviderPreference } from "./prefs.js";
import { playStandalone, queueTrack } from "./queue.js";
import { refreshSearchIfActive } from "./search.js";
import { Server } from "./server.js";
import { el } from "./util.js";

// The single post-edit refresh path for every dedup mutation (graph
// clicks, the merge/relate pickers below) — replaces the old
// `viewEntry(entryId, {push:false})` full detail-view reload. Re-fetches
// just the two things an edit can actually change: the relations graph
// (via `graphEditor.refresh()`) and this card's title/date/stamps, which
// are a union across soft-linked members and so can shift on link/unlink
// (see `entries.rs`). Tracklist/play-CTA are untouched — dedup edits
// don't affect release structure or playable sources.
// A link to an entry's page: a plain click opens it in place, a modified
// or middle click leaves it to the browser (a new tab).
export function entryLink(entryId, text, className) {
  const link = el("a", { className, href: `/entry/${entryId}`, text });
  link.addEventListener("click", (e) => {
    if (e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    viewEntry(entryId);
  });
  return link;
}

// An inline editor for a display name: type one, or pick one of the
// `aliases` its sources know. `onSave(name)` gets `null` for "go back to
// `resetLabel`'s name" and resolves to the new `{ value, aliases, renamed }`,
// or `null` when the caller has re-rendered this editor away; a throw
// keeps the form open with the error.
export function nameEditor({ label, value, aliases, renamed, resetLabel, className, onSave }) {
  let state = { value, aliases, renamed };
  const root = el("div", { className: `rename ${className || ""} flex flex-wrap items-baseline gap-2` });
  const toggle = el("button", { className: "btn btn-xs btn-ghost rename-toggle", type: "button", text: label });
  const mark = el("span", { className: "rename-mark font-sans text-[11px] text-(color:--brass-ink)", text: "renamed" });
  root.append(toggle, mark);
  let form = null;

  function sync() {
    mark.hidden = !state.renamed;
  }

  function close() {
    form?.remove();
    form = null;
    toggle.hidden = false;
    sync();
    if (toggle.isConnected) toggle.focus();
  }

  function open() {
    toggle.hidden = true;
    mark.hidden = true;
    const input = el("input", {
      type: "text",
      className: "rename-input [.playlist-new_&]:flex-[1_1_220px] [.playlist-picker-new_&]:flex-1 [.playlist-picker-new_&]:min-w-0",
      "aria-label": "Name",
      spellcheck: "false",
      autocomplete: "off",
    });
    input.value = state.value;
    const chips = state.aliases.map((alias) =>
      el("button", {
        type: "button",
        className: "rename-alias border border-base-300 bg-transparent text-base-content/68 py-[3px] px-2 text-[12px] cursor-pointer text-left [overflow-wrap:anywhere] hover:border-base-content/68 hover:text-base-content aria-pressed:border-primary aria-pressed:text-(color:--brass-ink)",
        text: alias,
        title: "Use this name",
        onclick: () => {
          input.value = alias;
          markChosen();
          input.focus();
        },
      })
    );
    function markChosen() {
      for (const chip of chips) {
        chip.setAttribute("aria-pressed", String(chip.textContent === input.value.trim()));
      }
    }
    input.addEventListener("input", markChosen);
    markChosen();

    const status = el("span", { className: "rename-status font-sans text-[11px] text-base-content/68", role: "status" });
    const buttons = [];
    async function save(name) {
      for (const b of buttons) b.disabled = true;
      status.textContent = "Saving…";
      try {
        const next = await onSave(name);
        if (!next) return;
        state = next;
        close();
      } catch (err) {
        status.textContent = err.message;
        for (const b of buttons) b.disabled = false;
      }
    }
    const saveBtn = el("button", { type: "button", className: "btn btn-sm", text: "Save", onclick: () => save(input.value.trim() || null) });
    buttons.push(saveBtn);
    if (state.renamed) {
      buttons.push(el("button", { type: "button", className: "btn btn-sm", text: resetLabel, onclick: () => save(null) }));
    }
    buttons.push(el("button", { type: "button", className: "btn btn-sm", text: "Cancel", onclick: close }));

    form = el("div", { className: "rename-form flex-[1_1_100%] flex flex-col gap-2 border border-base-300 bg-base-200 p-2.5" }, [
      input,
      chips.length ? el("div", { className: "rename-aliases flex flex-wrap gap-1.5 max-h-[132px] overflow-y-auto", role: "group", "aria-label": "Known names" }, chips) : null,
      el("div", { className: "rename-actions flex flex-wrap items-center gap-1.5" }, [...buttons, status]),
    ]);
    form.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        close();
      } else if (e.key === "Enter" && e.target === input) {
        e.preventDefault();
        saveBtn.click();
      }
    });
    root.appendChild(form);
    input.focus();
    input.select();
  }

  toggle.addEventListener("click", open);
  sync();
  return root;
}

export const ROLE_LABELS = {
  composer: "Composer",
  lyricist: "Lyricist",
  writer: "Writer",
  arranger: "Arranger",
  "instrument arranger": "Instrument arranger",
  vocal: "Vocals",
  featuring: "Featuring",
  performer: "Performer",
  instrument: "Instruments",
  producer: "Producer",
  programming: "Programming",
  remixer: "Remixer",
  recording: "Recording",
  mix: "Mix",
  mastering: "Mastering",
  engineer: "Engineer",
  illustration: "Illustration",
  animation: "Animation",
  artwork: "Artwork",
  design: "Design",
  "video director": "Video director",
  misc: "Misc",
};

export function formatRoleLabel(role) {
  if (!role) return "";
  return ROLE_LABELS[role.toLowerCase()] || (role.charAt(0).toUpperCase() + role.slice(1));
}

const ROLES_HEADING = "section-label font-sans text-[11px] font-medium tracking-[0] normal-case text-base-content/48 mt-0 mr-0 mb-1.5 ml-0 pb-1 border-b border-b-base-300 [.artist-section_&]:flex [.artist-section_&]:justify-between [.artist-section_&]:items-baseline [.artist-section_&]:gap-3";

// The entry's own role credits, then apart from them those it has from the
// song it is a version of (`inherited`, each with its originals in `from`).
export function fillRoleCredits(container, roles, inherited) {
  if (!container) return;
  container.replaceChildren();
  if (roles?.length) {
    container.appendChild(el("h2", { className: ROLES_HEADING, text: "Credits" }));
    container.appendChild(roleList(roles));
  }
  if (inherited?.length) container.appendChild(inheritedCredits(inherited, !!roles?.length));
  container.hidden = !container.childElementCount;
}

function inheritedCredits(credits, belowOwn) {
  const originals = new Map();
  for (const c of credits) for (const o of c.from ?? []) originals.set(o.entry_id, o.title || "(untitled)");
  const heading = el("h2", {
    className: "section-label font-sans text-[11px] font-medium text-base-content/68 m-0 mb-1.5 [overflow-wrap:anywhere]",
    text: originals.size > 1 ? "From the originals" : "From the original",
  });
  let first = true;
  for (const [id, title] of originals) {
    heading.appendChild(document.createTextNode(first ? ": " : ", "));
    heading.appendChild(entryLink(id, title, "credit-name underline"));
    first = false;
  }
  return el("div", { className: `inherited-credits border-l-2 border-dashed border-base-300 pl-3${belowOwn ? " mt-3" : ""}` }, [heading, roleList(credits)]);
}

function roleList(roles) {
  const grouped = new Map();
  for (const r of roles) {
    const key = r.role;
    let list = grouped.get(key);
    if (!list) {
      list = [];
      grouped.set(key, list);
    }
    list.push(r);
  }
  const dl = el("dl", { className: "role-credit-list grid grid-cols-[minmax(110px,_150px)_1fr] gap-y-[5px] gap-x-3.5 m-0 max-[560px]:grid-cols-[1fr] max-[560px]:gap-0.5" });
  for (const [role, items] of grouped) {
    dl.appendChild(el("dt", { className: "role-credit-role font-sans text-[11px] text-base-content/68 pt-0.5", text: formatRoleLabel(role) }));
    const dd = el("dd", { className: "role-credit-people flex flex-wrap items-baseline gap-y-0.5 gap-x-0 m-0 text-[13px] leading-[1.45] max-[560px]:mb-1.5" });
    for (const item of items) {
      // A name the source only gives as text has no artist to link to.
      const link = item.artist_id == null
        ? el("span", { className: "credit-name", text: item.name })
        : entryLink(item.artist_id, item.name, "credit-name");
      const tipParts = [];
      if (item.artist_name && item.artist_name !== item.name) tipParts.push(item.artist_name);
      if (item.sources && item.sources.length) tipParts.push(item.sources.map((s) => (s === "manual" ? "added by you" : s)).join(", "));
      if (item.inherited) tipParts.push(item.from?.length ? `from ${item.from.map((o) => o.title || "(untitled)").join(", ")}` : "from the original song");
      if (item.guessed) tipParts.push("guessed: the source names no role");
      if (item.from_description) tipParts.push("read from the video's description");
      if (item.weak_label) tipParts.push("from a bare \"Music:\", which may name the band");
      if (tipParts.length) link.title = tipParts.join(" · ");
      const person = el("span", { className: "role-credit-person inline" }, [link]);
      if (item.attributes && item.attributes.length) {
        person.appendChild(el("span", { className: "role-credit-attr font-sans text-[11px] text-base-content/48 ml-1", text: `(${item.attributes.join(", ")})` }));
      }
      if (item.guessed) {
        person.appendChild(el("span", { className: "role-credit-guessed font-sans text-[11px] text-base-content/48 ml-0.5", text: "?", title: link.title }));
      }
      if (item.from_description) {
        person.appendChild(el("span", { className: "role-credit-attr font-sans text-[11px] text-base-content/48 ml-1", text: item.weak_label ? "from description?" : "from description", title: link.title }));
      }
      dd.appendChild(person);
    }
    dl.appendChild(dd);
  }
  return dl;
}

// The artists `entryId` credits, each a link to the artist with a rename
// for how this entry credits them, plus non-main role credits.
export async function loadCredits(entryId, container, byline, roleContainer) {
  let data;
  try {
    [data] = await Promise.all([api(`/api/entries/${entryId}/credits`), Server.ready]);
  } catch {
    return;
  }
  if (S.activeId === entryId) {
    fillCredits(entryId, container, data.credits, byline, data.artist_credit, roleContainer);
    fillRoleCredits(roleContainer, data.roles, data.inherited);
  }
}

// `byline` (the card meta's "by …" span) gets the credited names as
// links plus a toggle for `container`, the rename editors and, where the
// server takes them, credit edits. It stays closed until asked for.
export function fillCredits(entryId, container, credits, byline, artistCredit, roleContainer) {
  byline.replaceChildren();
  const line = artistCredit ?? credits.map((c) => ({ entry_id: c.artist_id, name: c.name }));
  if (line.length) {
    byline.appendChild(document.createTextNode("by "));
    line.forEach((c, i) => {
      byline.appendChild(entryLink(c.entry_id, c.name, "credit-name"));
      byline.appendChild(document.createTextNode(c.join_phrase ?? (i + 1 < line.length ? ", " : "")));
    });
  }
  // An entry with no credits (left) can still be given some.
  const editable = Server.creditEdits();
  const editor = editable ? creditEditorOf(entryId, container, byline, roleContainer) : null;
  if (line.length || editable) {
    byline.appendChild(
      el("button", {
        className: "btn btn-xs btn-ghost rename-toggle byline-edit ml-2",
        type: "button",
        text: "edit credits",
        onclick: () => {
          container.hidden = !container.hidden;
          if (!container.hidden) editor?.load();
        },
      })
    );
  }
  // The editor stays in place through an edit, with its form and focus.
  for (const child of [...container.children]) if (child !== editor?.root) child.remove();
  if (editor && !editor.root.isConnected) container.appendChild(editor.root);
  if (!credits.length) {
    if (!editor) container.hidden = true;
    return;
  }
  const names = el("div", {});
  container.prepend(names);
  names.appendChild(el("h2", { className: "section-label font-sans text-[11px] font-medium tracking-[0] normal-case text-base-content/48 mt-0 mr-0 mb-1.5 ml-0 pb-1 border-b border-b-base-300 [.artist-section_&]:flex [.artist-section_&]:justify-between [.artist-section_&]:items-baseline [.artist-section_&]:gap-3", text: "Credited artists" }));
  for (const c of credits) {
    const row = el("div", { className: "credit flex flex-wrap items-baseline gap-y-1 gap-x-2.5 py-1 px-0" }, [entryLink(c.artist_id, c.name, "credit-name")]);
    if (c.renamed) row.appendChild(el("span", { className: "credit-artist font-sans text-[11px] text-base-content/48", text: c.artist_name }));
    row.appendChild(
      nameEditor({
        label: "rename here",
        value: c.name,
        aliases: c.aliases,
        renamed: c.renamed,
        resetLabel: `Use “${c.credited_name || c.artist_name}”`,
        onSave: async (name) => {
          const next = await postJson(`/api/entries/${entryId}/credits/${c.artist_id}/display-name`, { name });
          fillCredits(entryId, container, next.credits, byline, next.artist_credit, roleContainer);
          fillRoleCredits(roleContainer, next.roles, next.inherited);
          return null;
        },
      })
    );
    names.appendChild(row);
  }
}

/** Each credits section's editor, made on first use. */
const creditEditors = new WeakMap();

function creditEditorOf(entryId, container, byline, roleContainer) {
  let editor = creditEditors.get(container);
  if (!editor) {
    editor = creditEditor(entryId, {
      link: entryLink,
      roleLabel: formatRoleLabel,
      onChange: (next) => {
        fillCredits(entryId, container, next.credits, byline, next.artist_credit, roleContainer);
        fillRoleCredits(roleContainer, next.roles, next.inherited);
        refreshAfterEdit(entryId);
      },
    });
    creditEditors.set(container, editor);
  }
  return editor;
}

export async function refreshAfterEdit(entryId) {
  refreshSearchIfActive();
  graphEditor.refresh();
  // The user may have navigated to a different entry while the edit's
  // request was in flight — only patch the card if it's still the one on
  // screen. `graphEditor.refresh()` above is always safe regardless
  // (it re-reads `currentEntryId` itself and no-ops via its own load
  // token if superseded).
  if (S.activeId !== entryId || !S.cardEls) return;
  let entry;
  try {
    entry = await api(`/api/entries/${entryId}`);
  } catch {
    return;
  }
  if (S.activeId !== entryId || !S.cardEls) return;
  S.cardEls.title.textContent = entry.title || "(untitled)";
  if (entry.entry_type !== "artist" || entry.release_date) {
    S.cardEls.date.textContent = releasedText(entry.release_date || S.cardEls.fallbackDate);
  }
  fillEditionList(S.cardEls.editions, entry.editions);
  fillSources(S.cardEls.sources, entry);
}

export function releasedText(raw) {
  const date = friendlyDate(raw);
  return date ? `Released ${date}` : "Release date unknown";
}

// Same search-and-pick shell as `mountMergePicker`, but for a
// RELATE_KINDS connection instead of a same-identity link: a kind picked
// up front, then a target entry search that posts to
// `/api/relations/relate` instead of `/api/relations/link`. Kept as a
// separate function rather than parameterizing `mountMergePicker` — the
// two pickers write to genuinely different endpoints with different
// semantics (identity merge vs. an independent, non-identity annotation),
// and sharing one function for both would mean threading that difference
// through every call site anyway.
export function mountRelatePicker(host, entryId, entryType, showError) {
  host.innerHTML = "";
  host.appendChild(
    el("p", {
      className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0",
      text: "Pick a relation kind, then the other entry — reversible any time from that edge's details.",
    })
  );
  const connection = connectionControls((side) => (side === "a" ? "This entry" : "The picked entry"));
  host.appendChild(el("div", { className: "graph-detail-fields flex flex-wrap gap-1.5" }, connection.elements));
  const input = el("input", {
    type: "search",
    className: "merge-picker-input",
    placeholder: `Search ${friendlyType(entryType)}s…`,
  });
  const results = el("ul", { className: "merge-picker-results list-none m-0 p-0 max-h-[220px] overflow-y-auto" });
  host.appendChild(input);
  host.appendChild(results);

  let token = 0;
  let debounceHandle;
  input.addEventListener("input", () => {
    clearTimeout(debounceHandle);
    debounceHandle = setTimeout(runPickerSearch, 200);
  });

  async function runPickerSearch() {
    const q = input.value.trim();
    const myToken = ++token;
    if (!q) {
      results.innerHTML = "";
      return;
    }
    let data;
    try {
      data = await api(`/api/library/search?q=${encodeURIComponent(q)}`);
    } catch {
      return;
    }
    if (myToken !== token) return;
    results.innerHTML = "";
    const candidates = data.results.filter((r) => r.entry_id !== entryId && r.entry_type === entryType);
    if (!candidates.length) {
      results.appendChild(el("li", { className: "merge-picker-empty text-base-content/48 text-[12px] py-1.5 px-1", text: "No matches." }));
      return;
    }
    for (const r of candidates) {
      results.appendChild(
        el("li", {}, [
          el("button", {
            className: "merge-picker-option block w-full text-left bg-transparent border-0 border-b border-b-base-300 py-2 px-1 cursor-pointer text-[13px] hover:bg-(--paper-deeper)",
            type: "button",
            text: `${catalogNo(r.entry_id)} — ${r.title || "(untitled)"}`,
            onclick: async () => {
              try {
                await connection.request(entryId, r.entry_id);
                refreshAfterEdit(entryId);
              } catch (err) {
                showError(err.message);
              }
            },
          }),
        ])
      );
    }
  }

  input.focus();
}

export function mountMergePicker(host, entryId, entryType, excludeIds, showError) {
  host.innerHTML = "";
  host.appendChild(
    el("p", {
      className: "merge-picker-hint text-base-content/68 text-[12px] mt-0 mr-0 mb-2 ml-0",
      text: "Pick the other entry it's a duplicate of — this links them softly, reversible any time.",
    })
  );
  const input = el("input", {
    type: "search",
    className: "merge-picker-input",
    placeholder: `Search ${friendlyType(entryType)}s…`,
  });
  const results = el("ul", { className: "merge-picker-results list-none m-0 p-0 max-h-[220px] overflow-y-auto" });
  host.appendChild(input);
  host.appendChild(results);

  let token = 0;
  let debounceHandle;
  input.addEventListener("input", () => {
    clearTimeout(debounceHandle);
    debounceHandle = setTimeout(runPickerSearch, 200);
  });

  async function runPickerSearch() {
    const q = input.value.trim();
    const myToken = ++token;
    if (!q) {
      results.innerHTML = "";
      return;
    }
    let data;
    try {
      data = await api(`/api/library/search?q=${encodeURIComponent(q)}`);
    } catch {
      return;
    }
    if (myToken !== token) return;
    results.innerHTML = "";
    // Same entry_type only — the server rejects a mismatched link anyway,
    // this just keeps the picker from offering options that would fail.
    const candidates = data.results.filter(
      (r) => r.entry_id !== entryId && r.entry_type === entryType && !excludeIds.has(r.entry_id)
    );
    if (!candidates.length) {
      results.appendChild(el("li", { className: "merge-picker-empty text-base-content/48 text-[12px] py-1.5 px-1", text: "No matches." }));
      return;
    }
    for (const r of candidates) {
      results.appendChild(
        el("li", {}, [
          el("button", {
            className: "merge-picker-option block w-full text-left bg-transparent border-0 border-b border-b-base-300 py-2 px-1 cursor-pointer text-[13px] hover:bg-(--paper-deeper)",
            type: "button",
            text: `${catalogNo(r.entry_id)} — ${r.title || "(untitled)"}`,
            onclick: async () => {
              try {
                await postJson("/api/relations/link", { a: entryId, b: r.entry_id });
                refreshAfterEdit(entryId);
              } catch (err) {
                showError(err.message);
              }
            },
          }),
        ])
      );
    }
  }

  input.focus();
}

export function buildPlayCta(entryId, title, sources) {
  const playing = Player.isPlayingEntry(entryId);
  const iconEl = el("span", { className: "play-cta-icon text-[13px]" });
  iconEl.innerHTML = svgIcon(playing ? "pause" : "play", 13);
  const btn = el(
    "button",
    {
      id: "play-cta",
      className: "btn btn-primary play-cta" + (playing ? " is-playing" : ""),
      type: "button",
      "data-entry-id": String(entryId),
      onclick: () => {
        if (Player.isPlayingEntry(entryId)) {
          Player.togglePlay();
        } else {
          playStandalone(entryId, title, sources);
        }
      },
    },
    [iconEl, el("span", { className: "play-cta-label", text: playing ? "Playing" : "Play" })]
  );
  const queueIconEl = el("span", { className: "queue-cta-icon" });
  queueIconEl.innerHTML = svgIcon("plus", 12);
  const queueBtn = el(
    "button",
    {
      className: "btn btn-sm queue-cta",
      type: "button",
      "aria-label": "Add to queue",
      onclick: () => queueTrack(entryId, title),
    },
    [queueIconEl, el("span", { text: "Queue" })]
  );
  const row = el("div", { className: "play-cta-row flex items-center gap-3 mt-1 mr-0 mb-7 ml-0 [.find-cta_&]:m-0 [.entry-actions_&]:m-0 [.entry-actions_&]:flex-wrap [.entry-actions_&]:gap-2.5" }, [btn, queueBtn]);
  if (sources.length > 1) {
    const providers = [...new Set(sortByProviderPreference(sources).map((s) => providerLabel(s.provider)))];
    row.appendChild(el("span", { className: "play-cta-hint font-sans text-[11px] text-base-content/68 [.entry-actions_&]:text-[12.5px] [.entry-actions_&]:ml-1", text: providers.join(" · ") }));
  }
  return row;
}

// A track with nothing to play: where its play button would be, a way to
// find it a source (`Player.openFinder`, in a panel of its own since the
// dock only shows while something plays). Attaching one swaps this for
// the play button and starts the track.
export function buildFindCta(entry) {
  const entryId = entry.entry_id;
  const panel = el("div", { className: "player-dock-find entry-find", hidden: true });
  const find = () =>
    Player.openFinder({
      entryId,
      title: entry.title,
      artist: entry.editions?.find((ed) => ed.is_current)?.artists?.[0] ?? null,
      host: panel,
      onAttached: async () => {
        playStandalone(entryId, entry.title);
        if (S.activeId !== entryId || !wrap.isConnected) return;
        const playable = await api(`/api/entries/${entryId}/playable-sources`).catch(() => ({ sources: [] }));
        if (S.activeId !== entryId || !wrap.isConnected) return;
        if (playable.sources.length) wrap.replaceWith(buildPlayCta(entryId, entry.title, playable.sources));
        refreshAfterEdit(entryId);
      },
    });
  const iconEl = el("span", { className: "play-cta-icon text-[13px]" });
  iconEl.innerHTML = svgIcon("search", 13);
  const wrap = el("div", { className: "find-cta mt-1 mr-0 mb-7 ml-0 [.entry-actions_&]:m-0 [.entry-actions_&]:flex-wrap [.entry-actions_&]:gap-2.5" }, [
    el("div", { className: "play-cta-row flex items-center gap-3 mt-1 mr-0 mb-7 ml-0 [.find-cta_&]:m-0 [.entry-actions_&]:m-0 [.entry-actions_&]:flex-wrap [.entry-actions_&]:gap-2.5" }, [
      el("button", { className: "btn btn-primary play-cta find-cta-btn bg-transparent text-base-content border border-dashed border-base-content/68", type: "button", onclick: find }, [
        iconEl,
        el("span", { className: "play-cta-label", text: "Find source" }),
      ]),
      el("span", { className: "play-cta-hint font-sans text-[11px] text-base-content/68 [.entry-actions_&]:text-[12.5px] [.entry-actions_&]:ml-1", text: "Nothing to play yet: search YouTube Music and Spotify" }),
    ]),
    panel,
  ]);
  return wrap;
}
