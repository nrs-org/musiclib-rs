// @ts-check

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
  return node;
}
