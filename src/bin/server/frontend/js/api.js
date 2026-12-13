// @ts-check
import { railStatus } from "./dom.js";
import { LibraryChanges } from "./library-changes.js";

export async function api(path) {
  const res = await fetch(path);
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
  const res = await fetch(path, {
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
  const res = await fetch(path, {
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
  const res = await fetch(path, { method: "DELETE" });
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
