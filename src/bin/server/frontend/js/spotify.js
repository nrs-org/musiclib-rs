// @ts-check
import { Backend } from "./backend.js";
import { api } from "./api.js";
import { Server } from "./server.js";
import { el } from "./util.js";

// ---------- spotify: connect + playback ----------
//
// Authorization Code with PKCE (https://developer.spotify.com/documentation/web-api/tutorials/code-pkce-flow):
// the browser runs the redirect, and the server (`spotify_auth.rs`)
// trades the code for tokens and keeps the login, shared by every device.
// Playback is the Web Playback SDK in this tab, on borrowed access tokens.
export const Spotify = (() => {
  const SCOPES = "streaming user-read-email user-read-private user-modify-playback-state user-read-playback-state";
  // YouTube's embed-permission check treats the raw IP-literal origin
  // differently from a named host, so the app is now browsed via
  // `localhost` (see Player's YouTube mount for its own localhost-only
  // trick) — but the Spotify app's redirect URI is registered as
  // `127.0.0.1`. Normalize back down to that so Connect keeps working
  // without having to re-register anything in the Spotify dashboard.
  //
  // Pinned to `/`, not `location.pathname`: a registered OAuth redirect
  // URI has to be a single static value, but the app now also serves
  // `/entry/{id}` deep links (see the URL-routing section near the bottom
  // of this file) — building this from whatever page happens to be open
  // would send Spotify a different redirect_uri per entry and break
  // Connect everywhere except whichever one URI got registered.
  const redirect = new URL("/", location.origin);
  if (redirect.hostname === "localhost") redirect.hostname = "127.0.0.1";
  const REDIRECT_URI = redirect.href;
  const panelEl = document.getElementById("spotify-panel");

  let player = null;
  let playerReady = null;
  let deviceId = null;
  let lastError = "";
  let stateListener = null;
  // Whether the dock currently wants this device playing: set when a play
  // request goes out, cleared by `release`. A Web API play is only
  // *accepted* when its request returns — the device starts later, so a
  // pause sent in between lands on nothing and the track starts anyway,
  // under whatever replaced it. The state listener pauses any playback
  // that starts while this is false.
  let wanted = false;

  function b64url(buffer) {
    return btoa(String.fromCharCode(...new Uint8Array(buffer)))
      .replace(/\+/g, "-")
      .replace(/\//g, "_")
      .replace(/=+$/, "");
  }

  function randomToken(len) {
    const bytes = new Uint8Array(len);
    crypto.getRandomValues(bytes);
    return b64url(bytes.buffer).slice(0, len);
  }

  async function challengeFor(verifier) {
    const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
    return b64url(digest);
  }

  // The login lives on the server (`spotify_auth.rs`), shared by every
  // device: this tab knows only the Client ID and whether it's connected,
  // and borrows short-lived access tokens from `/api/spotify/token`.
  let status = { client_id: "", connected: false };
  let statusLoaded = false;
  let access = null;
  let accessRequest = null;

  function getClientId() {
    return status.client_id;
  }

  function isConnected() {
    return status.connected;
  }

  async function loadStatus() {
    try {
      status = await api("/api/spotify/status");
    } catch (e) {
      lastError = `Couldn't reach the server's Spotify login: ${e.message}`;
    }
    statusLoaded = true;
    if (!status.connected) access = null;
  }

  async function sendJson(method, path, payload) {
    const res = await fetch(Backend.url(path), {
      method,
      headers: { "Content-Type": "application/json", "X-Musiclib-Spotify": "1" },
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    if (!res.ok) {
      let message = res.statusText;
      try {
        message = (await res.json()).message || message;
      } catch {}
      throw new Error(message);
    }
  }

  // A browser that logged in before the server held the login still has
  // it in localStorage: hand it over once, then forget it here.
  async function adoptBrowserLogin() {
    let tokens = null;
    try {
      tokens = JSON.parse(localStorage.getItem("spotify_tokens") || "null");
    } catch {}
    const clientId = localStorage.getItem("spotify_client_id");
    const forget = () => {
      localStorage.removeItem("spotify_tokens");
      localStorage.removeItem("spotify_client_id");
    };
    if (!tokens?.refresh_token || !clientId) {
      if (!tokens) localStorage.removeItem("spotify_tokens");
      return;
    }
    await Server.ready;
    if (Server.isEdge()) return;
    if (status.connected) return forget();
    try {
      await sendJson("POST", "/api/spotify/import", { client_id: clientId, refresh_token: tokens.refresh_token });
      forget();
    } catch (e) {
      // Spotify no longer honors it: nothing worth keeping.
      if (/refused/i.test(e.message)) forget();
    }
    await loadStatus();
  }

  /// Resolves once this tab knows the server's login (and has handed over
  /// any old browser-held one), so playback mounting on load sees the real
  /// `isConnected()`.
  const ready = (async () => {
    await loadStatus();
    try {
      await adoptBrowserLogin();
    } catch {}
    render();
  })();

  // Another device may connect or disconnect while this tab sits idle.
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") loadStatus().then(render);
  });

  // connect() stores its PKCE verifier/state under whatever origin it
  // runs on, but the callback is forced to land on 127.0.0.1 (REDIRECT_URI
  // is pinned there — see above) since that's where the Spotify app's
  // redirect URI is registered. If connect() ran on localhost, the
  // callback would look for a verifier that only exists in localhost's
  // localStorage and never find it — a silent "state mismatch". So: hop to
  // 127.0.0.1 *before* generating the verifier, and resume the real
  // connect() once actually there.
  (function resumeConnectIfRequested() {
    if (!new URLSearchParams(location.search).has("spotify_connect")) return;
    history.replaceState({}, "", location.pathname);
    ready.then(connect);
  })();

  function startConnect() {
    // Any other host (a tailnet name, say) is its own redirect URI.
    if (location.hostname !== "localhost") {
      connect();
      return;
    }
    const port = location.port ? ":" + location.port : "";
    location.href = location.protocol + "//127.0.0.1" + port + location.pathname + "?spotify_connect=1";
  }

  async function getValidAccessToken() {
    if (access && access.expires_at - Date.now() > 60000) return access.access_token;
    if (!status.connected) return null;
    accessRequest ||= (async () => {
      try {
        const res = await fetch(Backend.url("/api/spotify/token"), { headers: { "X-Musiclib-Spotify": "1" } });
        if (res.status === 409) {
          // Spotify revoked the login, or another device disconnected it.
          await loadStatus();
          render();
          return null;
        }
        if (!res.ok) throw new Error((await res.json().catch(() => ({}))).message || res.statusText);
        access = await res.json();
        return access.access_token;
      } catch (e) {
        lastError = `Spotify token: ${e.message}`;
        render();
        return null;
      } finally {
        accessRequest = null;
      }
    })();
    return accessRequest;
  }

  async function connect() {
    const clientId = getClientId();
    if (!clientId) return;
    const verifier = randomToken(64);
    const state = randomToken(16);
    localStorage.setItem("spotify_pkce_verifier", verifier);
    localStorage.setItem("spotify_pkce_state", state);
    const challenge = await challengeFor(verifier);
    const params = new URLSearchParams({
      client_id: clientId,
      response_type: "code",
      redirect_uri: REDIRECT_URI,
      scope: SCOPES,
      code_challenge_method: "S256",
      code_challenge: challenge,
      state,
    });
    location.href = `https://accounts.spotify.com/authorize?${params}`;
  }

  async function disconnect() {
    try {
      await sendJson("DELETE", "/api/spotify/token");
    } catch (e) {
      lastError = e.message;
    }
    access = null;
    player?.disconnect();
    player = null;
    playerReady = null;
    deviceId = null;
    await loadStatus();
    render();
  }

  async function handleRedirect() {
    const url = new URL(location.href);
    const code = url.searchParams.get("code");
    const state = url.searchParams.get("state");
    const error = url.searchParams.get("error");
    if (!code && !error) return;
    url.searchParams.delete("code");
    url.searchParams.delete("state");
    url.searchParams.delete("error");
    history.replaceState({}, "", url.pathname + url.search + url.hash);

    const expectedState = localStorage.getItem("spotify_pkce_state");
    const verifier = localStorage.getItem("spotify_pkce_verifier");
    localStorage.removeItem("spotify_pkce_state");
    localStorage.removeItem("spotify_pkce_verifier");

    if (error) {
      lastError = `Spotify declined: ${error}`;
    } else if (!verifier || state !== expectedState) {
      lastError = "Spotify connection failed (state mismatch). Try again.";
    } else {
      // The server makes the exchange and keeps the tokens.
      try {
        await sendJson("POST", "/api/spotify/connect", { code, code_verifier: verifier, redirect_uri: REDIRECT_URI });
      } catch (e) {
        lastError = `Spotify connection failed: ${e.message}`;
      }
    }

    // The callback had to land on 127.0.0.1 (REDIRECT_URI is pinned to
    // it), but the rest of the app wants localhost — bounce now that the
    // server holds the login. Nothing needs to cross the origin boundary.
    if (location.hostname === "127.0.0.1" && !lastError) {
      const port = location.port ? ":" + location.port : "";
      location.replace(location.protocol + "//localhost" + port + location.pathname + location.search);
      return;
    }
    await loadStatus();
    render();
  }

  function loadSdk() {
    if (window.Spotify) return Promise.resolve(window.Spotify);
    return new Promise((resolve) => {
      window.onSpotifyWebPlaybackSDKReady = () => resolve(window.Spotify);
      const script = document.createElement("script");
      script.src = "https://sdk.scdn.co/spotify-player.js";
      document.head.appendChild(script);
    });
  }

  function ensurePlayer() {
    if (playerReady) return playerReady;
    playerReady = (async () => {
      const SpotifySdk = await loadSdk();
      const p = new SpotifySdk.Player({
        name: "Library",
        getOAuthToken: async (cb) => cb(await getValidAccessToken()),
        volume: 0.8,
      });
      p.addListener("ready", ({ device_id }) => {
        deviceId = device_id;
      });
      p.addListener("not_ready", () => {
        deviceId = null;
      });
      p.addListener("initialization_error", ({ message }) => {
        lastError = message;
        render();
      });
      p.addListener("authentication_error", ({ message }) => {
        // Drop this tab's borrowed token; the server decides whether the
        // login itself is gone (its next refresh tells).
        lastError = message;
        access = null;
        loadStatus().then(render);
      });
      p.addListener("account_error", () => {
        lastError = "Spotify Premium is required for in-app playback.";
        render();
      });
      p.addListener("player_state_changed", (state) => {
        if (!wanted && state && !state.paused) {
          p.pause().catch(() => {});
          return;
        }
        stateListener?.(state);
      });
      await p.connect();
      player = p;
      return p;
    })();
    return playerReady;
  }

  async function waitForDevice(timeoutMs) {
    const start = Date.now();
    while (!deviceId && Date.now() - start < timeoutMs) {
      await new Promise((r) => setTimeout(r, 150));
    }
    return deviceId;
  }

  /// Play `spotifyIds` (bare track ids, the first one now and the rest
  /// after it, back to back) on this app's Spotify Connect device,
  /// creating the device (and prompting the SDK's own connection
  /// handshake) on first use. Returns once playback has been requested —
  /// UI state (playing/paused) comes from `player_state_changed` events.
  /// `positionMs` resumes mid-track (a transfer from another device).
  /// `isCurrent` says whether the caller still wants this track: the
  /// device can take seconds to come online, and a request sent after the
  /// user has moved on would start it underneath the next source.
  async function play(spotifyIds, positionMs = 0, isCurrent = () => true) {
    await ensurePlayer();
    const device = await waitForDevice(8000);
    if (!device) throw new Error("Spotify player didn't come online in time.");
    const token = await getValidAccessToken();
    if (!isCurrent()) return;
    wanted = true;
    const res = await fetch(Backend.url(`https://api.spotify.com/v1/me/player/play?device_id=${device}`), {
      method: "PUT",
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: JSON.stringify({ uris: spotifyIds.map((id) => `spotify:track:${id}`), position_ms: Math.round(positionMs) }),
    });
    if (!res.ok && res.status !== 204) {
      throw new Error(`Spotify refused to play (${res.status}).`);
    }
  }

  /// Replaces the single active `player_state_changed` callback (the SDK
  /// listener itself is registered once, in `ensurePlayer`) — callers
  /// switching between tracks just call this again rather than stacking
  /// listeners.
  function setStateListener(cb) {
    stateListener = cb;
  }

  async function resume() {
    if (player) await player.resume();
  }

  /// Unlike the iframe-based providers, Spotify plays through a Connect
  /// device that keeps streaming even after the dock's visible surface is
  /// torn down or swapped to a different source — it has to be told to
  /// stop explicitly.
  async function pause() {
    if (player) await player.pause();
  }

  /// The dock moved off this track: pause, and keep pausing a play request
  /// still in flight once the device starts it.
  function release() {
    wanted = false;
    player?.pause().catch(() => {});
  }

  /// Raw SDK state (position/duration in ms, paused, current track id) —
  /// polled from Player's progress ticker since, unlike YouTube's IFrame
  /// API, the SDK only pushes `player_state_changed` on play/pause/seek/
  /// track-change, not continuously.
  async function getCurrentState() {
    return player ? player.getCurrentState() : null;
  }

  async function seek(positionMs) {
    if (player) await player.seek(positionMs);
  }

  /// `volume` is 0..1 — the SDK's own scale — unlike the bar's 0..100 UI
  /// slider or YouTube's IFrame API, which each use their own range.
  async function setVolume(volume) {
    if (player) await player.setVolume(volume);
  }

  let editingClientId = false;

  function renderClientIdForm(cancelable) {
    const existing = getClientId();
    panelEl.appendChild(
      el("p", {
        className: "hint",
        text: existing
          ? "Update the Client ID, or cancel to keep the current one."
          : "Enter your Spotify app’s Client ID for Premium playback. This login is shared by devices using this server.",
      })
    );
    const input = el("input", { type: "text", placeholder: "Client ID", value: existing });
    const buttons = [
      el("button", {
        className: "btn btn-sm",
        type: "button",
        text: "Save",
        onclick: async () => {
          const id = input.value.trim();
          if (!id) return;
          try {
            await sendJson("PUT", "/api/spotify/client", { client_id: id });
            lastError = "";
            editingClientId = false;
          } catch (e) {
            lastError = e.message;
          }
          await loadStatus();
          render();
        },
      }),
    ];
    if (cancelable) {
      buttons.push(
        el("button", {
          className: "btn btn-sm",
          type: "button",
          text: "Cancel",
          onclick: () => {
            editingClientId = false;
            render();
          },
        })
      );
    }
    panelEl.appendChild(el("div", { className: "rail-foot-row flex gap-1.5" }, [input, ...buttons]));
    panelEl.appendChild(
      el("div", { className: "redirect-box mt-2 flex items-center gap-1.5 border border-base-300 bg-base-200 pt-[5px] pr-1.5 pb-[5px] pl-2 [&_code]:flex-1 [&_code]:min-w-0 [&_code]:overflow-hidden [&_code]:text-ellipsis [&_code]:whitespace-nowrap [&_code]:font-sans [&_code]:text-[11px]" }, [
        el("code", { text: REDIRECT_URI }),
        el("button", {
          className: "btn btn-sm",
          type: "button",
          text: "Copy",
          onclick: () => navigator.clipboard?.writeText(REDIRECT_URI),
        }),
      ])
    );
    panelEl.appendChild(
      el("p", { className: "hint", style: "margin-top: 8px;" }, [
        document.createTextNode("Add this exact Redirect URI in your "),
        el("a", { href: "https://developer.spotify.com/dashboard", target: "_blank", rel: "noopener noreferrer", text: "Spotify app settings" }),
        document.createTextNode(", including the final slash."),
      ])
    );
  }

  function render() {
    panelEl.innerHTML = "";
    const dot = el("span", { className: "dot [.rail-foot-label_&]:w-1.5 [.rail-foot-label_&]:h-1.5 [.rail-foot-label_&]:rounded-[50%] [.rail-foot-label_&]:bg-base-content/48 [.rail-foot-label_&]:flex-none [.rail-foot-label_&.on]:bg-secondary [.stamp_&]:w-[7px] [.stamp_&]:h-[7px] [.stamp_&]:rounded-[50%] [.stamp_&]:bg-base-content/48 [.stamp_&]:flex-none [.edition-dots_&]:w-[7px] [.edition-dots_&]:h-[7px] [.edition-dots_&]:rounded-[50%]" + (isConnected() ? " on" : "") });
    const label = el("span", { text: isConnected() ? "Spotify connected" : "Spotify" });
    panelEl.appendChild(el("p", { className: "rail-foot-label flex items-center gap-1.5 font-sans text-[11px] text-base-content/68 mt-0 mr-0 mb-2 ml-0" }, [dot, label]));
    if (!statusLoaded) return;

    if (isConnected()) {
      panelEl.appendChild(
        el("button", {
          className: "btn btn-sm",
          type: "button",
          onclick: disconnect,
          text: "Disconnect",
          title: "Logs Spotify out on every device: the login is shared through this server.",
        })
      );
    } else if (getClientId() && !editingClientId) {
      panelEl.appendChild(
        el("div", { className: "rail-foot-row flex gap-1.5" }, [
          el("button", { className: "btn btn-sm", type: "button", onclick: startConnect, text: "Connect" }),
          el("button", {
            className: "btn btn-sm",
            type: "button",
            text: "Edit",
            onclick: () => {
              editingClientId = true;
              render();
            },
          }),
        ])
      );
    } else {
      renderClientIdForm(!!getClientId());
    }

    if (lastError) {
      panelEl.appendChild(el("p", { className: "rail-foot-error mt-2 mr-0 mb-0 ml-0 text-error text-[12px]", text: lastError }));
    }
  }

  return {
    ready,
    render,
    handleRedirect,
    isConnected,
    play,
    resume,
    pause,
    release,
    setStateListener,
    getCurrentState,
    seek,
    setVolume,
  };
})();

export const SPOTIFY_TRACK_PREFIX = "https://open.spotify.com/track/";
