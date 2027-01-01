// @ts-check
import { MaybeSame } from "./maybe-same.js";
import { Backend } from "./backend.js";
import { installSection } from "./install.js";
import { serversSection } from "./servers.js";
import { S } from "./state.js";
import { api } from "./api.js";
import { PLATFORM_COLOR, providerLabel } from "./consts.js";
import { svgIcon } from "./icons.js";
import { Native } from "./native-bridge.js";
import { SPOTIFY_EDGE_QUALITIES, getAllowedProviders, getProviderPreference, getMirrorVideo, getSmartTransitions, getSpotifyEdgeQuality, getSpotifyEdgeStream, setAllowedProviders, setMirrorVideo, setProviderPreference, setSmartTransitions, setSpotifyEdgeQuality, setSpotifyEdgeStream } from "./prefs.js";
import { Recommend } from "./recommend.js";
import { Server } from "./server.js";
import { el } from "./util.js";

// ---------- settings mode: playback source preference ----------
//
// Which provider the player should prefer when a track is playable from more than one (see
// `sortByProviderPreference`, used by `Player.mountEngine`). A plain ordered
// list rather than a single "preferred provider" dropdown so it keeps
// making sense as more providers gain direct playback support — reordering
// is what "prefer Spotify over YouTube, but fall back to YouTube" means
// once there are more than two choices to fall back through.
export function discordSettings() {
  const box = el("div", { className: "settings-section discord-settings [.settings-section+&]:mt-9 [&_code]:[overflow-wrap:anywhere] [&_label]:mb-3 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0", hidden: true });
  const content = el("div");
  const message = el("p", { className: "sub", role: "status", "aria-live": "polite" });
  box.append(
    el("h2", { text: "Discord Rich Presence" }),
    el("p", { className: "sub", text: "Share the edge player’s current song, artist, artwork and source on your Discord profile. Pausing clears the activity. YouTube videos must be marked public." }),
    content, message
  );
  async function act(method, path, data) {
    content.querySelectorAll("button").forEach((b) => b.disabled = true);
    try {
      const response = await fetch(Backend.url(`/api/discord/${path}`), {
        method, headers: { "Content-Type": "application/json", "X-Musiclib-Discord": "1" },
        body: data && JSON.stringify(data),
      });
      const result = await response.json();
      if (!response.ok) throw new Error(result.message || response.statusText);
      if (result.url) location.assign(result.url);
      else await refresh();
    } catch (e) {
      message.textContent = e.message;
    } finally {
      content.querySelectorAll("button").forEach((b) => b.disabled = false);
    }
  }
  async function refresh() {
    const status = await api("/api/discord/status");
    box.hidden = !status.available;
    message.textContent = status.error || "";
    content.replaceChildren();
    if (status.connected) {
      content.append(
        el("p", { text: status.sharing ? "Connected · Sharing now" : "Connected · No activity shared" }),
        el("button", { className: "btn btn-sm", text: "Refresh status", onclick: () => refresh().catch((e) => message.textContent = e.message) }),
        el("button", { className: "btn btn-sm", text: "Disconnect", onclick: () => act("DELETE", "session") })
      );
      return;
    }
    const input = el("input", { type: "text", inputmode: "numeric", required: true, pattern: "[0-9]+", autocomplete: "off" });
    content.append(
      el("p", { className: "sub" }, [
        document.createTextNode("In your "),
        el("a", { href: "https://discord.com/developers/applications", text: "Discord app", target: "_blank", rel: "noopener noreferrer" }),
        document.createTextNode(" under OAuth2, enable Public Client and add this redirect URL."),
      ]),
      el("code", { text: location.origin + "/api/discord/callback" }),
      el("form", { onsubmit: (event) => {
        event.preventDefault();
        act("POST", "authorize", { client_id: input.value.trim() });
      } }, [
        el("label", {}, [document.createTextNode("Discord application ID"), input]),
        el("button", { type: "submit", className: "btn btn-sm", text: "Connect Discord" }),
      ])
    );
  }
  Server.ready.then(() => {
    if (Server.hasDiscord()) {
      box.hidden = false;
      refresh().catch((e) => message.textContent = e.message);
    }
  });
  return box;
}

export const LastFmSettings = (() => {
  async function send(method, path, payload) {
    const response = await fetch(Backend.url(`/api/lastfm/${path}`), {
      method,
      headers: { "Content-Type": "application/json" },
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    const value = await response.json();
    if (!response.ok) throw new Error(value.message || response.statusText);
    return value;
  }

  function section() {
    const box = el("div", { className: "settings-section lastfm-settings [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
      el("h2", { text: "Last.fm" }),
      el("p", { className: "sub", text: "Scrobble after half a track or four minutes of listening. Spotify metadata is preferred, with MusicBrainz as a fallback." }),
    ]);
    const content = el("div");
    const message = el("p", { className: "sub", role: "status", "aria-live": "polite" });
    box.append(content, message);
    let busy = false;
    async function act(action) {
      if (busy) return;
      busy = true;
      content.querySelectorAll("button").forEach((button) => button.disabled = true);
      message.textContent = "";
      try { await action(); await refresh(); }
      catch (error) { message.textContent = error.message; }
      finally {
        busy = false;
        content.querySelectorAll("button").forEach((button) => button.disabled = false);
      }
    }
    async function refresh() {
      const status = await api("/api/lastfm/status");
      content.replaceChildren();
      if (document.documentElement.dataset.server === "edge") {
        content.appendChild(el("p", { className: "sub", text: "Connect here to share Now Playing and scrobble while your PC is off. This server stores its own Last.fm credentials. Leave it disconnected to scrobble through your PC after sync." }));
      }
      content.appendChild(el("p", { text: status.connected ? `Connected as ${status.username}` : "Scrobbling is off." }));
      if (status.connected) {
        const counts = status.counts || {};
        content.appendChild(el("p", { className: "sub", text: `${counts.accepted || 0} scrobbled · ${counts.pending || 0} pending · ${(counts.ignored || 0) + (counts.rejected || 0)} skipped` }));
        content.appendChild(el("button", { type: "button", className: "btn btn-sm", text: "Disconnect", onclick: () => act(() => send("DELETE", "session")) }));
      } else if (status.configured) {
        if (status.authorization_url) {
          content.appendChild(el("p", {}, [
            el("a", { href: status.authorization_url, target: "_blank", rel: "noopener noreferrer", text: "Authorize on Last.fm" }),
            document.createTextNode(", then return here to finish connecting."),
          ]));
          content.appendChild(el("button", { type: "button", className: "btn btn-sm", text: "Finish connecting", onclick: () => act(() => send("POST", "connect")) }));
        }
        content.appendChild(el("button", { type: "button", className: "btn btn-sm", text: status.authorizing ? "Restart authorization" : "Connect Last.fm", onclick: () => act(() => send("POST", "authorize")) }));
      }
      const apiKey = el("input", { type: "text", name: "lastfm-api-key", autocomplete: "off", required: true, placeholder: "API key" });
      const secret = el("input", { type: "password", name: "lastfm-secret", autocomplete: "new-password", required: true, placeholder: "Shared secret" });
      const form = el("form", { onsubmit: (event) => {
        event.preventDefault();
        act(async () => { await send("PUT", "config", { api_key: apiKey.value.trim(), secret: secret.value.trim() }); secret.value = ""; });
      } }, [
        el("p", { className: "sub" }, [el("a", { href: "https://www.last.fm/api/account/create", target: "_blank", rel: "noopener noreferrer", text: "Create a Last.fm API application" }), document.createTextNode(" and enter its key and shared secret.")]),
        el("p", {}, [el("label", {}, [document.createTextNode("API key "), apiKey])]),
        el("p", {}, [el("label", {}, [document.createTextNode("Shared secret "), secret])]),
        el("button", { type: "submit", className: "btn btn-sm", text: "Save API credentials" }),
      ]);
      content.appendChild(el("details", { open: !status.configured }, [el("summary", { text: "API credentials" }), form]));
      content.appendChild(el("p", { className: "sub", text: "New plays are scrobbled after connecting. Tracks without usable Spotify or MusicBrainz metadata stay local." }));
      content.appendChild(el("button", { type: "button", className: "btn btn-sm", text: "Refresh status", onclick: () => act(async () => {}) }));
      if (status.error) message.textContent = status.error;
    }
    refresh().catch((error) => message.textContent = error.message);
    return box;
  }
  return { section };
})();

// ---------- YouTube playback mode ----------
//
// Whether the YouTube embed plays signed in, and whether plays are also
// reported to the account's histories (`youtube_history.rs`): one server
// setting for every device. Signed out, the embed comes from
// youtube-nocookie.com, which never sees the browser's YouTube login.
// Read once per page load; the settings picker updates it in place
// (other open tabs pick a change up when reloaded).
export const YouTubeMode = (() => {
  const MODES = [
    ["signed_out", "Signed out, no history", "Plays without your login (ads may show); nothing goes to your YouTube history."],
    ["signed_out_history", "Signed out + history from the server", "Plays without your login (ads may show); the server adds plays to your YouTube and YouTube Music history."],
    ["signed_in", "Signed in, YouTube's own history", "Plays with your browser's YouTube login (Premium); YouTube records what the embed plays."],
    ["signed_in_history", "Signed in + history from the server", "Both. YouTube may stop Premium playback when the server reports a play on the same account."],
  ];
  let mode = "signed_in";
  const ready = fetch(Backend.url("/api/youtube/playback"))
    .then((res) => (res.ok ? res.json() : null))
    .then((value) => {
      if (value?.mode) mode = value.mode;
    })
    .catch(() => {});
  return {
    MODES,
    ready,
    get mode() {
      return mode;
    },
    set(value) {
      mode = value;
    },
    // The `host` for `YT.Player`: signed out plays from the
    // privacy-enhanced domain; signed in, the API's default.
    get host() {
      return mode.startsWith("signed_out") ? "https://www.youtube-nocookie.com" : undefined;
    },
  };
})();

// ---------- settings mode: YouTube account ----------
//
// The YouTube login the radios use (`/api/youtube/account`, kept by the
// ytmusicapi helper): copied from a browser profile on the server's
// machine, or pasted. Signed in, YouTube personalizes the YouTube Music
// radio and the YouTube mix.
export const YouTubeAccountSettings = (() => {
  async function send(method, path, payload) {
    const response = await fetch(Backend.url(`/api/youtube/account${path}`), {
      method,
      headers: { "Content-Type": "application/json" },
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    const value = await response.json();
    if (!response.ok) throw new Error(value.message || response.statusText);
    return value;
  }

  // How the embed plays and whether plays go to the account's history
  // (`YouTubeMode`, `youtube_history.rs`).
  function modePicker() {
    const select = el("select", { "aria-label": "YouTube playback", disabled: true },
      YouTubeMode.MODES.map(([value, label]) => el("option", { value, text: label })));
    const note = el("p", { className: "sub" });
    const describe = () => (note.textContent = YouTubeMode.MODES.find(([v]) => v === select.value)?.[2] || "");
    YouTubeMode.ready.then(() => {
      select.value = YouTubeMode.mode;
      select.disabled = false;
      describe();
    });
    select.onchange = () => {
      const wanted = select.value;
      const previous = YouTubeMode.mode;
      select.disabled = true;
      describe();
      fetch(Backend.url("/api/youtube/playback"), {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ mode: wanted }),
      })
        .then((res) => {
          if (!res.ok) throw new Error(res.statusText);
          YouTubeMode.set(wanted);
          note.textContent += " Applies from the next YouTube video; reload other open player tabs.";
        })
        .catch(() => {
          select.value = previous;
          describe();
        })
        .finally(() => (select.disabled = false));
    };
    return el("div", { className: "youtube-mode" }, [
      el("h3", { text: "YouTube" }),
      el("p", { className: "sub", text: "Signed-in playback uses this browser's YouTube login. History from the server needs the login above." }),
      select,
      note,
    ]);
  }

  function section() {
    const box = el("div", { className: "settings-section youtube-settings [html[data-server=edge]_&]:hidden! [.settings-section+&]:mt-9 [&_details]:mb-4 [&_form]:mt-4 [&_select]:w-full [&_select]:max-w-[420px] [&_textarea]:w-full [&_textarea]:max-w-[420px] [&_select]:mt-0 [&_select]:mr-0 [&_select]:mb-2.5 [&_select]:ml-0 [&_textarea]:block [&_textarea]:min-h-[6em] [&_textarea]:mb-2.5 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
      el("h2", { text: "YouTube account" }),
      el("p", { className: "sub", text: "Signed in, YouTube personalizes the YouTube Music radio and the YouTube mix in auto-recommend. The player copies your YouTube login from a browser on the server's computer, keeping only youtube.com's cookies." }),
    ]);
    const content = el("div");
    const message = el("p", { className: "sub", role: "status", "aria-live": "polite" });
    box.append(content, message, modePicker());
    let busy = false;
    async function act(action, pending) {
      if (busy) return;
      busy = true;
      content.querySelectorAll("button, select, textarea").forEach((node) => (node.disabled = true));
      message.textContent = pending || "";
      try {
        await action();
        message.textContent = "";
        await refresh();
      } catch (error) {
        message.textContent = error.message;
      } finally {
        busy = false;
        content.querySelectorAll("button, select, textarea").forEach((node) => (node.disabled = false));
      }
    }

    async function refresh() {
      const [status, browsers] = await Promise.all([
        send("GET", ""),
        send("GET", "/browsers").catch(() => []),
      ]);
      content.replaceChildren();

      if (status.signed_in) {
        const who = status.handle ? `${status.name || "?"} (${status.handle})` : status.name || "a YouTube account";
        content.appendChild(el("div", { className: "youtube-account flex items-center gap-2.5 mt-0 mr-0 mb-3 ml-0 [&_img]:w-9 [&_img]:h-9 [&_img]:rounded-[50%] [&_p]:m-0" }, [
          status.photo ? el("img", { src: status.photo, alt: "", referrerpolicy: "no-referrer" }) : null,
          el("div", {}, [
            el("p", { text: `Signed in as ${who}` }),
            status.label ? el("p", { className: "sub", text: `From ${status.label}` }) : null,
          ]),
        ]));
      } else if (status.source) {
        content.appendChild(el("p", { text: `The saved login (${status.label}) no longer works: YouTube signed it out. Copy it again below.` }));
      } else {
        content.appendChild(el("p", { text: "Signed out: YouTube recommendations aren't personalized." }));
      }
      if (status.ytmusic_auth_file) {
        content.appendChild(el("p", { className: "sub", text: "YouTube Music uses its own sign-in file (ytmusic-auth.json) instead of this login." }));
      }

      const buttons = el("div");
      const browser = status.source === "browser" && browsers.find((b) => b.label === status.label);
      if (browser) {
        buttons.appendChild(el("button", {
          type: "button",
          className: "btn btn-sm",
          text: `Copy again from ${browser.label}`,
          onclick: () => act(() => send("POST", "/import", { browser: browser.id }), "Copying the login…"),
        }));
      }
      if (status.source) {
        buttons.appendChild(el("button", { type: "button", className: "btn btn-sm", text: "Sign out", onclick: () => act(() => send("DELETE", "")) }));
      }
      content.appendChild(buttons);

      if (browsers.length) {
        const select = el("select", { "aria-label": "Browser profile" }, browsers.map((b) =>
          el("option", { value: b.id, text: `${b.label}${b.youtube_login ? "" : " (not logged in to YouTube)"}` })
        ));
        select.value = (browsers.find((b) => b.youtube_login) || browsers[0]).id;
        const pick = el("div", {}, [
          el("p", { className: "sub", text: "Use the YouTube login of a browser profile on this computer (most recently used first):" }),
          select,
          el("div", {}, [el("button", {
            type: "button",
            className: "btn btn-sm",
            text: status.signed_in ? "Switch to this browser's login" : "Sign in with this browser's login",
            onclick: () => act(() => send("POST", "/import", { browser: select.value }), "Copying the login… (Chrome-family browsers may ask to unlock the keyring)"),
          })]),
        ]);
        content.appendChild(status.signed_in ? el("details", {}, [el("summary", { text: "Use another browser" }), pick]) : pick);
      } else {
        content.appendChild(el("p", { className: "sub", text: "No browser profiles found on the server's computer: paste cookies instead." }));
      }

      const text = el("textarea", { "aria-label": "YouTube cookies", spellcheck: "false", autocomplete: "off", placeholder: "cookies.txt, a Cookie header, or a request's headers" });
      const form = el("form", { onsubmit: (event) => {
        event.preventDefault();
        act(async () => { await send("POST", "/paste", { text: text.value }); text.value = ""; });
      } }, [
        el("p", { className: "sub", text: "From a browser's developer tools (any youtube.com request's Cookie header) or a cookies.txt export. Only youtube.com's cookies are kept." }),
        text,
        el("button", { type: "submit", className: "btn btn-sm", text: "Save cookies" }),
      ]);
      content.appendChild(el("details", { open: !browsers.length }, [el("summary", { text: "Paste cookies instead" }), form]));
    }
    refresh().catch((error) => (message.textContent = error.message));
    return box;
  }
  return { section };
})();

// Spotify draws into this element wherever it sits; it lives here, in
// Settings, and is re-mounted on every render.
const spotifyPanel = document.getElementById("spotify-panel");

/** The way to the "Maybe the same?" page. */
function artistsSection() {
  return el("div", { className: "settings-section [html[data-server=edge]_&]:hidden! [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
    el("h2", { text: "Duplicate artists" }),
    el("p", { className: "sub", text: "Accounts that may be one artist, for you to join or keep apart." }),
    el("button", {
      type: "button",
      className: "btn btn-sm",
      text: "Maybe the same?",
      onclick: () => {
        history.pushState({}, "", "/maybe-same");
        MaybeSame.show(null);
      },
    }),
  ]);
}

export const Settings = (() => {
  const viewEl = document.getElementById("view-settings");

  function move(order, from, to) {
    const next = order.slice();
    const [item] = next.splice(from, 1);
    next.splice(to, 0, item);
    setProviderPreference(next);
    render();
  }

  // "Allowed here": whether this device may play from the source at all.
  function allowBox(provider) {
    const allowed = getAllowedProviders();
    const box = el("input", { type: "checkbox", "aria-label": `Allow ${providerLabel(provider)} on this device` });
    box.checked = !allowed || allowed.includes(provider);
    box.onchange = () => {
      const cur = getAllowedProviders() ?? Object.keys(PLATFORM_COLOR);
      setAllowedProviders(box.checked ? [...new Set([...cur, provider])] : cur.filter((p) => p !== provider));
      window.dispatchEvent(new CustomEvent("allowedchange"));
    };
    return el("label", { className: "cursor-pointer provider-pref-allow inline-flex items-center gap-1.5 ml-auto mr-2.5 [&_input]:w-4.5 [&_input]:h-4.5 [&_input]:[accent-color:var(--color-primary)]", title: "Allow on this device" }, [box, el("span", { text: "Allow" })]);
  }

  function moveButton(label, disabled, iconName, onclick) {
    const btn = el("button", { type: "button", className: "btn btn-xs btn-square btn-ghost move-btn", "aria-label": label, disabled, onclick });
    btn.innerHTML = svgIcon(iconName, 13);
    return btn;
  }

  function render() {
    viewEl.innerHTML = "";
    const order = getProviderPreference();

    const list = el(
      "ul",
      { className: "provider-pref-list list-none m-0 p-0 border border-base-300" },
      order.map((provider, i) =>
        el("li", { className: "provider-pref-row flex items-center gap-2.5 py-[9px] px-2.5 bg-base-200 [.provider-pref-row+&]:border-t [.provider-pref-row+&]:border-t-base-300" }, [
          el("span", { className: "provider-pref-rank font-sans text-[11px] text-base-content/48 w-[1.4em] flex-none", text: `${i + 1}.` }),
          el("span", {
            className: "provider-pref-dot w-[9px] h-[9px] rounded-[50%] flex-none",
            style: `background:${PLATFORM_COLOR[provider] || "var(--ink-faint)"}`,
          }),
          el("span", { className: "provider-pref-name flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap", text: providerLabel(provider) }),
          allowBox(provider),
          el("span", { className: "provider-pref-moves flex gap-1 flex-none" }, [
            moveButton(`Move ${providerLabel(provider)} up`, i === 0, "chevron-up", () => move(order, i, i - 1)),
            moveButton(
              `Move ${providerLabel(provider)} down`,
              i === order.length - 1,
              "chevron-down",
              () => move(order, i, i + 1)
            ),
          ]),
        ])
      )
    );

    viewEl.appendChild(
      el("div", { className: "settings-view has-mix max-w-[760px] m-0 p-0 [&.has-mix]:max-w-[760px] [&.has-mix]:m-0 [&.has-mix]:p-0 [.page_&]:max-w-none [.page_&]:m-0 [.page_&]:p-0 [.page_&.has-mix]:max-w-none [.page_&.has-mix]:m-0 [.page_&.has-mix]:p-0 grid grid-cols-[minmax(0,_1fr)_minmax(0,_1fr)] gap-x-14 [align-items:start] max-[900px]:block" }, [
        el("h1", { className: "page-title font-(family-name:--font-display) text-[clamp(26px,_4vw,_36px)] font-bold tracking-[-.03em] leading-[1.05] m-0 max-[760px]:text-[28px] mt-0 [.settings-view>&]:col-span-full [.page>&]:mb-4.5 [.page_.playlists-index>&]:mb-4.5 [.servers-card_&]:mb-2", text: "Settings" }),
        el("div", { className: "settings-group mt-9 [.settings-view>&]:mt-7 [.settings-view>&:nth-of-type(3)]:col-[2] [.settings-view>&:nth-of-type(3)]:[grid-row:2_/_span_2] max-[900px]:[.settings-view>&:nth-of-type(3)]:mt-7" }, [el("h2", { className: "settings-group-title font-(family-name:--font-display) font-bold text-[22px] tracking-[-.02em] mt-0 mr-0 mb-1 ml-0 pb-2.5 border-b border-b-base-300", text: "App" }), installSection(), serversSection(), artistsSection()].filter(Boolean)),
        el("div", { className: "settings-group mt-9 [.settings-view>&]:mt-7 [.settings-view>&:nth-of-type(3)]:col-[2] [.settings-view>&:nth-of-type(3)]:[grid-row:2_/_span_2] max-[900px]:[.settings-view>&:nth-of-type(3)]:mt-7" }, [
          el("h2", { className: "settings-group-title font-(family-name:--font-display) font-bold text-[22px] tracking-[-.02em] mt-0 mr-0 mb-1 ml-0 pb-2.5 border-b border-b-base-300", text: "Playback" }),
        el("div", { className: "settings-section [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
            el("h2", { text: "Source order" }),
            el("p", {
              className: "sub",
              text:
                "When a track is available from more than one source, the player uses the first one from this order. Move a source up to prefer it. Untick a source to never play it on this device: on a phone only Spotify keeps playing with the screen off, so that's the default there, and tracks with no allowed source are skipped.",
            }),
            list,
          ]),
          el("div", { className: "settings-section [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
            el("h2", { text: "Transitions" }),
            el("p", {
              className: "sub",
              text:
                "Smart transitions play an album's consecutive tracks from Spotify, whatever the order above, and let Spotify go from one to the next without a gap. A source picked for a track still wins, and ends the run there.",
            }),
            smartTransitionsCheck(),
          ]),
          el("div", { className: "settings-section" }, [
            el("h2", { text: "Video" }),
            el("p", {
              className: "sub",
              text:
                "While another device plays a YouTube track, show a muted copy of its video here. It streams the video, which costs battery and data, so it is off by default in the Android app. The sound is never affected.",
            }),
            mirrorVideoCheck(),
          ]),
          (Native.available || Server.spotifyStream()) && el("div", { className: "settings-section [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
            el("h2", { text: "Spotify playback" }),
            el("p", {
              className: "sub",
              text:
                Native.available
                  ? "Stream Spotify audio from the edge server into the built-in player instead of controlling the Spotify app via App Remote (when the server supports it). Turn off to fall back to the Spotify app."
                  : "Stream Spotify audio from your edge server, with no Spotify sign-in in this browser. The edge has one Spotify player, so the newest device to play wins. Turn off to use Spotify's in-browser player. Smart transitions don't apply to the stream.",
            }),
            ...spotifyEdgeControls(),
          ]),
        ].filter(Boolean)),
        el("div", { className: "settings-group mt-9 [.settings-view>&]:mt-7 [.settings-view>&:nth-of-type(3)]:col-[2] [.settings-view>&:nth-of-type(3)]:[grid-row:2_/_span_2] max-[900px]:[.settings-view>&:nth-of-type(3)]:mt-7" }, [
          el("h2", { className: "settings-group-title font-(family-name:--font-display) font-bold text-[22px] tracking-[-.02em] mt-0 mr-0 mb-1 ml-0 pb-2.5 border-b border-b-base-300", text: "Recommendations" }),
          Recommend.section(),
        ]),
        el("div", { className: "settings-group mt-9 [.settings-view>&]:mt-7 [.settings-view>&:nth-of-type(3)]:col-[2] [.settings-view>&:nth-of-type(3)]:[grid-row:2_/_span_2] max-[900px]:[.settings-view>&:nth-of-type(3)]:mt-7" }, [
          el("h2", { className: "settings-group-title font-(family-name:--font-display) font-bold text-[22px] tracking-[-.02em] mt-0 mr-0 mb-1 ml-0 pb-2.5 border-b border-b-base-300", text: "Accounts" }),
          el("div", { className: "settings-section [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0", id: "settings-spotify" }, [
            el("h2", { text: "Spotify" }),
            el("p", { className: "sub", text: "Connect to play tracks through Spotify and mix them into recommendations." }),
            spotifyPanel,
          ]),
          YouTubeAccountSettings.section(),
          LastFmSettings.section(),
          discordSettings(),
        ]),
      ])
    );
  }

  function mirrorVideoCheck() {
    const box = el("input", { type: "checkbox" });
    box.checked = getMirrorVideo();
    box.onchange = () => setMirrorVideo(box.checked);
    return el("label", { className: "mix-check" }, [box, el("span", { text: "Show video mirror" })]);
  }

  function spotifyEdgeControls() {
    const box = el("input", { type: "checkbox" });
    box.checked = getSpotifyEdgeStream();
    let current = getSpotifyEdgeQuality();
    const shortLabel = (v) => (v === "flac" ? "FLAC" : v);
    const note = el("p", { className: "sub mt-2 mb-0" });
    const buttons = SPOTIFY_EDGE_QUALITIES.map(([value]) =>
      el("button", {
        type: "button",
        className: "btn btn-sm",
        text: shortLabel(value),
        onclick: () => {
          current = value;
          setSpotifyEdgeQuality(value);
          sync();
        },
      }),
    );
    const row = el("div", { className: "flex flex-wrap gap-1.5 mt-2.5", role: "group", "aria-label": "Edge Spotify stream quality" }, buttons);
    function sync() {
      const enabled = box.checked;
      buttons.forEach((btn, i) => {
        const active = SPOTIFY_EDGE_QUALITIES[i][0] === current;
        btn.disabled = !enabled;
        btn.setAttribute("aria-pressed", String(active));
        btn.className = active ? "btn btn-sm btn-primary" : "btn btn-sm";
      });
      const desc = SPOTIFY_EDGE_QUALITIES.find(([v]) => v === current)?.[1] || "";
      note.textContent = enabled
        ? `${desc}. Applies from the next track or seek.`
        : Native.available
          ? "Using the Spotify app (App Remote)."
          : "Using Spotify's in-browser player. Applies from the next track.";
    }
    box.onchange = () => {
      setSpotifyEdgeStream(box.checked);
      sync();
    };
    sync();
    return [
      el("label", { className: "cursor-pointer mix-check inline-flex items-center gap-1.5 [&_input]:[accent-color:var(--brass)] [&_input]:m-0" }, [box, el("span", { text: "Stream Spotify from edge server" })]),
      row,
      note,
    ];
  }

  function smartTransitionsCheck() {
    const box = el("input", { type: "checkbox" });
    box.checked = getSmartTransitions();
    box.onchange = () => setSmartTransitions(box.checked);
    return el("label", { className: "cursor-pointer mix-check inline-flex items-center gap-1.5 [&_input]:[accent-color:var(--brass)] [&_input]:m-0" }, [box, el("span", { text: "Smart transitions" })]);
  }

  return { render };
})();
