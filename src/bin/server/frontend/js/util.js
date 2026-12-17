// @ts-check

// Form controls get their daisyUI component classes here, so call sites only
// say what the control is. `data-bare` opts out (controls inside a wrapper
// that already draws the field, like `.input` labels).
const CONTROL_CLASS = {
  select: "select select-sm",
  textarea: "textarea textarea-sm w-full",
  checkbox: "checkbox checkbox-sm",
  radio: "radio radio-sm",
  range: "range range-xs range-primary",
  text: "input input-sm",
  search: "input input-sm",
  url: "input input-sm",
  password: "input input-sm",
  number: "input input-sm",
};
/// Sets the `--fill` the flat bar paints its filled part from.
export function paintRange(input) {
  const min = Number(input.min) || 0;
  const span = (Number(input.max) || 100) - min;
  const pct = span > 0 ? ((Number(input.value) - min) / span) * 100 : 0;
  input.style.setProperty("--fill", `${pct}%`);
}

// Sliders are flat bars (`.bar-range`: the thumb is only the drag handle),
// kept painted when the user drags and when code sets `.value`.
function flattenRange(node) {
  node.classList.add("bar-range");
  const own = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  Object.defineProperty(node, "value", {
    configurable: true,
    get() {
      return own.get.call(this);
    },
    set(v) {
      own.set.call(this, v);
      paintRange(this);
    },
  });
  node.addEventListener("input", () => paintRange(node));
  paintRange(node);
}

// The hover preview on flat sliders (`--hover`, see pages.css): where the
// pointer is along the bar, as the value it would set. The invisible
// thumb is 12px, so the value runs between its centers.
const THUMB_PX = 12;
document.addEventListener("pointermove", (e) => {
  const t = e.target;
  if (!(t instanceof HTMLInputElement) || !t.classList.contains("bar-range") || t.disabled || e.pointerType === "touch") return;
  const r = t.getBoundingClientRect();
  const span = r.width - THUMB_PX;
  if (span <= 0) return;
  const pct = Math.min(1, Math.max(0, (e.clientX - r.left - THUMB_PX / 2) / span)) * 100;
  t.style.setProperty("--hover", `${pct}%`);
});
document.addEventListener("pointerout", (e) => {
  if (e.target instanceof HTMLInputElement && e.target.classList.contains("bar-range")) e.target.style.removeProperty("--hover");
});

function daisify(node) {
  if (node.hasAttribute("data-bare")) return;
  const tag = node.tagName.toLowerCase();
  if (tag === "details") return collapsify(node);
  const kind = tag === "input" ? node.type : tag;
  const cls = CONTROL_CLASS[kind];
  if (cls) node.className = `${cls} ${node.className}`.trim();
  if (kind === "range") flattenRange(node);
}

// <details> becomes a daisyUI collapse: the summary is the title and every
// other child moves into the content box.
function collapsify(node) {
  node.className = `collapse collapse-arrow border border-base-300 bg-base-100 ${node.className}`.trim();
  const summary = node.querySelector(":scope > summary");
  summary?.classList.add("collapse-title");
  const body = document.createElement("div");
  body.className = "collapse-content";
  for (const child of [...node.children]) if (child !== summary) body.appendChild(child);
  node.appendChild(body);
}

export function el(tag, attrs, children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined) continue;
    if (k === "text") node.textContent = v;
    else if (k === "className") node.className = v;
    else if (k.startsWith("on") && typeof v === "function") node[k] = v;
    else if (typeof v === "boolean" && !k.startsWith("aria-")) {
      // Plain HTML boolean attributes (disabled, allowfullscreen, ...) are
      // presence-based: any value, including the string "false", means
      // true. ARIA state attributes are the opposite — they need the
      // literal "true"/"false" string — so those still fall through below.
      if (v) node.setAttribute(k, "");
    } else {
      node.setAttribute(k, typeof v === "boolean" ? String(v) : v);
    }
  }
  for (const c of children || []) {
    if (c) node.appendChild(c);
  }
  daisify(node);
  return node;
}
