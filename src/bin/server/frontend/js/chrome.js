// @ts-check
// Theme switch: night (dark) / sleeve (light), remembered per browser.
const KEY = "nrs.theme";

export function setTheme(theme) {
  document.documentElement.dataset.theme = theme;
  try { localStorage.setItem(KEY, theme); } catch {}
  document.dispatchEvent(new CustomEvent("themechange", { detail: theme }));
}

export function toggleTheme() {
  setTheme(document.documentElement.dataset.theme === "nrs-sleeve" ? "nrs-night" : "nrs-sleeve");
}

document.addEventListener("click", (event) => {
  if (event.target instanceof Element && event.target.closest("[data-theme-toggle]")) toggleTheme();
});
