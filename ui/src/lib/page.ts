import { onDestroy } from "svelte";

/** Everything a page started ends through this signal when it closes. */
export function pageSignal(): AbortSignal {
  const controller = new AbortController();
  onDestroy(() => controller.abort());
  return controller.signal;
}

/** Runs `load` now, then every minute while the page is visible. */
export function refresh(load: () => void, signal: AbortSignal): void {
  load();
  const timer = setInterval(() => document.hidden || load(), 60_000);
  signal.addEventListener("abort", () => clearInterval(timer));
}
