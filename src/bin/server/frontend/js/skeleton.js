// @ts-check
import { el } from "./util.js";

const PAGE =
  "detail max-w-[760px] my-0 mx-auto pt-11 pr-7 pb-10 pl-7 max-[760px]:pt-1 max-[760px]:px-0 [.page_&]:max-w-none [.page_&]:m-0 [.page_&]:p-0 [#view-library_&]:max-w-none [#view-library_&]:m-0 [#view-library_&]:pt-2 [#view-library_&]:px-0";

const bar = (/** @type {string} */ cls) => el("div", { className: `skeleton rounded ${cls}` });

/**
 * A page-shaped placeholder (kicker, title, a line of meta, rows) for the
 * moments a view waits on a slow server. Shown only after a short grace
 * period (see `afterDelay`), so a fast server never flashes it.
 */
export function skeletonPage(rows = 6) {
  const page = el("div", { className: PAGE, role: "status", "aria-busy": "true", "aria-label": "Loading" });
  page.append(bar("h-3 w-24 mb-5"), bar("h-9 w-3/5 mb-3"), bar("h-4 w-2/5 mb-8"));
  for (let i = 0; i < rows; i++) {
    page.append(
      el("div", { className: "flex items-center gap-3 mb-3" }, [
        bar("size-10 flex-none"),
        el("div", { className: "flex-1 min-w-0" }, [bar("h-3.5 w-3/4 mb-2"), bar("h-3 w-1/3")]),
      ])
    );
  }
  return page;
}

/** Search results while they load. */
export function skeletonRows(count = 6) {
  const frag = document.createDocumentFragment();
  for (let i = 0; i < count; i++) {
    frag.append(
      el("div", { className: "flex items-center gap-3 px-3 py-2", "aria-hidden": "true" }, [
        bar("size-9 flex-none"),
        el("div", { className: "flex-1 min-w-0" }, [bar("h-3.5 w-2/3 mb-1.5"), bar("h-3 w-1/4")]),
      ])
    );
  }
  return frag;
}

/**
 * Runs `show` after `ms` unless the returned `cancel` is called first.
 * @param {() => void} show
 */
export function afterDelay(show, ms = 150) {
  const t = setTimeout(show, ms);
  return () => clearTimeout(t);
}
