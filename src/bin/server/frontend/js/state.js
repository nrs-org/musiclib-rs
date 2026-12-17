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
  // The last top-up failed (cleared when one starts or lands): the queue
  // says so instead of "finding more tracks".
  recommendFailed: false,
  dupePanels: 0,
  debounceHandle: undefined,
  // The entry whose details are rendered in the Details tab.
  detailsId: null,
  keepScroll: false,
  coverRev: Date.now().toString(36),
};

/// Sets the auto-recommend state and tells the queue to redraw its
/// "finding more tracks" row (`recommend-state`).
export function setRecommendState(patch) {
  Object.assign(S, patch);
  document.dispatchEvent(new CustomEvent("recommend-state"));
}
