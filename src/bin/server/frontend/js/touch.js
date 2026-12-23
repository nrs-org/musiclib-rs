// @ts-check
// Touch behaviour for phones: swipe gestures, the mini-player's "more" sheet
// and light haptics. Everything proxies the existing controls (`.click()`),
// so the player keeps one source of truth.

const $ = (/** @type {string} */ id) => document.getElementById(id);
const phone = () => matchMedia("(max-width: 760px)").matches;
const reduced = () => matchMedia("(prefers-reduced-motion: reduce)").matches;
const buzz = (ms = 8) => { try { navigator.vibrate?.(ms); } catch {} };

/**
 * A horizontal/vertical drag on `target` that follows the finger.
 * `axis` is "x" or "y"; `onEnd(dx or dy, velocity)` returns true when the
 * gesture committed (the element then stays where `onEnd` leaves it).
 */
function drag(target, { axis, start, move, end, ignore }) {
  let id = -1, x0 = 0, y0 = 0, t0 = 0, active = false, dead = false, d = 0;
  target.addEventListener("pointerdown", (e) => {
    if (e.pointerType === "mouse" || e.button > 0 || !phone()) return;
    if (ignore && e.target instanceof Element && e.target.closest(ignore)) return;
    id = e.pointerId; x0 = e.clientX; y0 = e.clientY; t0 = e.timeStamp; active = false; dead = false; d = 0;
  });
  target.addEventListener("pointermove", (e) => {
    if (e.pointerId !== id || dead) return;
    const dx = e.clientX - x0, dy = e.clientY - y0;
    if (!active) {
      const main = axis === "x" ? Math.abs(dx) : Math.abs(dy);
      const cross = axis === "x" ? Math.abs(dy) : Math.abs(dx);
      if (cross > 10 && cross > main) { dead = true; return; }
      if (main < 10) return;
      active = true;
      target.setPointerCapture(id);
      start?.();
    }
    d = axis === "x" ? dx : dy;
    move(d);
  });
  const finish = (/** @type {PointerEvent} */ e) => {
    if (e.pointerId !== id) return;
    id = -1;
    if (!active) return;
    active = false;
    const v = d / Math.max(1, e.timeStamp - t0); // px/ms
    // The pointerup that ends a drag must not also click what's under it.
    const stop = (/** @type {Event} */ c) => c.stopPropagation();
    target.addEventListener("click", stop, true);
    target.dataset.dragged = "1";
    setTimeout(() => { target.removeEventListener("click", stop, true); delete target.dataset.dragged; }, 60);
    end(d, v, e.type === "pointercancel");
  };
  target.addEventListener("pointerup", finish);
  target.addEventListener("pointercancel", finish);
}

const spring = (el, to, ms = 200) => {
  el.style.transition = reduced() ? "none" : `transform ${ms}ms cubic-bezier(.2,.8,.2,1), opacity ${ms}ms ease`;
  el.style.transform = to;
  const clear = () => { el.style.transition = ""; el.style.transform = ""; el.style.opacity = ""; };
  setTimeout(clear, ms + 30);
};

// ---- Mini-player: swipe sideways to skip, up to open Now playing ----------
const bar = $("player-bar");
const barLeft = bar?.querySelector(".player-bar-left");
if (bar && barLeft) {
  const el = /** @type {HTMLElement} */ (barLeft);
  el.style.touchAction = "none";
  drag(el, {
    axis: "x",
    ignore: "input",
    move: (dx) => { el.style.transform = `translateX(${dx * 0.6}px)`; el.style.opacity = String(1 - Math.min(Math.abs(dx), 160) / 320); },
    end: (dx, v) => {
      const go = Math.abs(dx) > 70 || Math.abs(v) > 0.5;
      if (go) {
        buzz();
        const btn = $(dx < 0 ? "player-bar-next" : "player-bar-prev");
        if (btn instanceof HTMLButtonElement && !btn.disabled) btn.click();
      }
      spring(el, "translateX(0)");
    },
  });
}
if (bar) {
  const el = /** @type {HTMLElement} */ (bar);
  el.style.touchAction = "none";
  drag(el, {
    axis: "y",
    ignore: "input",
    move: () => {},
    end: (dy, v) => {
      if (dy < -40 || v < -0.4) {
        buzz();
        if (document.body.dataset.page !== "player") /** @type {HTMLElement|null} */ (document.querySelector(".tabbar [data-mode=player]"))?.click();
      }
    },
  });
}

// ---- Mini-player taps: open the Playing tab, not the song's details --------
// On a phone the bar's art, title, artists and playlist all mean "show me
// what's playing"; the Playing page has the links to the details.
barLeft?.addEventListener("click", (e) => {
  if (!phone() || document.body.dataset.page === "player" || /** @type {HTMLElement} */ (barLeft).dataset.dragged) return;
  e.preventDefault();
  e.stopPropagation();
  /** @type {HTMLElement|null} */ (document.querySelector(".tabbar [data-mode=player]"))?.click();
}, true);

// ---- Now-playing drawer: swipe its header down to dismiss -----------------
const drawer = $("np-drawer");
const npHead = drawer?.querySelector(".np-head");
if (drawer && npHead) {
  const head = /** @type {HTMLElement} */ (npHead);
  head.style.touchAction = "none";
  drag(head, {
    axis: "y",
    ignore: "button, [role=tab]",
    move: (dy) => { if (dy > 0) { drawer.style.transform = `translateY(${dy}px)`; drawer.style.opacity = String(1 - Math.min(dy, 240) / 400); } },
    end: (dy, v) => {
      if (dy > 90 || v > 0.5) { buzz(); drawer.style.transform = ""; drawer.style.opacity = ""; $("np-close")?.click(); }
      else spring(drawer, "translateY(0)");
    },
  });
}

// ---- Queue rows: swipe left to remove --------------------------------------
const queue = $("player-dock-queue");
if (queue) {
  /** @type {HTMLElement|null} */
  let row = null;
  queue.addEventListener("pointerdown", (e) => {
    row = e.target instanceof Element ? /** @type {HTMLElement|null} */ (e.target.closest(".player-dock-queue-row")) : null;
  }, true);
  drag(queue, {
    axis: "x",
    ignore: ".player-dock-queue-remove, .player-dock-queue-label",
    start: () => { if (row) row.style.touchAction = "pan-y"; },
    move: (dx) => { if (row && dx < 0) { row.style.transform = `translateX(${dx}px)`; row.style.opacity = String(1 - Math.min(-dx, 200) / 260); } },
    end: (dx, v) => {
      const r = row; row = null;
      if (!r) return;
      const rm = /** @type {HTMLButtonElement|null} */ (r.querySelector(".player-dock-queue-remove"));
      if ((dx < -90 || v < -0.5) && rm && !rm.disabled) {
        buzz(12);
        r.style.transition = reduced() ? "none" : "transform .18s ease, opacity .18s ease";
        r.style.transform = "translateX(-100%)"; r.style.opacity = "0";
        setTimeout(() => rm.click(), reduced() ? 0 : 160);
      } else spring(r, "translateX(0)");
    },
  });
  queue.style.touchAction = "pan-y";
}

// ---- "More" sheet: the controls the mini-player hasn't room for ------------
const moreBtn = $("player-bar-more");
if (moreBtn) {
  const proxy = (id) => /** @type {HTMLElement|null} */ ($(id));
  const sheet = document.createElement("dialog");
  sheet.className = "modal modal-bottom";
  sheet.setAttribute("aria-label", "Player controls");
  sheet.innerHTML = `
    <div class="modal-box flex flex-col gap-3">
      <div class="sheet-grip mx-auto h-1 w-10 rounded-full bg-base-300" aria-hidden="true"></div>
      <div class="grid grid-cols-4 gap-2">
        <button type="button" class="btn btn-soft h-auto min-h-18 flex-col gap-1 px-1 text-xs" data-p="player-bar-shuffle"><span>Shuffle</span></button>
        <button type="button" class="btn btn-soft h-auto min-h-18 flex-col gap-1 px-1 text-xs" data-p="player-bar-repeat"><span>Repeat</span></button>
        <button type="button" class="btn btn-soft h-auto min-h-18 flex-col gap-1 px-1 text-xs" data-p="player-bar-devices" data-close><span>Devices</span></button>
        <button type="button" class="btn btn-soft h-auto min-h-18 flex-col gap-1 px-1 text-xs" data-p="player-bar-np" data-close><span>Score &amp; fix</span></button>
      </div>
      <div data-v-row="player" class="grid grid-cols-[118px_1fr] items-center gap-3 text-sm [&[hidden]]:hidden">
        <span class="flex items-center gap-1.5 pl-1"><span data-v-icon="player-bar-volume-player-icon" class="inline-flex flex-none" aria-hidden="true"></span><span>Source</span></span>
        <input type="range" min="0" max="100" data-v="player-bar-volume-player-slider" aria-label="Source volume" class="range range-xs range-primary bar-range" />
      </div>
      <div data-v-row="global" class="grid grid-cols-[118px_1fr] items-center gap-3 text-sm [&[hidden]]:hidden">
        <button type="button" class="btn btn-ghost btn-sm h-8 min-h-0 justify-start gap-1.5 px-1 font-normal" data-p="player-bar-mute"><span>Global</span></button>
        <input type="range" min="0" max="100" data-v="player-bar-volume-global-slider" aria-label="Global volume" class="range range-xs range-primary bar-range" />
      </div>
      <p data-v-note class="text-xs text-base-content/60 text-center [&[hidden]]:hidden">Volume uses your device's buttons.</p>
    </div>
    <form method="dialog" class="modal-backdrop"><button aria-label="Close">close</button></form>`;
  document.body.append(sheet);

  const sync = () => {
    for (const tile of /** @type {NodeListOf<HTMLElement>} */ (sheet.querySelectorAll("[data-p]"))) {
      const src = proxy(tile.dataset.p ?? "");
      // The bar button's icon changes (repeat becomes repeat-one): copy it every time.
      const svg = src?.querySelector("svg");
      tile.querySelector("svg")?.remove();
      if (svg) tile.prepend(svg.cloneNode(true));
      tile.toggleAttribute("data-pending", !!src?.hasAttribute("data-pending"));
      tile.setAttribute("aria-pressed", src?.getAttribute("aria-pressed") ?? "false");
      if (tile instanceof HTMLButtonElement && src instanceof HTMLButtonElement) tile.disabled = src.disabled;
      const label = src?.getAttribute("aria-label");
      const span = tile.querySelector("span");
      if (span && label && tile.dataset.p === "player-bar-repeat") span.textContent = label;
      if (span && tile.dataset.p === "player-bar-mute") span.textContent = src?.getAttribute("aria-pressed") === "true" ? "Muted" : "Global";
    }
    for (const slot of /** @type {NodeListOf<HTMLElement>} */ (sheet.querySelectorAll("[data-v-icon]"))) {
      const src = proxy(slot.dataset.vIcon ?? "");
      const svg = src?.querySelector("svg");
      slot.replaceChildren(...(svg ? [svg.cloneNode(true)] : []));
      slot.style.color = src?.style.color ?? "";
    }
    for (const input of /** @type {NodeListOf<HTMLInputElement>} */ (sheet.querySelectorAll("[data-v]"))) {
      const src = /** @type {HTMLInputElement|null} */ ($(input.dataset.v ?? ""));
      if (src) {
        if (input.value !== src.value) input.value = src.value;
        input.style.setProperty("--fill", `${input.value}%`);
        input.disabled = src.disabled;
      }
    }
    const pSrc = /** @type {HTMLInputElement|null} */ ($("player-bar-volume-player-slider"));
    const gSrc = /** @type {HTMLInputElement|null} */ ($("player-bar-volume-global-slider"));
    const pOk = pSrc?.dataset.supported !== "false";
    const gOk = gSrc?.dataset.supported !== "false";
    const pRow = /** @type {HTMLElement|null} */ (sheet.querySelector('[data-v-row="player"]'));
    const gRow = /** @type {HTMLElement|null} */ (sheet.querySelector('[data-v-row="global"]'));
    const note = /** @type {HTMLElement|null} */ (sheet.querySelector("[data-v-note]"));
    if (pRow) pRow.hidden = !pOk;
    if (gRow) gRow.hidden = !gOk;
    if (note) note.hidden = pOk || gOk || $("player-bar-volume")?.dataset.hardware !== "true";
  };
  // The sheet mirrors the bar's buttons, and the server's answer reaches
  // them after the tap (a round trip on a slow link): follow them as they
  // change instead of copying them once.
  const mirror = new MutationObserver(() => { if (sheet.open) sync(); });
  for (const tile of /** @type {NodeListOf<HTMLElement>} */ (sheet.querySelectorAll("[data-p]"))) {
    const src = proxy(tile.dataset.p ?? "");
    if (src) mirror.observe(src, { attributes: true, childList: true, subtree: true });
  }
  $("player-bar-volume")?.addEventListener("volume-ui", () => { if (sheet.open) sync(); });
  const setOpen = (open) => {
    if (open === sheet.open) return;
    if (open) { sync(); buzz(6); sheet.showModal(); } else sheet.close();
  };
  sheet.addEventListener("close", () => moreBtn.setAttribute("aria-expanded", "false"));
  sheet.addEventListener("toggle", () => moreBtn.setAttribute("aria-expanded", String(sheet.open)));
  moreBtn.addEventListener("click", () => setOpen(!sheet.open));
  sheet.addEventListener("click", (e) => {
    const tile = e.target instanceof Element ? /** @type {HTMLElement|null} */ (e.target.closest("[data-p]")) : null;
    if (!tile) return;
    buzz();
    if (tile.hasAttribute("data-close")) setOpen(false);
    proxy(tile.dataset.p ?? "")?.click();
    if (!tile.hasAttribute("data-close")) sync();
  });
  sheet.addEventListener("input", (e) => {
    const input = /** @type {HTMLInputElement} */ (e.target);
    const src = /** @type {HTMLInputElement|null} */ ($(input.dataset.v ?? ""));
    if (!src) return;
    src.value = input.value;
    input.style.setProperty("--fill", `${input.value}%`);
    src.dispatchEvent(new Event("input", { bubbles: true }));
  });
  const grip = /** @type {HTMLElement} */ (sheet.querySelector(".sheet-grip"));
  grip.style.touchAction = "none";
  const box = /** @type {HTMLElement} */ (sheet.querySelector(".modal-box"));
  drag(box, {
    axis: "y",
    ignore: "input, button",
    move: (dy) => { if (dy > 0) box.style.transform = `translateY(${dy}px)`; },
    end: (dy, v) => { if (dy > 80 || v > 0.5) { box.style.transform = ""; setOpen(false); } else spring(box, "translateY(0)"); },
  });
  // Leaving the phone layout closes it.
  matchMedia("(max-width: 760px)").addEventListener("change", (e) => { if (!e.matches) setOpen(false); });
}

// ---- Haptics on the main transport taps -----------------------------------
document.addEventListener("click", (e) => {
  if (!phone() || !(e.target instanceof Element)) return;
  if (e.target.closest("#player-bar-playpause, .tabbar .nav-item")) buzz(6);
}, { passive: true });

// ---- Playlist rows: tap the cover to play (the play button is hidden here) --
document.addEventListener("click", (e) => {
  if (!phone() || !(e.target instanceof Element)) return;
  const thumb = e.target.closest(".playlist-row .track-thumb");
  const play = thumb?.closest(".playlist-row")?.querySelector(".manifest-play");
  if (play instanceof HTMLButtonElement && !play.disabled) { buzz(6); play.click(); }
});
