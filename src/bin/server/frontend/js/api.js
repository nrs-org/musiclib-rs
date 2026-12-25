// @ts-check
import { Backend } from "./backend.js";
import { railStatus } from "./dom.js";
import { LibraryChanges } from "./library-changes.js";

// A request that never reached the server (offline, server down) makes the
// hosted app look for another one (`Backend`).
//
// While any request is in flight for a moment, `<html data-busy>` is set (a
// thin bar at the top of the window, see app.css): on a slow server a tap
// otherwise shows nothing until the answer comes.
let inflight = 0;
let busyTimer = 0;
const track = (/** @type {Promise<Response>} */ p) => {
  inflight++;
  if (!busyTimer) {
    busyTimer = window.setTimeout(() => {
      busyTimer = 0;
      if (inflight > 0) document.documentElement.dataset.busy = "";
    }, 200);
  }
  const done = () => {
    if (--inflight === 0) {
      clearTimeout(busyTimer);
      busyTimer = 0;
      delete document.documentElement.dataset.busy;
    }
  };
  p.then(done, done);
  return p;
};

// The server lets the browser reuse library answers for a while and show
// older ones while it fetches fresh ones (`Cache-Control`, see respond.rs).
// After this page's own edit those would show the old data, so for a short
// while every read revalidates (a 304 with no body when nothing changed).
let revalidateUntil = 0;
const wrote = (path) => {
  // Playback commands and reports don't touch what the cached reads show.
  if (!/^\/api\/(playback|spotify|discord|radio)\//.test(path)) revalidateUntil = Date.now() + 20_000;
};

const send = (path, init) =>
  track(fetch(Backend.url(path), !init?.method && Date.now() < revalidateUntil ? { ...init, cache: "no-cache" } : init)).catch((err) => {
    Backend.failed();
    throw err;
  });

/** @param {string} path @param {RequestInit} [init] */
export async function api(path, init) {
  const res = await send(path, init);
  if (!res.ok) {
    let message = res.statusText;
    try {
      message = (await res.json()).message || message;
    } catch {}
    throw new Error(message || `request failed (${res.status})`);
  }
  return res.json();
}

export async function postJson(path, payload) {
  const res = await send(path, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    let message = res.statusText;
    try {
      message = (await res.json()).message || message;
    } catch {}
    throw new Error(message || `request failed (${res.status})`);
  }
  wrote(path);
  LibraryChanges.wrote(path);
  return res.json();
}

export async function patchJson(path, payload) {
  const res = await send(path, {
    method: "PATCH",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    let message = res.statusText;
    try {
      message = (await res.json()).message || message;
    } catch {}
    throw new Error(message || `request failed (${res.status})`);
  }
  wrote(path);
  return res.json();
}

export async function del(path) {
  const res = await send(path, { method: "DELETE" });
  if (!res.ok) {
    let message = res.statusText;
    try {
      message = (await res.json()).message || message;
    } catch {}
    throw new Error(message || `request failed (${res.status})`);
  }
  wrote(path);
  LibraryChanges.wrote(path);
  return res.json();
}

/** @type {HTMLElement | null} */
let toast = null;
let toastTimer = 0;

function showToast(/** @type {string} */ text) {
  clearTimeout(toastTimer);
  if (!toast) {
    toast = document.createElement("div");
    toast.className = "app-toast";
    toast.setAttribute("role", "status");
    document.body.append(toast);
  }
  toast.textContent = text;
  toast.classList.toggle("show", !!text);
  if (text) toastTimer = window.setTimeout(() => toast?.classList.remove("show"), 4000);
}

// The status line is part of the Search page. When it isn't on screen
// (another page, or scrolled away) the message pops up instead.
export function setStatus(text) {
  railStatus.hidden = !text;
  railStatus.textContent = text || "";
  const r = railStatus.getBoundingClientRect();
  const seen = r.height > 0 && r.bottom > 0 && r.top < window.innerHeight;
  if (text && !seen) showToast(text);
  else if (toast) showToast("");
}

export function catalogNo(id) {
  return "No. " + String(id).padStart(6, "0");
}

export function friendlyDate(raw) {
  if (!raw) return null;
  return raw.split(" ")[0];
}

export function friendlyType(t) {
  return (t || "unknown").replace(/_/g, " ");
}
