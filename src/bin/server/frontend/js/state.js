// @ts-check
// Mutable state shared across modules (imported bindings are read-only).
export const S = {
  searchToken: 0,
  activeId: null,
  cardEls: null,
  graphActiveId: null,
  currentMode: "library",
  recommendInFlight: false,
  recommendFailedAt: -Infinity,
  dupePanels: 0,
  debounceHandle: undefined,
  coverRev: Date.now().toString(36),
};
