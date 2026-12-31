// @ts-check
import { api, postJson } from "./api.js";
import { artBox } from "./art.js";
import { viewMaybeSameEl } from "./dom.js";
import { viewEntry } from "./entry-view.js";
import { setMode } from "./modes.js";
import { Server } from "./server.js";
import { el } from "./util.js";

// "Maybe the same?": two artists side by side, answered Same (a manual
// Link), Different (a manual Unlink, for good) or Skip, each with Undo
// (docs/artist-page-links.md).
export const MaybeSame = (() => {
  const PAGE = 10;
  const SOURCE_NAMES = {
    musicbrainz: "MusicBrainz",
    spotify: "Spotify",
    youtube: "YouTube",
    discogs: "Discogs",
    vocadb: "VocaDB",
    utaitedb: "UtaiteDB",
    touhoudb: "TouhouDB",
    nicovideo: "Niconico",
    soundcloud: "SoundCloud",
    apple_music: "Apple Music",
    deezer: "Deezer",
    tidal: "Tidal",
    lastfm: "Last.fm",
    vgmdb: "VGMdb",
    anisongdb: "AnisongDB",
    unknown_url: "Website",
  };

  /** Which visit is on screen: an older one's answers are dropped. */
  let visit = 0;

  function reason(item) {
    const e = item.evidence || {};
    const page = e.page ? e.page.replace(/^https?:\/\/(www\.)?/, "") : "a page";
    const songs = `${e.shared || 0} song${e.shared === 1 ? "" : "s"}`;
    switch (item.kind) {
      case "shared_page":
        return `MusicBrainz lists ${page} under several artists (${(e.artists || []).join(", ")}), so it was not joined by itself.`;
      case "two_artists":
        return `MusicBrainz lists ${page} under ${e.mb_name || "an artist"}, but joining would put two MusicBrainz artists together.`;
      case "linked_artists":
        return `${page} links these, but they are two MusicBrainz artists, so they were not joined.`;
      case "weak_relation":
        return `MusicBrainz links ${page} to ${e.mb_name || "an artist"} only as a page about them.`;
      case "removed_link":
        return `MusicBrainz lists ${page} under ${e.mb_name || "an artist"}, but a link between these was removed before.`;
      default:
        return `Both go by “${e.name || "one name"}” and share ${songs}.`;
    }
  }

  const badge = (text) => el("span", { className: "badge badge-sm badge-primary badge-soft", text });

  /** Copy and Google buttons for looking names up elsewhere. */
  function lookup(text, query, suffix = "") {
    const copy = el("button", {
      type: "button",
      className: "btn btn-xs",
      title: `Copy ${text}`,
      text: `Copy${suffix}`,
      onclick: async () => {
        let said = "Copied";
        try {
          await navigator.clipboard.writeText(text);
        } catch {
          said = "Couldn't copy";
        }
        copy.textContent = said;
        setTimeout(() => (copy.textContent = `Copy${suffix}`), 1500);
      },
    });
    const google = el("a", {
      className: "btn btn-xs",
      href: `https://www.google.com/search?q=${encodeURIComponent(query)}`,
      target: "_blank",
      rel: "noopener",
      title: `Search Google for ${query}`,
      text: `Google${suffix} ↗`,
    });
    return el("div", { className: "flex gap-1 flex-wrap" }, [copy, google]);
  }

  /** @param {boolean} sameName the two names match, so a song tells the searches apart */
  function side(s, sameName) {
    const name = s.name || `No. ${s.entry_id}`;
    const open = (event) => {
      event.preventDefault();
      history.pushState({ entryId: s.entry_id }, "", `/entry/${s.entry_id}`);
      viewEntry(s.entry_id, { push: false });
    };
    // One link per provider first, the rest folded away: a well-linked
    // artist has dozens.
    const seen = new Set();
    const first = [];
    const rest = [];
    const rank = (src) => (src.source === "unknown_url" ? 1 : 0);
    for (const src of [...s.sources].sort((x, y) => rank(x) - rank(y))) {
      (seen.has(src.source) || first.length >= 6 ? rest : first).push(src);
      seen.add(src.source);
    }
    const link = (src) => {
      const label = SOURCE_NAMES[src.source] || src.source;
      return /^https?:\/\//.test(src.identifier)
        ? el("a", { className: "badge badge-sm badge-outline link-hover", href: src.identifier, target: "_blank", rel: "noopener", title: src.identifier, text: `${label} ↗` })
        : el("span", { className: "badge badge-sm badge-ghost", title: src.identifier, text: label });
    };
    const sources = first.map(link);
    const others =
      rest.length &&
      el("details", { className: "maybe-more text-[12px]", "data-bare": "" }, [
        el("summary", { className: "cursor-pointer text-base-content/60", text: `${rest.length} more link${rest.length === 1 ? "" : "s"}` }),
        el("div", { className: "flex gap-1 flex-wrap mt-1" }, rest.map(link)),
      ]);
    return el("div", { className: "maybe-side self-start min-w-0 flex flex-col gap-2" }, [
      artBox(s.entry_id, "maybe-art w-full aspect-square max-w-40 rounded-box", name),
      el("a", { className: "link link-hover font-semibold text-[15px] leading-snug [overflow-wrap:anywhere]", href: `/entry/${s.entry_id}`, onclick: open, text: name }),
      lookup(name, sameName && s.songs[0] ? `${name} ${s.songs[0]}` : name),
      (s.followed || s.in_nrs) && el("div", { className: "flex gap-1 flex-wrap" }, [s.followed && badge("Followed"), s.in_nrs && badge("In NRS")]),
      el("div", { className: "flex gap-1 flex-wrap" }, sources),
      others || null,
      el("p", { className: "text-[12px] text-base-content/60 m-0", text: `${s.song_count} song${s.song_count === 1 ? "" : "s"}` }),
      el("ul", { className: "text-[12px] m-0 pl-0 list-none flex flex-col gap-0.5" }, s.songs.map((t) => el("li", { className: "[overflow-wrap:anywhere]", text: t }))),
    ]);
  }

  function card(item) {
    const reply = (answer) => ({ a: item.a, b: item.b, answer });
    const status = el("p", { className: "text-[13px] text-error m-0 empty:hidden", role: "status" });
    const body = el("div", { className: "flex flex-col gap-3" });
    const names = item.sides.map((s) => s.name || `No. ${s.entry_id}`);
    const sameName = names[0] === names[1];
    const send = async (path, answer, then) => {
      status.textContent = "";
      for (const b of body.querySelectorAll("button")) b.disabled = true;
      try {
        await postJson(path, reply(answer));
        then();
      } catch (e) {
        status.textContent = e.message;
        for (const b of body.querySelectorAll("button")) b.disabled = false;
      }
    };
    const done = (answer) => {
      const said = { same: "Linked", different: "Kept apart", skip: "Skipped" }[answer];
      body.replaceChildren(
        el("div", { className: "flex items-center justify-between gap-3 flex-wrap" }, [
          el("p", { className: "m-0 text-[13px] [overflow-wrap:anywhere]", text: `${said}: ${names[0]} and ${names[1]}` }),
          el("button", { type: "button", className: "btn btn-sm", text: "Undo", onclick: () => send("/api/maybe-same/undo", answer, ask) }),
        ])
      );
    };
    const button = (answer, text, cls) =>
      el("button", { type: "button", className: `btn ${cls}`, "data-answer": answer, text, onclick: () => send("/api/maybe-same/answer", answer, () => done(answer)) });
    const ask = () => {
      const shared = item.evidence?.examples || [];
      body.replaceChildren(
        el("p", { className: "text-[13px] m-0 [overflow-wrap:anywhere]", text: reason(item) }),
        el("div", { className: "grid grid-cols-2 gap-3 sm:gap-6" }, item.sides.map((s) => side(s, sameName))),
        sameName ? "" : lookup(names.join(" / "), names.map((n) => `"${n}"`).join(" "), " both"),
        shared.length ? el("p", { className: "text-[12px] m-0 rounded-box bg-base-200 p-2 [overflow-wrap:anywhere]", text: `Shared: ${shared.join(" · ")}` }) : "",
        el("div", { className: "grid grid-cols-3 gap-2" }, [button("same", "Same", "btn-primary"), button("different", "Different", ""), button("skip", "Skip", "btn-ghost")])
      );
    };
    ask();
    return el("article", { className: "card card-border bg-base-100" }, [el("div", { className: "card-body p-4 gap-2" }, [body, status])]);
  }

  /** @param {number | null} entry only the suggestions about this artist */
  async function show(entry) {
    const mine = ++visit;
    setMode("maybe-same");
    const count = el("p", { className: "text-[13px] text-base-content/60 m-0", text: "Loading…" });
    const list = el("div", { className: "flex flex-col gap-4 max-w-3xl" });
    const more = el("button", { type: "button", className: "btn mt-4", text: "Show more", hidden: true });
    viewMaybeSameEl.replaceChildren(
      el("div", { className: "page-head mb-4" }, [
        el("h1", { className: "font-(family-name:--font-display) text-[clamp(26px,_4vw,_36px)] font-bold tracking-[-.03em] leading-[1.05] m-0 mb-1", text: "Maybe the same?" }),
        count,
      ]),
      list,
      more
    );
    await Server.ready;
    if (Server.isEdge()) {
      count.textContent = "Artists can only be reviewed on the PC, and it isn't reachable.";
      return;
    }
    // Answered cards leave the server's open list, so the next page starts
    // after the cards still unanswered on screen.
    const load = async () => {
      more.hidden = true;
      const offset = list.querySelectorAll("button[data-answer='same']").length;
      let page;
      try {
        page = await api(`/api/maybe-same?limit=${PAGE}&offset=${offset}${entry ? `&entry=${entry}` : ""}`);
      } catch (e) {
        count.textContent = e.message;
        more.hidden = false;
        return;
      }
      if (mine !== visit) return;
      count.textContent = page.total
        ? `${page.total} to answer${entry ? " about this artist" : ""}. Nothing is joined until you say so.`
        : "Nothing to answer.";
      for (const item of page.items) list.appendChild(card(item));
      more.hidden = offset + page.items.length >= page.total || !page.items.length;
    };
    more.onclick = load;
    await load();
  }

  /** The hint on an artist's own page. */
  async function hint(entryId, box) {
    await Server.ready;
    if (Server.isEdge()) return;
    let data;
    try {
      data = await api(`/api/maybe-same/count?entry=${entryId}`);
    } catch {
      return;
    }
    if (!data.count) return;
    box.hidden = false;
    box.replaceChildren(
      el("button", {
        type: "button",
        className: "btn btn-sm btn-outline",
        text: `Maybe the same as ${data.count === 1 ? "another artist" : `${data.count} others`}?`,
        onclick: () => {
          history.pushState({}, "", `/maybe-same?entry=${entryId}`);
          show(entryId);
        },
      })
    );
  }

  return { show, hint };
})();
