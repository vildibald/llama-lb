import { duration, h, message, NONE, number, slotMeter, speed, status } from "../dom.js";
import { onOverview } from "../live.js";

const WINDOW_MINUTES = 5;

export function dashboard(main, { signal }) {
  const note = h("div", { "aria-live": "polite" });
  const content = h("div", {}, h("p", { class: "muted" }, "Loading…"));
  main.append(note, content);
  onOverview((overview, connected) => {
    note.replaceChildren(...(connected ? [] : [message("warning", "Connection lost. These numbers are old; trying again…")]));
    if (overview) content.replaceChildren(summary(overview), cards(overview), openrouter(overview));
  }, signal);
}

function tile(label, value, detail) {
  return h("div", { class: "tile" }, h("div", { class: "label" }, label), h("div", { class: "value" }, value),
    detail && h("div", { class: "muted" }, detail));
}

function summary({ traffic, backends, aggregate }) {
  const share = (count) => (traffic.requests ? `${Math.round((100 * count) / traffic.requests)}%` : NONE);
  const usable = backends.filter((b) => b.enabled && b.health.state !== "down");
  const sum = (key) => usable.reduce((total, backend) => total + backend[key], 0);
  const speedTile = (label, stats) => stats && stats.count
    ? tile(label, `${speed(stats.avg)} t/s`, `median ${speed(stats.p50)} t/s`)
    : tile(label, NONE);
  return h("section", { "aria-label": "Summary" },
    h("div", { class: "tiles" },
      tile("Slots in use", `${sum("in_flight")} / ${sum("slots")}`, "on backends that are up"),
      tile("Requests per minute", number(traffic.requests / WINDOW_MINUTES, 1)),
      tile("Served by the requested model", share(traffic.primary)),
      tile("Sent to another model", share(traffic.model_fallback)),
      tile("Sent to OpenRouter", share(traffic.openrouter)),
      tile("Refused, all slots busy", number(traffic.busy)),
      tile("Failed", number(traffic.failed)),
      aggregate && speedTile("Prefill, all local backends", aggregate.prefill),
      aggregate && speedTile("Generation, all local backends", aggregate.tg)),
    h("p", { class: "muted" }, `Requests and speeds are from the last ${WINDOW_MINUTES} minutes.`));
}

export function state({ enabled, health }, now) {
  if (!enabled) return status("neutral", "Disabled");
  if (health.state === "up") return status("good", "Up");
  if (health.state === "down") return status("critical", `Down for ${duration(Math.max(0, now - health.down_since))}`);
  return status("neutral", "Not checked yet");
}

function cards({ backends, ts, slot_prompts: prompts = [] }) {
  if (!backends.length) return h("p", {}, "There are no backends yet.");
  return h("div", { class: "cards" }, backends.map((backend) => {
    const context = prompts.filter((p) => p.backend_id === backend.id);
    return h("section", { class: "card", "aria-label": backend.id },
      h("div", { class: "row" }, h("h2", {}, backend.id), state(backend, ts)),
      h("p", { class: "muted" }, backend.model),
      slotMeter(backend.in_flight, backend.slots),
      context.length > 0 && h("p", { class: "muted" },
        `Context: ${context.map((p) => p.prompt_tokens ?? NONE).join(", ")}`),
      speeds(backend.speeds),
      backend.health.last_error && h("p", { class: "problem" }, backend.health.last_error));
  }));
}

function speeds({ requests, prefill, tg, ttft_ms }) {
  const row = (label, value) => [h("dt", {}, label), h("dd", {}, value)];
  const pair = (stats, format, unit) => (stats.count ? `${format(stats.avg)}${unit}, median ${format(stats.p50)}` : NONE);
  return h("dl", {},
    row("Prefill", pair(prefill, speed, " t/s")),
    row("Generation", pair(tg, speed, " t/s")),
    row("First token", pair(ttft_ms, duration, "")),
    row("Requests per minute", number(requests / WINDOW_MINUTES, 1)));
}

function openrouter({ openrouter: accounts }) {
  if (!accounts.length) return "";
  return h("section", {}, h("h2", {}, "OpenRouter"),
    h("div", { class: "cards" }, accounts.map((account) =>
      h("section", { class: "card", "aria-label": account.id }, h("h3", {}, account.id), speeds(account.speeds)))));
}
