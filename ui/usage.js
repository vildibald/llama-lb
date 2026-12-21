// The page for holders of an API key. The browser asks for the key and sends it with every request.

import { api, query } from "./api.js";
import { h, message, slotMeter } from "./dom.js";
import { choice, rangeChoice, RANGES, refresh } from "./filters.js";
import { groupBy, speedReport } from "./speeds.js";

const LIVE_MS = 5000;

const forever = new AbortController().signal;
const note = h("div", { "aria-live": "polite" });
const user = h("span", { class: "user" });
const models = h("div", { class: "cards" });
const report = h("div", { class: "stack" }, h("p", { class: "muted" }, "Loading…"));
const hint = h("p", { class: "muted" });

const params = new URLSearchParams(location.hash.slice(1));
const filters = {
  range: RANGES[params.get("range")] ? params.get("range") : "24h",
  kind: params.get("kind") === "p50" ? "p50" : "avg",
};
let data = null;
let names = [];
let charts = new AbortController();

const set = (name) => (value) => {
  filters[name] = value;
  history.replaceState(null, "", `#${new URLSearchParams(filters)}`);
  if (name === "range") load();
  else show();
};

document.getElementById("app").replaceChildren(
  h("header", {}, h("span", { class: "brand grow" }, "llama-lb"), user),
  h("main", {}, h("h1", {}, "Usage"), note,
    h("section", {}, h("h2", {}, "Slots in use now"),
      h("p", { class: "muted" }, "By everyone together. When all slots of a model are in use, a request may be answered by another model or be refused."), models),
    h("section", {}, h("h2", {}, "Your requests"),
      h("div", { class: "filters" }, rangeChoice(filters.range, set("range")),
        choice("Speeds", [["avg", "Average"], ["p50", "Median"]], filters.kind, set("kind"))),
      report, hint)));

async function live() {
  if (document.hidden) return;
  try {
    const answer = await api("models");
    names = answer.models.map(({ name }) => name);
    user.textContent = answer.key;
    hint.textContent = `Requests are kept for ${answer.days} days.`;
    models.replaceChildren(...answer.models.map((model) =>
      h("section", { class: "card", "aria-label": model.name }, h("h3", {}, model.name),
        slotMeter(model.in_use, model.slots),
        !model.allowed && h("p", { class: "muted" }, "Your key may not use this model."))));
    note.replaceChildren();
  } catch (error) {
    note.replaceChildren(message("warning", `${error.message} The numbers below are old; trying again…`));
  }
}

async function load() {
  report.classList.add("loading");
  const { range } = filters;
  try {
    const answer = await api(`performance${query({ from: Date.now() - RANGES[range].ms })}`);
    // Another range was chosen in the meantime.
    if (range !== filters.range) return;
    data = answer;
    show();
  } catch (error) {
    report.replaceChildren(message("error", error.message));
  }
  report.classList.remove("loading");
}

function show() {
  if (!data) return;
  charts.abort();
  charts = new AbortController();
  const groups = groupBy(data.points, (point) => (point.openrouter ? `${point.model} (OpenRouter)` : point.model));
  report.replaceChildren(...speedReport({
    period: data.period,
    groups,
    order: [...names, ...[...groups.keys()].filter((label) => !names.includes(label)).sort()],
    kind: filters.kind,
    first: "Model",
    signal: charts.signal,
  }));
}

await live();
setInterval(live, LIVE_MS);
refresh(load, forever);
