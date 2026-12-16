// @ts-check
import { el } from "./util.js";

/** @type {{ menu: HTMLElement, opener: HTMLElement } | null} */
let open = null;

function close() {
  if (!open) return;
  open.menu.remove();
  open.opener.setAttribute("aria-expanded", "false");
  open = null;
  document.removeEventListener("pointerdown", onOutside, true);
  document.removeEventListener("keydown", onKey, true);
  document.removeEventListener("scroll", close, true);
}

/** @param {Event} e */
function onOutside(e) {
  if (open && !open.menu.contains(/** @type {Node} */ (e.target)) && !open.opener.contains(/** @type {Node} */ (e.target))) close();
}

/** @param {KeyboardEvent} e */
function onKey(e) {
  if (e.key === "Escape") {
    const opener = open?.opener;
    close();
    opener?.focus();
  }
}

/**
 * A "⋯" button that opens a small action menu: for rows that have no room
 * for several buttons. `items()` is read when the menu opens, so labels can
 * reflect the current state. An item's `onclick` gets the button, for
 * actions that open their own popover from it.
 * @param {string} className
 * @param {string} label
 * @param {() => { label: string, disabled?: boolean, onclick: (opener: HTMLElement) => void }[]} items
 */
export function rowMenuButton(className, label, items) {
  const btn = el("button", { className, type: "button", "aria-label": label, title: label, "aria-haspopup": "menu", "aria-expanded": "false" });
  btn.innerHTML =
    '<svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><circle cx="5" cy="12" r="1.8"/><circle cx="12" cy="12" r="1.8"/><circle cx="19" cy="12" r="1.8"/></svg>';
  btn.onclick = (e) => {
    e.stopPropagation();
    if (open?.opener === btn) return close();
    close();
    const menu = el(
      "div",
      { className: "fixed z-90 min-w-52 max-w-[calc(100vw-16px)] border border-base-300 bg-base-100 py-1 [box-shadow:0_12px_28px_rgba(0,0,0,.25)]", role: "menu" },
      items().map((it) =>
        el("button", {
          type: "button",
          role: "menuitem",
          disabled: !!it.disabled,
          className: "flex w-full items-center px-4 py-3 text-left text-[15px] bg-transparent border-0 cursor-pointer hover:bg-base-200 active:bg-base-200 disabled:opacity-40 disabled:cursor-default",
          text: it.label,
          onclick: (ev) => {
            ev.stopPropagation();
            close();
            it.onclick(btn);
          },
        })
      )
    );
    document.body.appendChild(menu);
    // Under the button, right edges together; above it when there is no room below.
    const r = btn.getBoundingClientRect();
    const w = menu.offsetWidth;
    const h = menu.offsetHeight;
    menu.style.left = `${Math.max(8, Math.min(r.right - w, innerWidth - w - 8))}px`;
    menu.style.top = `${r.bottom + h + 8 > innerHeight ? Math.max(8, r.top - h) : r.bottom}px`;
    open = { menu, opener: btn };
    btn.setAttribute("aria-expanded", "true");
    document.addEventListener("pointerdown", onOutside, true);
    document.addEventListener("keydown", onKey, true);
    document.addEventListener("scroll", close, true);
    /** @type {HTMLElement | null} */ (menu.querySelector("button:not([disabled])"))?.focus();
  };
  return btn;
}
