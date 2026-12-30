import { duration, h, message, NONE, number, slotMeter, speed, status } from "../dom.js";
import { onOverview } from "../live.js";

const WINDOW_MINUTES = 5;

export function dashboard(main, { signal }) {
  const note = h("div", { "aria-live": "polite" });
  const content = h("div", {}, h("p", { class: "muted" }, "Loading…"));
  main.append(note, content);
  /** Backends whose slots are shown. */
  const open = new Set();
  let latest = null;

  function show() {
    // Every update rebuilds the cards, which would lose the keyboard focus.
    const focused = document.activeElement?.dataset?.toggle;
    content.replaceChildren(summary(latest), cards(latest, open, toggle), openrouter(latest));
    if (focused) content.querySelector(`[data-toggle="${CSS.escape(focused)}"]`)?.focus();
  }

  function toggle(id) {
    if (!open.delete(id)) open.add(id);
    show();
  }

  onOverview((overview, connected) => {
    note.replaceChildren(...(connected ? [] : [message("warning", "Connection lost. These numbers are old; trying again…")]));
    if (!overview) return;
    latest = overview;
    show();
  }, signal);
}

function tile(label, value, detail) {
  return h("div", { class: "tile" }, h("div", { class: "label" }, label), h("div", { class: "value" }, value),
    detail && h("div", { class: "muted" }, detail));
}

function summary({ traffic, backends, aggregate }) {
  const share = (count) => (traffic.requests ? `${Math.round((100 * count) / traffic.requests)}%` : NONE);
  const usable = backends.filter((b) => b.enabled && b.model_enabled && b.health.state !== "down");
  const sum = (key) => usable.reduce((total, backend) => total + backend[key], 0);
  const speedTile = (label, stats) => stats && stats.count
    ? tile(label, `${speed(stats.avg)} t/s`, `median ${speed(stats.p50)} t/s`)
    : tile(label, NONE);
  const sumTile = (label, value) => tile(label, value === null ? NONE : `${speed(value)} t/s`, "requests running together added up");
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
      aggregate && speedTile("Generation, all local backends", aggregate.tg),
      aggregate && sumTile("Prefill, summed", aggregate.summed.prefill),
      aggregate && sumTile("Generation, summed", aggregate.summed.tg)),
    h("p", { class: "muted" }, `Requests and speeds are from the last ${WINDOW_MINUTES} minutes.`));
}

export function state({ enabled, model_enabled: modelEnabled, health }, now) {
  if (!enabled) return status("neutral", "Disabled");
  if (modelEnabled === false) return status("neutral", "Model disabled");
  if (health.state === "up") return status("good", "Up");
  if (health.state === "down") return status("critical", `Down for ${duration(Math.max(0, now - health.down_since))}`);
  return status("neutral", "Not checked yet");
}

function cards({ backends, ts, slot_prompts: prompts = [] }, open, toggle) {
  if (!backends.length) return h("p", {}, "There are no backends yet.");
  return h("div", { class: "cards" }, backends.map((backend) => {
    const slots = prompts.filter((p) => p.backend_id === backend.id);
    const isOpen = open.has(backend.id);
    // The whole card can be clicked; the button is there for the keyboard, and its click ends up here too.
    const onclick = (event) => !event.target.closest(".slot-details") && toggle(backend.id);
    return h("section", { class: isOpen ? "card clickable open" : "card clickable", "aria-label": backend.id, onclick },
      h("div", { class: "row" }, h("h2", {}, backend.id), state(backend, ts)),
      h("p", { class: "muted" }, backend.model),
      slotMeter(backend.in_flight, backend.slots),
      backend.text && slots.length > 0 && h("p", { class: "muted" },
        `Context: ${slots.map((p) => p.prompt_tokens ?? NONE).join(", ")}`),
      speeds(backend.speeds, backend.text),
      backend.health.last_error && h("p", { class: "problem" }, backend.health.last_error),
      h("button", { type: "button", class: "link", "data-toggle": backend.id, "aria-expanded": String(isOpen) },
        isOpen ? "Hide active slots" : "Show active slots"),
      isOpen && (backend.text ? slotTable(slots, ts) : jobTable(slots, ts)));
  }));
}

/** The requests in the slots of one backend, and their speeds added up. */
function slotTable(slots, now) {
  if (!slots.length) return h("p", { class: "muted slot-details" }, "No slot is in use.");
  const rate = (value, estimated) => (value === null ? NONE : `${estimated ? "≈ " : ""}${speed(value)}`);
  // A slot is reading its prompt until the first token of the answer.
  const sum = (key, list) => {
    const known = list.filter((slot) => slot[key] !== null);
    return known.length ? speed(known.reduce((total, slot) => total + slot[key], 0)) : NONE;
  };
  const reading = slots.filter((slot) => !slot.completion_tokens);
  const generating = slots.filter((slot) => slot.completion_tokens);
  const cell = (value) => h("td", { class: "number" }, value);
  return h("div", { class: "slot-details" },
    h("div", { class: "scroll" }, h("table", {},
      h("thead", {}, h("tr", {}, h("th", { scope: "col" }, "Key"),
        ["Context", "Generated", "Prefill t/s", "Generation t/s", "Running"].map((t) => h("th", { scope: "col", class: "number" }, t)))),
      h("tbody", {}, slots.map((slot) => h("tr", {}, h("th", { scope: "row" }, slot.name),
        cell(number(slot.prompt_tokens)), cell(number(slot.completion_tokens)),
        cell(rate(slot.prefill_tps, slot.prefill_estimated)), cell(rate(slot.tg_tps, slot.tg_estimated)),
        cell(duration(Math.max(0, now - slot.started_at)))))),
      h("tfoot", {}, h("tr", {}, h("th", { scope: "row" }, "Now, added up"), h("td", { colspan: 2 }),
        cell(sum("prefill_tps", reading)), cell(sum("tg_tps", generating)), h("td", {}))))),
    h("p", { class: "hint" }, "≈ is estimated by llama-lb. Requests without streaming report their numbers only when they end."));
}

/** The requests in the slots of a backend for images or videos, which have no tokens. */
function jobTable(slots, now) {
  if (!slots.length) return h("p", { class: "muted slot-details" }, "No slot is in use.");
  return h("div", { class: "slot-details" },
    h("div", { class: "scroll" }, h("table", {},
      h("thead", {}, h("tr", {}, h("th", { scope: "col" }, "Key"), h("th", { scope: "col", class: "number" }, "Running"))),
      h("tbody", {}, slots.map((slot) => h("tr", {}, h("th", { scope: "row" }, slot.name),
        h("td", { class: "number" }, duration(Math.max(0, now - slot.started_at)))))))));
}

/** Without `text`, there are no tokens to measure. */
function speeds({ requests, prefill, tg, ttft_ms, summed }, text = true) {
  const row = (label, value) => [h("dt", {}, label), h("dd", {}, value)];
  const pair = (stats, format, unit) => (stats.count ? `${format(stats.avg)}${unit}, median ${format(stats.p50)}` : NONE);
  return h("dl", {},
    text && [
      row("Prefill", pair(prefill, speed, " t/s")),
      row("Generation", pair(tg, speed, " t/s")),
      row("Prefill, summed", summed.prefill === null ? NONE : `${speed(summed.prefill)} t/s`),
      row("Generation, summed", summed.tg === null ? NONE : `${speed(summed.tg)} t/s`),
      row("First token", pair(ttft_ms, duration, "")),
    ],
    row("Requests per minute", number(requests / WINDOW_MINUTES, 1)));
}

function openrouter({ openrouter: accounts }) {
  if (!accounts.length) return "";
  return h("section", {}, h("h2", {}, "OpenRouter"),
    h("div", { class: "cards" }, accounts.map((account) =>
      h("section", { class: "card", "aria-label": account.id }, h("h3", {}, account.id), speeds(account.speeds)))));
}
