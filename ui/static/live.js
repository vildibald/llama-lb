// The live overview, shared by all pages that show it.

import { api } from "./api.js";

const RETRY_MS = 3000;

const listeners = new Set();
let source = null;
let retry = null;
let last = null;

/** Calls `listener(overview, connected)` for every event until `signal` aborts. */
export function onOverview(listener, signal) {
  if (signal.aborted) return;
  listeners.add(listener);
  signal.addEventListener("abort", () => {
    listeners.delete(listener);
    // The next page may want it too, so do not close it in between.
    setTimeout(() => listeners.size === 0 && close());
  });
  if (last) listener(last, source?.readyState === EventSource.OPEN);
  if (!source && !retry) open();
}

function open() {
  retry = null;
  source = new EventSource("api/events");
  source.onmessage = (event) => {
    last = JSON.parse(event.data);
    tell(true);
  };
  source.onerror = () => {
    tell(false);
    // The browser reconnects by itself after a lost connection, but not after an error answer.
    if (source.readyState !== EventSource.CLOSED) return;
    source = null;
    retry = setTimeout(open, RETRY_MS);
    // Shows the login page if that is the reason.
    api("me").catch(() => {});
  };
}

function close() {
  source?.close();
  clearTimeout(retry);
  source = retry = last = null;
}

function tell(connected) {
  for (const listener of listeners) listener(last, connected);
}
