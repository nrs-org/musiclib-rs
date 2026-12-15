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
      el("button", { type: "button", className: "btn btn-sm btn-outline", text: `Switch to ${first.name}`, onclick: () => Backend.use(first.url) })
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
  const list = el("div", { className: "servers-form" });
  const draw = () => {
    list.replaceChildren(
      ...rows.map((row, i) =>
        el("div", { className: "servers-row" }, [
          el("input", { type: "text", className: "servers-input servers-name", placeholder: "Name", value: row.name, "aria-label": "Server name", oninput: (e) => (row.name = e.target.value) }),
          el("input", { type: "url", className: "servers-input servers-url", placeholder: "https://pc.example.ts.net", value: row.url, "aria-label": "Server address", autocomplete: "off", spellcheck: "false", oninput: (e) => (row.url = e.target.value) }),
          el("button", { type: "button", className: "btn btn-sm btn-outline servers-remove", text: "Remove", onclick: () => { rows.splice(i, 1); draw(); } }),
        ])
      ),
      el("button", { type: "button", className: "btn btn-sm btn-outline", text: "Add a server", onclick: () => { rows.push({ name: "", url: "" }); draw(); } })
    );
  };
  draw();
  const save = el("button", {
    type: "button", className: "btn btn-primary", text: "Save",
    onclick: () => { Backend.save(rows.filter((r) => r.url.trim())); onSaved?.(); },
  });
  return el("div", {}, [list, el("div", { className: "servers-actions" }, [save])]);
}

/** Settings → App → Servers (hosted app only). */
export function serversSection() {
  if (!Backend.hosted) return null;
  const status = el("ul", { className: "servers-status" });
  const draw = () => {
    status.replaceChildren(
      ...Backend.servers.map((b) => {
        const ok = Backend.isUp(b.url);
        const here = b.url === Backend.active;
        const why = ok === false ? Backend.error(b.url) : null;
        return el("li", {}, [
          el("span", {}, [
            document.createTextNode(`${ok === undefined ? "…" : ok ? "●" : "○"} ${b.name}${here ? " (in use)" : ""}`),
            why ? el("small", { className: "servers-why", text: ` — ${why}` }) : null,
          ].filter(Boolean)),
          here ? null : el("button", { type: "button", className: "btn btn-sm btn-outline", text: "Use", onclick: () => Backend.use(b.url) }),
        ].filter(Boolean));
      })
    );
  };
  draw();
  window.addEventListener("backendstate", draw);
  return el("div", { className: "settings-section" }, [
    el("h2", { text: "Servers" }),
    el("p", { className: "sub", text: "This app is hosted separately and talks to your servers directly, the first one when it answers, the next when it doesn't. Each must allow this address (MUSICLIB_CORS_ORIGINS)." }),
    status,
    form(),
  ]);
}

// First run: nothing to talk to yet.
if (Backend.needsSetup()) {
  const overlay = el("div", { className: "servers-setup" }, [
    el("div", { className: "servers-card" }, [
      el("h1", { className: "page-title", text: "Connect to your servers" }),
      el("p", { className: "servers-lede", text: "Enter the addresses of your PC server and, optionally, the always-on edge. The first one is used when it answers; the next takes over when it doesn't." }),
      form(() => location.reload()),
    ]),
  ]);
  document.body.append(overlay);
}
