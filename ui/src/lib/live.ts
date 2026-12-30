// The live overview, shared by all pages that show it.

import { api } from "./api.ts";
import type { Overview } from "./types.ts";

const RETRY_MS = 3000;

type Listener = (overview: Overview | null, connected: boolean) => void;

const listeners = new Set<Listener>();
let source: EventSource | null = null;
let retry: ReturnType<typeof setTimeout> | undefined;
let last: Overview | null = null;

/** Calls `listener` for every event until the returned function is called. */
export function onOverview(listener: Listener): () => void {
  listeners.add(listener);
  if (last) listener(last, source?.readyState === EventSource.OPEN);
  if (!source && retry === undefined) open();
  return () => {
    listeners.delete(listener);
    // The next page may want it too, so do not close it in between.
    setTimeout(() => listeners.size === 0 && close());
  };
}

function open(): void {
  retry = undefined;
  const events = new EventSource("api/events");
  source = events;
  events.onmessage = (event) => {
    last = JSON.parse(event.data) as Overview;
    tell(true);
  };
  events.onerror = () => {
    tell(false);
    // The browser reconnects by itself after a lost connection, but not after an error answer.
    if (events.readyState !== EventSource.CLOSED) return;
    source = null;
    retry = setTimeout(open, RETRY_MS);
    // Shows the login page if that is the reason.
    api("me").catch(() => {});
  };
}

function close(): void {
  source?.close();
  clearTimeout(retry);
  source = null;
  retry = undefined;
  last = null;
}

function tell(connected: boolean): void {
  for (const listener of listeners) listener(last, connected);
}
