// @ts-check
import { S } from "./state.js";
import { api, catalogNo, friendlyDate, friendlyType, postJson } from "./api.js";
import { providerLabel } from "./consts.js";
import { fillEditionList } from "./editions.js";
import { fillSources } from "./entry-sources.js";
import { viewEntry } from "./entry-view.js";
import { connectionControls, graphEditor } from "./graph.js";
import { svgIcon } from "./icons.js";
import { Player } from "./player.js";
import { sortByProviderPreference } from "./prefs.js";
import { playStandalone, queueTrack } from "./queue.js";
import { refreshSearchIfActive } from "./search.js";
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
  const root = el("div", { className: `rename ${className || ""}` });
  const toggle = el("button", { className: "btn btn-xs btn-ghost rename-toggle", type: "button", text: label });
  const mark = el("span", { className: "rename-mark", text: "renamed" });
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
      className: "rename-input",
      "aria-label": "Name",
      spellcheck: "false",
      autocomplete: "off",
    });
    input.value = state.value;
    const chips = state.aliases.map((alias) =>
      el("button", {
        type: "button",
        className: "rename-alias",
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

    const status = el("span", { className: "rename-status", role: "status" });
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
    const saveBtn = el("button", { type: "button", className: "btn btn-sm btn-outline", text: "Save", onclick: () => save(input.value.trim() || null) });
    buttons.push(saveBtn);
    if (state.renamed) {
      buttons.push(el("button", { type: "button", className: "btn btn-sm btn-outline", text: resetLabel, onclick: () => save(null) }));
    }
    buttons.push(el("button", { type: "button", className: "btn btn-sm btn-outline", text: "Cancel", onclick: close }));

    form = el("div", { className: "rename-form" }, [
      input,
      chips.length ? el("div", { className: "rename-aliases", role: "group", "aria-label": "Known names" }, chips) : null,
      el("div", { className: "rename-actions" }, [...buttons, status]),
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

export function fillRoleCredits(container, roles) {
  if (!container) return;
  container.replaceChildren();
  if (!roles || !roles.length) {
    container.hidden = true;
    return;
  }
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
  container.appendChild(el("h2", { className: "section-label", text: "Credits" }));
  const dl = el("dl", { className: "role-credit-list" });
  for (const [role, items] of grouped) {
    dl.appendChild(el("dt", { className: "role-credit-role", text: formatRoleLabel(role) }));
    const dd = el("dd", { className: "role-credit-people" });
    for (const item of items) {
      const link = entryLink(item.artist_id, item.name, "credit-name");
      const tipParts = [];
      if (item.artist_name && item.artist_name !== item.name) tipParts.push(item.artist_name);
      if (item.sources && item.sources.length) tipParts.push(item.sources.join(", "));
      if (tipParts.length) link.title = tipParts.join(" · ");
      const person = el("span", { className: "role-credit-person" }, [link]);
      if (item.attributes && item.attributes.length) {
        person.appendChild(el("span", { className: "role-credit-attr", text: `(${item.attributes.join(", ")})` }));
      }
      dd.appendChild(person);
    }
    dl.appendChild(dd);
  }
  container.appendChild(dl);
  container.hidden = false;
}

// The artists `entryId` credits, each a link to the artist with a rename
// for how this entry credits them, plus non-main role credits.
export async function loadCredits(entryId, container, byline, roleContainer) {
  let data;
  try {
    data = await api(`/api/entries/${entryId}/credits`);
  } catch {
    return;
  }
  if (S.activeId === entryId) {
    fillCredits(entryId, container, data.credits, byline, data.artist_credit, roleContainer);
    fillRoleCredits(roleContainer, data.roles);
  }
}

// `byline` (the card meta's "by …" span) gets the credited names as
// links plus a toggle for `container`, the rename editors, which stay
// closed until asked for.
export function fillCredits(entryId, container, credits, byline, artistCredit, roleContainer) {
  byline.replaceChildren();
  const line = artistCredit ?? credits.map((c) => ({ entry_id: c.artist_id, name: c.name }));
  if (line.length) {
    byline.appendChild(document.createTextNode("by "));
    line.forEach((c, i) => {
      byline.appendChild(entryLink(c.entry_id, c.name, "credit-name"));
      byline.appendChild(document.createTextNode(c.join_phrase ?? (i + 1 < line.length ? ", " : "")));
    });
    byline.appendChild(
      el("button", {
        className: "btn btn-xs btn-ghost rename-toggle byline-edit",
        type: "button",
        text: "edit credits",
        onclick: () => {
          container.hidden = !container.hidden;
        },
      })
    );
  }
  container.replaceChildren();
  if (!credits.length) {
    container.hidden = true;
    return;
  }
  container.appendChild(el("h2", { className: "section-label", text: "Credited artists" }));
  for (const c of credits) {
    const row = el("div", { className: "credit" }, [entryLink(c.artist_id, c.name, "credit-name")]);
    if (c.renamed) row.appendChild(el("span", { className: "credit-artist", text: c.artist_name }));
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
          fillRoleCredits(roleContainer, next.roles);
          return null;
        },
      })
    );
    container.appendChild(row);
  }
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
      className: "merge-picker-hint",
      text: "Pick a relation kind, then the other entry — reversible any time from that edge's details.",
    })
  );
  const connection = connectionControls((side) => (side === "a" ? "This entry" : "The picked entry"));
  host.appendChild(el("div", { className: "graph-detail-fields" }, connection.elements));
  const input = el("input", {
    type: "search",
    className: "merge-picker-input",
    placeholder: `Search ${friendlyType(entryType)}s…`,
  });
  const results = el("ul", { className: "merge-picker-results" });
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
      results.appendChild(el("li", { className: "merge-picker-empty", text: "No matches." }));
      return;
    }
    for (const r of candidates) {
      results.appendChild(
        el("li", {}, [
          el("button", {
            className: "merge-picker-option",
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
      className: "merge-picker-hint",
      text: "Pick the other entry it's a duplicate of — this links them softly, reversible any time.",
    })
  );
  const input = el("input", {
    type: "search",
    className: "merge-picker-input",
    placeholder: `Search ${friendlyType(entryType)}s…`,
  });
  const results = el("ul", { className: "merge-picker-results" });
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
      results.appendChild(el("li", { className: "merge-picker-empty", text: "No matches." }));
      return;
    }
    for (const r of candidates) {
      results.appendChild(
        el("li", {}, [
          el("button", {
            className: "merge-picker-option",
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
  const iconEl = el("span", { className: "play-cta-icon" });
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
      className: "btn btn-sm btn-outline queue-cta",
      type: "button",
      "aria-label": "Add to queue",
      onclick: () => queueTrack(entryId, title),
    },
    [queueIconEl, el("span", { text: "Queue" })]
  );
  const row = el("div", { className: "play-cta-row" }, [btn, queueBtn]);
  if (sources.length > 1) {
    const providers = [...new Set(sortByProviderPreference(sources).map((s) => providerLabel(s.provider)))];
    row.appendChild(el("span", { className: "play-cta-hint", text: providers.join(" · ") }));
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
  const iconEl = el("span", { className: "play-cta-icon" });
  iconEl.innerHTML = svgIcon("search", 13);
  const wrap = el("div", { className: "find-cta" }, [
    el("div", { className: "play-cta-row" }, [
      el("button", { className: "btn btn-primary play-cta find-cta-btn", type: "button", onclick: find }, [
        iconEl,
        el("span", { className: "play-cta-label", text: "Find source" }),
      ]),
      el("span", { className: "play-cta-hint", text: "Nothing to play yet: search YouTube Music and Spotify" }),
    ]),
    panel,
  ]);
  return wrap;
}
