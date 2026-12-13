// @ts-check
// Theme switch: night (dark) / sleeve (light), remembered per browser.
const KEY = "nrs.theme";

export function setTheme(theme) {
  document.documentElement.dataset.theme = theme;
  const tc = document.getElementById("theme-color");
  if (tc) tc.content = theme === "nrs-sleeve" ? "#fbfaff" : "#13111f";
  try { localStorage.setItem(KEY, theme); } catch {}
  document.dispatchEvent(new CustomEvent("themechange", { detail: theme }));
}

export function toggleTheme() {
  setTheme(document.documentElement.dataset.theme === "nrs-sleeve" ? "nrs-night" : "nrs-sleeve");
}

document.addEventListener("click", (event) => {
  if (event.target instanceof Element && event.target.closest("[data-theme-toggle]")) toggleTheme();
});

// The top bar gets out of the way while scrolling down and returns on any
// scroll up, so tall pages (the Now playing stage) keep their height.
let lastY = window.scrollY;
window.addEventListener(
  "scroll",
  () => {
    const y = window.scrollY;
    const dy = y - lastY;
    if (Math.abs(dy) < 6) return;
    document.body.classList.toggle("topbar-hidden", dy > 0 && y > 80);
    lastY = y;
  },
  { passive: true }
);
