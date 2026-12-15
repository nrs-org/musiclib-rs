// @ts-check
import { Backend } from "./backend.js";
import { S } from "./state.js";
import { api, setStatus } from "./api.js";
import { artBox } from "./art.js";
import { plural } from "./artist.js";
import { nameEditor } from "./entry-edit.js";
import { viewEntry } from "./entry-view.js";
import { svgIcon } from "./icons.js";
import { setMode } from "./modes.js";
import { Player } from "./player.js";
import { playbackCommand, queueItem } from "./queue.js";
import { el } from "./util.js";

// ---------- playlists: named track lists kept in the library ----------
//
// Saved lists, not queues (playlists.rs): playing one sends its playable
// items as an ordinary `set_queue`, with a `context` the bar shows as
// "from <playlist>". The server resolves each item to the entry its
// anchor source is in now, so an item comes back `entry_id: null` once
// that source has left the library; it keeps its old title.
export const Playlists = (() => {
  const viewEl = document.getElementById("view-playlists");
  // The playlist page on screen (or last shown), for the mode switcher
  // to return to and for adds to refresh.
  let shownId = null;
  let picker = null;
  // Reorders go out one at a time, so the last one sent is the one kept.
  let saving = Promise.resolve();

  async function send(method, path, payload) {
    const res = await fetch(Backend.url(path), {
      method,
      headers: { "Content-Type": "application/json" },
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    if (!res.ok) {
      let message = res.statusText;
      try {
        message = (await res.json()).message || message;
      } catch {}
      throw new Error(message || `request failed (${res.status})`);
    }
    return res.json();
  }

  const list = async () => (await api("/api/playlists")).playlists;
  const create = (name) => send("POST", "/api/playlists", { name });

  function setPath(path, push) {
    if (push && location.pathname !== path) history.pushState({}, "", path);
    else history.replaceState({}, "", path);
  }

  function plainClick(e) {
    return e.button === 0 && !e.ctrlKey && !e.metaKey && !e.shiftKey && !e.altKey;
  }

  // Adds `entryIds` to `pl`; returns a line saying what happened.
  async function addTo(pl, entryIds) {
    const r = await send("POST", `/api/playlists/${pl.id}/items`, { entry_ids: entryIds });
    if (shownId === pl.id && S.currentMode === "playlists") show(pl.id, { push: false, enter: false });
    const name = `"${pl.name}"`;
    if (entryIds.length === 1) {
      if (r.added.length) return `Added to ${name}.`;
      if (r.duplicates.length) return `Already in ${name}.`;
      return `Couldn't add that to ${name}.`;
    }
    const parts = [`Added ${plural(r.added.length, "track")} to ${name}`];
    if (r.duplicates.length) parts.push(`${r.duplicates.length} already there`);
    if (r.missing.length) parts.push(`${r.missing.length} couldn't be added`);
    return parts.join(", ") + ".";
  }

  // ---------- "Add to playlist" popover ----------

  function closePicker({ refocus = false } = {}) {
    if (!picker) return;
    const { menu, opener } = picker;
    picker = null;
    menu.remove();
    document.removeEventListener("pointerdown", onOutside, true);
    document.removeEventListener("keydown", onPickerKey, true);
    document.removeEventListener("scroll", onScroll, true);
    opener.setAttribute("aria-expanded", "false");
    if (refocus && opener.isConnected) opener.focus();
  }

  function onOutside(e) {
    if (picker && !picker.menu.contains(e.target) && !picker.opener.contains(e.target)) closePicker();
  }

  function onPickerKey(e) {
    if (e.key === "Escape") {
      e.preventDefault();
      closePicker({ refocus: true });
    }
  }

  // Follows its button as the page scrolls; closes once that's out of view.
  function onScroll(e) {
    if (!picker || picker.menu.contains(e.target)) return;
    const r = picker.opener.getBoundingClientRect();
    if (r.bottom < 0 || r.top > window.innerHeight) closePicker();
    else place(picker.menu, picker.opener);
  }

  // Under `opener` (above it when there's no room), inside the window
  // and clear of the player bar.
  function place(menu, opener) {
    const r = opener.getBoundingClientRect();
    const bottom = window.innerHeight - 8 - (document.body.classList.contains("has-player") ? 84 : 0);
    const left = Math.min(Math.max(8, r.right - menu.offsetWidth), window.innerWidth - menu.offsetWidth - 8);
    const below = r.bottom + 6;
    const top = below + menu.offsetHeight > bottom ? Math.max(8, r.top - menu.offsetHeight - 6) : below;
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;
  }

  async function pick(opener, entryIds) {
    if (picker?.opener === opener) {
      closePicker();
      return;
    }
    closePicker();
    const listEl = el("div", { className: "playlist-picker-list" }, [
      el("p", { className: "playlist-picker-note", text: "Loading…" }),
    ]);
    const input = el("input", {
      type: "text",
      className: "rename-input",
      placeholder: "New playlist",
      "aria-label": "New playlist name",
      autocomplete: "off",
      spellcheck: "false",
    });
    const status = el("p", { className: "playlist-picker-note", role: "status" });
    const form = el("form", { className: "playlist-picker-new" }, [
      input,
      el("button", { type: "submit", className: "btn btn-sm btn-outline", text: "Create" }),
    ]);
    const menu = el("div", { className: "playlist-picker", role: "dialog", "aria-label": "Add to playlist" }, [
      el("p", {
        className: "playlist-picker-label",
        text: entryIds.length === 1 ? "Add to playlist" : `Add ${plural(entryIds.length, "track")} to`,
      }),
      listEl,
      form,
      status,
    ]);

    async function choose(pl) {
      closePicker({ refocus: true });
      try {
        setStatus(await addTo(pl, entryIds));
      } catch (err) {
        setStatus(err.message);
      }
    }

    form.onsubmit = async (e) => {
      e.preventDefault();
      const name = input.value.trim();
      if (!name) return;
      try {
        await choose(await create(name));
      } catch (err) {
        status.textContent = err.message;
      }
    };

    picker = { menu, opener };
    opener.setAttribute("aria-expanded", "true");
    document.body.appendChild(menu);
    place(menu, opener);
    document.addEventListener("pointerdown", onOutside, true);
    document.addEventListener("keydown", onPickerKey, true);
    document.addEventListener("scroll", onScroll, true);

    let playlists = [];
    try {
      playlists = await list();
    } catch (err) {
      status.textContent = err.message;
    }
    if (picker?.menu !== menu) return;
    listEl.replaceChildren(
      ...(playlists.length
        ? playlists.map((pl) =>
            el("button", { type: "button", className: "playlist-picker-item", onclick: () => choose(pl) }, [
              el("span", { className: "playlist-picker-name", text: pl.name }),
              el("span", { className: "playlist-picker-count", text: String(pl.item_count) }),
            ])
          )
        : [el("p", { className: "playlist-picker-note", text: "No playlists yet." })])
    );
    place(menu, opener);
    (listEl.querySelector("button") || input).focus();
  }

  // A button that opens the picker for `entryIds()`: an icon, and `text`
  // after it if given.
  function addButton(className, label, entryIds, text) {
    const btn = el("button", {
      className,
      type: "button",
      "aria-label": label,
      title: label,
      "aria-haspopup": "dialog",
      "aria-expanded": "false",
    });
    btn.innerHTML = svgIcon("list-plus", 13);
    if (text) btn.appendChild(el("span", { text }));
    btn.onclick = (e) => {
      e.stopPropagation();
      pick(btn, entryIds());
    };
    return btn;
  }

  // ---------- the index ----------

  // `quiet`: the index is already on screen (coming back to the tab), so
  // keep it there while the list reloads, and swap the fresh copy in after.
  async function showIndex({ push = true, quiet = false } = {}) {
    shownId = null;
    setPath("/playlists", push);
    setMode("playlists");
    const prev = viewEl.firstChild;
    const page = el("div", { className: "detail playlists-index" + (quiet ? "" : " enter") });
    if (!quiet) viewEl.replaceChildren(page);
    const mounted = () => viewEl.firstChild === (quiet ? prev : page);
    const finish = () => { if (quiet && mounted()) viewEl.replaceChildren(page); };
    page.appendChild(el("h1", { className: "page-title", text: "Playlists" }));

    const input = el("input", {
      type: "text",
      className: "rename-input",
      placeholder: "New playlist name",
      "aria-label": "New playlist name",
      autocomplete: "off",
      spellcheck: "false",
    });
    const status = el("span", { className: "rename-status", role: "status" });
    const form = el("form", { className: "playlist-new" }, [
      input,
      el("button", { type: "submit", className: "btn btn-sm btn-outline", text: "Create playlist" }),
      status,
    ]);
    form.onsubmit = async (e) => {
      e.preventDefault();
      const name = input.value.trim();
      if (!name) {
        input.focus();
        return;
      }
      try {
        show((await create(name)).id);
      } catch (err) {
        status.textContent = err.message;
      }
    };
    page.appendChild(form);

    let playlists;
    try {
      playlists = await list();
    } catch (err) {
      page.appendChild(el("p", { className: "note", text: err.message }));
      finish();
      return;
    }
    if (!mounted()) return;
    if (!playlists.length) {
      page.appendChild(
        el("p", {
          className: "note",
          text: "No playlists yet. Name one above, or add a track to a new one from its add-to-playlist button.",
        })
      );
      finish();
      return;
    }
    page.appendChild(
      el(
        "ul",
        { className: "playlist-index" },
        playlists.map((pl) =>
          el("li", {}, [
            el(
              "a",
              {
                className: "playlist-index-row",
                href: `/playlists/${pl.id}`,
                onclick: (e) => {
                  if (!plainClick(e)) return;
                  e.preventDefault();
                  show(pl.id);
                },
              },
              [
                el("span", { className: "playlist-index-name", text: pl.name }),
                el("span", {
                  className: "playlist-index-meta",
                  text: `${plural(pl.item_count, "track")} · changed ${changedText(pl.updated_at)}`,
                }),
              ]
            ),
          ])
        )
      )
    );
    finish();
  }

  function changedText(unix) {
    const d = new Date(unix * 1000);
    const today = new Date();
    if (d.toDateString() === today.toDateString()) return "today";
    return d.toLocaleDateString(undefined, {
      year: d.getFullYear() === today.getFullYear() ? undefined : "numeric",
      month: "short",
      day: "numeric",
    });
  }

  // ---------- one playlist ----------

  async function show(id, { push = true, enter = true } = {}) {
    shownId = id;
    setPath(`/playlists/${id}`, push);
    setMode("playlists");
    let pl;
    try {
      pl = await api(`/api/playlists/${id}`);
    } catch (err) {
      if (shownId !== id) return;
      const gone = err.message === "no such resource";
      viewEl.replaceChildren(
        el("div", { className: "detail" }, [
          el("p", { className: "note", text: gone ? "This playlist doesn't exist anymore." : err.message }),
          indexLink(),
        ])
      );
      return;
    }
    if (shownId !== id || S.currentMode !== "playlists") return;
    render(pl, enter);
  }

  function indexLink() {
    return el("a", {
      className: "playlist-back",
      href: "/playlists",
      text: "← All playlists",
      onclick: (e) => {
        if (!plainClick(e)) return;
        e.preventDefault();
        showIndex();
      },
    });
  }

  function play(pl, { from = null, shuffle } = {}) {
    const playable = pl.items.filter((i) => i.playable && i.entry_id != null);
    if (!playable.length) return;
    let start = from == null ? 0 : Math.max(0, playable.findIndex((i) => i.item_id === from));
    if (shuffle) start = Math.floor(Math.random() * playable.length);
    playbackCommand({
      type: "set_queue",
      items: playable.map(queueItem),
      start_index: start,
      shuffle,
      context: { kind: "playlist", id: pl.id, name: pl.name },
    });
  }

  function render(pl, enter) {
    const scroller = viewEl.closest("main");
    const scrollTop = scroller?.scrollTop ?? 0;
    const page = el("div", { className: "detail playlist-page" + (enter ? " enter" : "") });
    page.appendChild(el("div", { className: "card-kicker" }, [indexLink(), el("span", { text: "Playlist" })]));
    const titleEl = el("h1", { className: "card-title", text: pl.name });
    page.appendChild(titleEl);
    page.appendChild(
      nameEditor({
        label: "rename",
        className: "card-rename",
        value: pl.name,
        aliases: [],
        renamed: false,
        resetLabel: "",
        onSave: async (name) => {
          if (!name) throw new Error("A playlist needs a name.");
          const next = await send("PATCH", `/api/playlists/${pl.id}`, { name });
          pl.name = next.name;
          titleEl.textContent = next.name;
          return { value: next.name, aliases: [], renamed: false };
        },
      })
    );
    const metaEl = el("p", { className: "card-meta" });
    page.appendChild(metaEl);

    const playIcon = el("span", { className: "play-cta-icon" });
    playIcon.innerHTML = svgIcon("play", 13);
    const playBtn = el("button", { className: "btn btn-primary play-cta", type: "button", onclick: () => play(pl) }, [
      playIcon,
      el("span", { text: "Play" }),
    ]);
    const shuffleIcon = el("span", { className: "queue-cta-icon" });
    shuffleIcon.innerHTML = svgIcon("shuffle", 12);
    const shuffleBtn = el(
      "button",
      { className: "btn btn-sm btn-outline queue-cta", type: "button", onclick: () => play(pl, { shuffle: true }) },
      [shuffleIcon, el("span", { text: "Shuffle" })]
    );
    const deleteBtn = el("button", { className: "btn btn-sm btn-outline playlist-delete", type: "button", text: "Delete" });
    let armed = null;
    deleteBtn.onclick = async () => {
      if (!armed) {
        deleteBtn.textContent = "Click again to delete";
        deleteBtn.classList.add("is-armed");
        armed = setTimeout(() => {
          armed = null;
          deleteBtn.textContent = "Delete";
          deleteBtn.classList.remove("is-armed");
        }, 4000);
        return;
      }
      clearTimeout(armed);
      deleteBtn.disabled = true;
      try {
        await send("DELETE", `/api/playlists/${pl.id}`);
        setStatus(`Deleted "${pl.name}".`);
        showIndex();
      } catch (err) {
        setStatus(err.message);
        deleteBtn.disabled = false;
      }
    };
    page.appendChild(el("div", { className: "play-cta-row" }, [playBtn, shuffleBtn, deleteBtn]));

    const ul = el("ul", { className: "manifest playlist-items" });
    function update() {
      const unplayable = pl.items.filter((i) => !i.playable).length;
      metaEl.textContent = [
        plural(pl.items.length, "track"),
        unplayable ? `${unplayable} can't play` : null,
      ]
        .filter(Boolean)
        .join(" · ");
      playBtn.disabled = shuffleBtn.disabled = pl.items.length === unplayable;
      [...ul.children].forEach((li, i) => {
        li.querySelector(".manifest-no").textContent = String(i + 1);
      });
    }

    function commitOrder() {
      const ids = [...ul.children].map((li) => Number(li.dataset.itemId));
      if (ids.every((id, i) => id === pl.items[i].item_id)) return;
      const byId = new Map(pl.items.map((i) => [i.item_id, i]));
      pl.items = ids.map((id) => byId.get(id));
      update();
      saving = saving
        .then(() => send("PUT", `/api/playlists/${pl.id}/order`, { item_ids: ids }))
        .catch((err) => {
          setStatus(`Couldn't save the new order: ${err.message}`);
          if (shownId === pl.id) show(pl.id, { push: false, enter: false });
        });
    }

    let dragging = null;
    ul.addEventListener("dragover", (e) => {
      if (!dragging) return;
      e.preventDefault();
      const target = e.target.closest?.("li");
      if (!target || target === dragging || target.parentNode !== ul) return;
      const r = target.getBoundingClientRect();
      ul.insertBefore(dragging, e.clientY > r.top + r.height / 2 ? target.nextSibling : target);
    });
    ul.addEventListener("drop", (e) => e.preventDefault());

    for (const item of pl.items) {
      const title = item.title || "(untitled)";
      const playing = item.entry_id != null && Player.isPlayingEntry(item.entry_id);
      const playIcon = el("span", { className: "manifest-play-icon" });
      playIcon.innerHTML = svgIcon(playing ? "pause" : "play", 12);
      const removeIcon = el("span", { className: "playlist-remove-icon" });
      removeIcon.innerHTML = svgIcon("x", 12);
      const grip = el("button", {
        className: "playlist-grip",
        type: "button",
        "aria-label": `Move ${title} (arrow keys)`,
        title: "Drag, or use the arrow keys, to move",
      });
      grip.innerHTML = svgIcon("grip", 12);
      const li = el("li", { "data-item-id": String(item.item_id) }, [
        el(
          "div",
          {
            className: "manifest-row playlist-row" + (playing ? " is-playing" : ""),
            "data-entry-id": item.entry_id == null ? null : String(item.entry_id),
            "data-dim": item.playable ? null : "",
          },
          [
            grip,
            el("span", { className: "manifest-no" }),
            el(
              "button",
              {
                className: "manifest-play",
                type: "button",
                disabled: !item.playable,
                "aria-label": playing ? "Pause" : "Play",
                onclick: item.playable
                  ? () => {
                      if (Player.isPlayingEntry(item.entry_id)) Player.togglePlay();
                      else play(pl, { from: item.item_id });
                    }
                  : null,
              },
              [playIcon]
            ),
            artBox(item.entry_id, "track-thumb", item.title),
            el("div", { className: "playlist-row-text" }, [
              item.entry_id == null
                ? el("span", { className: "manifest-title", text: title })
                : el("button", {
                    className: "manifest-title",
                    type: "button",
                    text: title,
                    onclick: () => viewEntry(item.entry_id),
                  }),
              el("span", {
                className: "playlist-row-sub",
                text: item.entry_id == null ? "No longer in the library" : item.artists.join(", "),
              }),
            ]),
            el(
              "button",
              {
                className: "manifest-queue",
                type: "button",
                "aria-label": `Remove ${title} from the playlist`,
                title: "Remove from the playlist",
                onclick: async () => {
                  try {
                    await saving;
                    await send("DELETE", `/api/playlists/${pl.id}/items/${item.item_id}`);
                  } catch (err) {
                    setStatus(err.message);
                    return;
                  }
                  const next = li.nextElementSibling || li.previousElementSibling;
                  li.remove();
                  pl.items = pl.items.filter((i) => i !== item);
                  update();
                  next?.querySelector(".manifest-queue")?.focus();
                },
              },
              [removeIcon]
            ),
          ]
        ),
      ]);

      grip.addEventListener("pointerdown", () => (li.draggable = true));
      grip.addEventListener("pointerup", () => (li.draggable = false));
      li.addEventListener("dragstart", (e) => {
        dragging = li;
        e.dataTransfer.effectAllowed = "move";
        e.dataTransfer.setData("text/plain", title);
        li.classList.add("is-dragging");
      });
      li.addEventListener("dragend", () => {
        dragging = null;
        li.draggable = false;
        li.classList.remove("is-dragging");
        commitOrder();
      });
      grip.addEventListener("keydown", (e) => {
        const up = e.key === "ArrowUp";
        if (!up && e.key !== "ArrowDown") return;
        e.preventDefault();
        const other = up ? li.previousElementSibling : li.nextElementSibling;
        if (!other) return;
        ul.insertBefore(li, up ? other : other.nextSibling);
        grip.focus();
        commitOrder();
      });
      ul.appendChild(li);
    }

    if (pl.items.length) {
      page.appendChild(ul);
    } else {
      page.appendChild(
        el("p", {
          className: "note",
          text: "Nothing here yet. Use the add-to-playlist button on a track, or on a release's tracklist.",
        })
      );
    }
    update();
    viewEl.replaceChildren(page);
    if (!enter && scroller) scroller.scrollTop = scrollTop;
  }

  return {
    showIndex,
    show,
    addButton,
    // The mode switcher: back to the playlist last shown, else the index.
    open: () =>
      shownId == null
        ? showIndex({ quiet: !!viewEl.querySelector(".playlists-index") })
        : show(shownId, { enter: false }),
  };
})();
