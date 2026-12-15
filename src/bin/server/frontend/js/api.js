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

const send = (path, init) =>
  track(fetch(Backend.url(path), init)).catch((err) => {
    Backend.failed();
    throw err;
  });

export async function api(path) {
  const res = await send(path);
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
  LibraryChanges.wrote(path);
  return res.json();
}

export function setStatus(text) {
  railStatus.hidden = !text;
  railStatus.textContent = text || "";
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
