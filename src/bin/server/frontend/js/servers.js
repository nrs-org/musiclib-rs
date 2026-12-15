// @ts-check
// The hosted app's servers: the first-run screen, the Settings list, and the
// note that says which one is serving. Does nothing when musiclib serves the
// app itself (`Backend.hosted` is false).
import { Backend } from "./backend.js";
import { el } from "./util.js";

const note = document.getElementById("backend-note");

function renderNote() {
  if (!note || !Backend.hosted || !Backend.servers.length) return;
  const anyUp = Backend.servers.some((b) => Backend.isUp(b.url));
  const checked = Backend.servers.every((b) => Backend.isUp(b.url) !== undefined);
  if (Backend.preferredBack) {
    const first = Backend.servers[0];
    note.replaceChildren(
      document.createTextNode(`${first.name} is reachable again. `),
      el("button", { type: "button", className: "btn btn-sm", text: `Switch to ${first.name}`, onclick: () => Backend.use(first.url) })
    );
    note.hidden = false;
  } else if (checked && !anyUp) {
    note.textContent = "No server is reachable. Are you on the tailnet?";
    note.hidden = false;
  } else {
    note.hidden = true;
  }
}
window.addEventListener("backendstate", renderNote);

/** The two-field form: name + address per server, in preference order. */
function form(onSaved) {
  const rows = (Backend.servers.length ? Backend.servers : [{ name: "PC", url: "" }, { name: "Edge", url: "" }]).map((b) => ({ ...b }));
  const list = el("div", { className: "servers-form grid gap-3.5" });
  const draw = () => {
    list.replaceChildren(
      ...rows.map((row, i) =>
        el("div", { className: "servers-row grid grid-cols-[120px_1fr_auto] gap-2 items-center max-[560px]:grid-cols-[1fr_auto]" }, [
          el("input", { type: "text", className: "servers-input servers-name", placeholder: "Name", value: row.name, "aria-label": "Server name", oninput: (e) => (row.name = e.target.value) }),
          el("input", { type: "url", className: "servers-input servers-url max-[560px]:[.servers-row_&]:col-span-full max-[560px]:[.servers-row_&]:[grid-row:2]", placeholder: "https://pc.example.ts.net", value: row.url, "aria-label": "Server address", autocomplete: "off", spellcheck: "false", oninput: (e) => (row.url = e.target.value) }),
          el("button", { type: "button", className: "btn btn-sm servers-remove", text: "Remove", onclick: () => { rows.splice(i, 1); draw(); } }),
        ])
      ),
      el("button", { type: "button", className: "btn btn-sm", text: "Add a server", onclick: () => { rows.push({ name: "", url: "" }); draw(); } })
    );
  };
  draw();
  const save = el("button", {
    type: "button", className: "btn btn-primary", text: "Save",
    onclick: () => { Backend.save(rows.filter((r) => r.url.trim())); onSaved?.(); },
  });
  return el("div", {}, [list, el("div", { className: "servers-actions mt-4.5" }, [save])]);
}

/** Settings → App → Servers (hosted app only). */
export function serversSection() {
  if (!Backend.hosted) return null;
  const status = el("ul", { className: "servers-status list-none mt-0 mr-0 mb-3 ml-0 p-0 grid gap-1.5 [&_li]:flex [&_li]:items-center [&_li]:justify-between [&_li]:gap-2.5" });
  const draw = () => {
    status.replaceChildren(
      ...Backend.servers.map((b) => {
        const ok = Backend.isUp(b.url);
        const here = b.url === Backend.active;
        const why = ok === false ? Backend.error(b.url) : null;
        return el("li", {}, [
          el("span", {}, [
            document.createTextNode(`${ok === undefined ? "…" : ok ? "●" : "○"} ${b.name}${here ? " (in use)" : ""}`),
            why ? el("small", { className: "servers-why text-error", text: ` — ${why}` }) : null,
          ].filter(Boolean)),
          here ? null : el("button", { type: "button", className: "btn btn-sm", text: "Use", onclick: () => Backend.use(b.url) }),
        ].filter(Boolean));
      })
    );
  };
  draw();
  window.addEventListener("backendstate", draw);
  return el("div", { className: "settings-section [.settings-section+&]:mt-9 [&_h2]:[font-family:var(--serif)] [&_h2]:text-[20px] [&_h2]:font-medium [&_h2]:mt-0 [&_h2]:mr-0 [&_h2]:mb-1 [&_h2]:ml-0" }, [
    el("h2", { text: "Servers" }),
    el("p", { className: "sub", text: "This app is hosted separately and talks to your servers directly, the first one when it answers, the next when it doesn't. Each must allow this address (MUSICLIB_CORS_ORIGINS)." }),
    status,
    form(),
  ]);
}

// First run: nothing to talk to yet.
if (Backend.needsSetup()) {
  const overlay = el("div", { className: "servers-setup fixed inset-0 z-200 overflow-auto flex justify-center items-start pt-[calc(40px_+_var(--safe-t))] pr-5 pb-10 pl-5 bg-base-100" }, [
    el("div", { className: "servers-card w-full max-w-[560px]" }, [
      el("h1", { className: "page-title font-(family-name:--font-display) text-[clamp(26px,_4vw,_36px)] font-bold tracking-[-.03em] leading-[1.05] m-0 max-[760px]:text-[28px] mt-0 [.settings-view>&]:col-span-full [.page>&]:mb-4.5 [.page_.playlists-index>&]:mb-4.5 [.servers-card_&]:mb-2", text: "Connect to your servers" }),
      el("p", { className: "servers-lede mt-0 mr-0 mb-6 ml-0 text-base-content/68 leading-[1.5]", text: "Enter the addresses of your PC server and, optionally, the always-on edge. The first one is used when it answers; the next takes over when it doesn't." }),
      form(() => location.reload()),
    ]),
  ]);
  document.body.append(overlay);
}
