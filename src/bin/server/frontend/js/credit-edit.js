// @ts-check
import { api, catalogNo, postJson } from "./api.js";
import { SOURCE_LABEL, shortSourceId } from "./entry-sources.js";
import { el } from "./util.js";

// ---------- the credit editor: hide what a source gets wrong, add what none says ----------
//
// The PC's server only (`Server.creditEdits`). Hidden credits stay listed,
// greyed out, so hiding one can always be undone.

/** @typedef {{ source: string, identifier: string }} Pair */
/** @typedef {{ artist_id: number, name: string, roles: string[], main_artist: boolean, manual: boolean, hidden: boolean, inherited: boolean, providers: string[], credits: object[] }} CreditItem */

const MAIN_ARTIST = "listed_artist";

// The roles to pick from, as the server stores them.
const ROLES = [
  [MAIN_ARTIST, "Main artist"],
  ["vocal", "Vocals"],
  ["composer", "Composer"],
  ["lyricist", "Lyricist"],
  ["arranger", "Arranger"],
  ["instrument", "Instrument"],
  ["illustration", "Illustration"],
];

const HEADING = "section-label font-sans text-[11px] font-medium tracking-[0] normal-case text-base-content/48 mt-3 mr-0 mb-1.5 ml-0 pb-1 border-b border-b-base-300";
const FAINT = "font-sans text-[11px] text-base-content/68";

function sourceLabel(/** @type {string} */ source) {
  return SOURCE_LABEL[source] || source;
}

/**
 * @param {number} entryId
 * @param {{ link: (id: number, text: string, className: string) => HTMLElement, roleLabel: (role: string) => string, onChange: (credits: any) => void }} options
 *   `onChange` gets the entry's credits after an edit.
 */
export function creditEditor(entryId, { link, roleLabel, onChange }) {
  const list = el("ul", { className: "list-none m-0 p-0" }, [el("li", { className: FAINT, text: "Loading…" })]);
  const status = el("p", { className: `credit-status ${FAINT} my-1.5 min-h-4`, role: "status" });
  const add = addForm();
  const root = el("div", { className: "credit-editor" }, [
    el("h2", { className: HEADING, text: "Hide or add credits" }),
    list,
    add.root,
    status,
  ]);
  let busy = false;
  let loaded = false;

  async function load() {
    if (loaded) return;
    try {
      render(await api(`/api/entries/${entryId}/credits/edits`));
      loaded = true;
    } catch (err) {
      list.replaceChildren(el("li", { className: FAINT, text: err.message }));
    }
  }

  /** @returns {Promise<boolean>} */
  async function send(/** @type {string} */ action, /** @type {object} */ body, /** @type {string} */ done) {
    if (busy) return false;
    busy = true;
    status.textContent = "Saving…";
    try {
      const next = await postJson(`/api/entries/${entryId}/credits/${action}`, body);
      render(next.edits);
      status.textContent = done;
      onChange(next);
      return true;
    } catch (err) {
      status.textContent = err.message;
      return false;
    } finally {
      busy = false;
    }
  }

  function itemLabel(/** @type {CreditItem} */ item) {
    if (!item.roles.length) return "Credited";
    return item.roles
      .map((role) => (role === MAIN_ARTIST ? (item.main_artist ? "Main artist" : "Listed artist") : roleLabel(role)))
      .join(", ");
  }

  function row(/** @type {CreditItem} */ item) {
    const label = itemLabel(item);
    const action = item.manual ? "Remove" : item.hidden ? "Undo" : "Hide";
    const button = el("button", {
      className: "btn btn-xs max-[560px]:btn-sm",
      type: "button",
      text: action,
      "aria-label": `${action}: ${item.name}, ${label}`,
      onclick: async () => {
        const index = [...list.children].indexOf(li);
        const ok = item.manual
          ? await send("remove", { credits: item.credits }, `Removed ${item.name}, ${label}.`)
          : await send("hide", { credits: item.credits, hidden: !item.hidden }, item.hidden ? `Showing ${item.name}, ${label} again.` : `Hid ${item.name}, ${label}.`);
        // The row was drawn anew: keep a keyboard user where they were.
        if (ok) (list.children[Math.min(index, list.children.length - 1)]?.querySelector("button") ?? add.root.querySelector("button"))?.focus();
      },
    });
    const from = item.inherited ? "from the original" : item.providers.map(sourceLabel).join(", ");
    const note = item.manual ? "added by you" : from + (item.hidden ? " · hidden" : "");
    const li = el("li", { className: "credit-item flex items-center justify-between gap-3 py-1.5 border-b border-b-base-300", "data-hidden": String(item.hidden) }, [
      el("div", { className: `min-w-0 flex flex-wrap items-baseline gap-x-2.5 gap-y-0.5 [overflow-wrap:anywhere]${item.hidden ? " opacity-50" : ""}` }, [
        link(item.artist_id, item.name, `credit-name${item.hidden ? " line-through" : ""}`),
        el("span", { className: "text-[12px]", text: label }),
        el("span", { className: FAINT, text: note }),
      ]),
      button,
    ]);
    return li;
  }

  function render(/** @type {{ items: CreditItem[], targets: Pair[] }} */ edits) {
    list.replaceChildren(...edits.items.map(row));
    if (!edits.items.length) list.appendChild(el("li", { className: FAINT, text: "No credits yet." }));
    add.setTargets(edits.targets);
  }

  function addForm() {
    /** @type {Pair[]} */
    let targets = [];
    const open = el("button", { className: "btn btn-sm mt-2 [&[hidden]]:hidden", type: "button", text: "Add a credit", onclick: () => toggle(true) });
    const role = /** @type {HTMLSelectElement} */ (
      el("select", { className: "w-full [&[hidden]]:hidden", "aria-label": "Role", onchange: sync }, [
        ...ROLES.map(([value, text]) => el("option", { value, text })),
        el("option", { value: "", text: "Other…" }),
      ])
    );
    const other = /** @type {HTMLInputElement} */ (
      el("input", { type: "text", className: "w-full [&[hidden]]:hidden", placeholder: "Role, e.g. mix", "aria-label": "Other role", maxlength: "100", autocomplete: "off" })
    );
    const target = /** @type {HTMLSelectElement} */ (el("select", { className: "w-full [&[hidden]]:hidden", "aria-label": "Source to credit on" }));
    const search = /** @type {HTMLInputElement} */ (
      el("input", { type: "search", className: "w-full", placeholder: "Search artists in the library…", "aria-label": "Artist", autocomplete: "off", spellcheck: "false" })
    );
    const results = el("ul", { className: "merge-picker-results list-none m-0 p-0 max-h-[220px] overflow-y-auto" });
    const close = el("button", { className: "btn btn-sm btn-ghost", type: "button", text: "Done", onclick: () => toggle(false) });
    const form = el("div", { className: "credit-add [&[hidden]]:hidden flex flex-col gap-2 border border-base-300 bg-base-200 p-2.5 mt-2", hidden: true }, [
      el("div", { className: "grid grid-cols-[repeat(auto-fit,_minmax(min(100%,_180px),_1fr))] gap-2" }, [role, other, target]),
      search,
      results,
      el("div", {}, [close]),
    ]);
    form.addEventListener("keydown", (e) => {
      if (e.key === "Escape") {
        e.preventDefault();
        toggle(false);
      }
    });

    function toggle(/** @type {boolean} */ shown) {
      form.hidden = !shown;
      open.hidden = shown;
      (shown ? search : open).focus();
    }

    function sync() {
      other.hidden = !!role.value;
    }

    function setTargets(/** @type {Pair[]} */ next) {
      const chosen = target.value;
      targets = next;
      target.replaceChildren(
        ...next.map((t, i) => el("option", { value: String(i), text: `on ${sourceLabel(t.source)} · ${shortSourceId(t.identifier)}`, title: t.identifier }))
      );
      if (chosen && Number(chosen) < next.length) target.value = chosen;
      target.hidden = next.length < 2;
    }

    let token = 0;
    let debounce = 0;
    search.addEventListener("input", () => {
      clearTimeout(debounce);
      debounce = window.setTimeout(find, 200);
    });

    async function find() {
      const q = search.value.trim();
      const mine = ++token;
      if (!q) {
        results.replaceChildren();
        return;
      }
      let data;
      try {
        data = await api(`/api/library/search?type=artist&q=${encodeURIComponent(q)}`);
      } catch (err) {
        if (mine === token) status.textContent = err.message;
        return;
      }
      if (mine !== token) return;
      const artists = data.results.filter((r) => r.entry_type === "artist");
      results.replaceChildren(
        ...artists.map((r) =>
          el("li", {}, [
            el("button", {
              className: "merge-picker-option block w-full text-left bg-transparent border-0 border-b border-b-base-300 py-2 px-1 cursor-pointer text-[13px] hover:bg-(--paper-deeper)",
              type: "button",
              text: `${catalogNo(r.entry_id)} — ${r.title || "(untitled)"}`,
              onclick: () => pick(r.entry_id, r.title || "(untitled)"),
            }),
          ])
        )
      );
      if (!artists.length) results.appendChild(el("li", { className: "text-base-content/48 text-[12px] py-1.5 px-1", text: "No matches." }));
    }

    // The form stays open: the same artist often has a second role.
    async function pick(/** @type {number} */ artistId, /** @type {string} */ name) {
      const as = role.value || other.value.trim();
      if (!as) {
        status.textContent = "Type the role first.";
        other.focus();
        return;
      }
      const on = targets[Number(target.value)];
      const label = role.value ? role.selectedOptions[0].text : as;
      await send("add", { artist_id: artistId, role: as, target: on ? [on.source, on.identifier] : null }, `Added ${name}, ${label}.`);
    }

    sync();
    return { root: el("div", {}, [open, form]), setTargets };
  }

  return { root, load };
}
