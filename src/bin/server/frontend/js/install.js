// @ts-check
// "Install app" (PWA) status and button for the Settings page. Chrome fires
// `beforeinstallprompt` once the page is installable; iOS never does, so it
// gets the Share-sheet instructions instead.
import { el } from "./util.js";

/** @type {any} */
let deferred = null;
const listeners = new Set();
const notify = () => listeners.forEach((fn) => fn());

addEventListener("beforeinstallprompt", (e) => {
  e.preventDefault();
  deferred = e;
  notify();
});
addEventListener("appinstalled", () => { deferred = null; notify(); });

const standalone = () => matchMedia("(display-mode: standalone)").matches || /** @type {any} */ (navigator).standalone === true;
const ios = () => /iphone|ipad|ipod/i.test(navigator.userAgent);

export function installSection() {
  const body = el("div", {});
  let attached = false;
  const render = async () => {
    if (body.isConnected) attached = true;
    else if (attached) { listeners.delete(render); return; }
    body.replaceChildren();
    if (standalone()) {
      body.append(el("p", { text: "Running as an installed app." }));
      return;
    }
    if (deferred) {
      body.append(
        el("p", { className: "sub", text: "Install musiclib on this device for a full-screen player with its own icon." }),
        el("button", {
          type: "button", className: "btn btn-primary", text: "Install musiclib",
          onclick: async () => { const p = deferred; deferred = null; notify(); await p.prompt(); },
        })
      );
      return;
    }
    const reg = "serviceWorker" in navigator ? await navigator.serviceWorker.getRegistration() : null;
    const why = [];
    if (!isSecureContext) why.push(`This page is not secure (${location.origin}): installing needs HTTPS, such as the Tailscale address.`);
    else if (!("serviceWorker" in navigator)) why.push("This browser has no service workers.");
    else if (!reg) why.push("The service worker isn't registered yet: reload the page once.");
    body.append(
      el("p", { className: "sub", text: ios()
        ? "On iPhone and iPad: Share → Add to Home Screen (Safari only)."
        : "Not offered by the browser (yet). In Chrome try the ⋮ menu → Install app (or Add to Home screen)." }),
      ...why.map((t) => el("p", { className: "sub", text: t }))
    );
  };
  listeners.add(render);
  render();
  return el("div", { className: "settings-section [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [el("h2", { text: "Install" }), body]);
}
