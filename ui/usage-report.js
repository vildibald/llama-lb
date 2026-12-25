// How busy the models are, and the speeds of one's own requests.

import { api, query } from "./api.js";
import { h, message, slotMeter } from "./dom.js";
import { choice, rangeChoice, RANGES, refresh } from "./filters.js";
import { groupBy, speedReport } from "./speeds.js";

const LIVE_MS = 5000;

/**
 * - `path`: of the API, before `models` and `performance`
 * - `params`: the filters to start with, `remember(filters)`: keeps them
 * - `who(name)`: gets the name of whoever is asking
 * - `refused`: what to say about a model that may not be used
 */
export async function usageReport(main, { path = "", params, remember, signal, who, refused }) {
  const note = h("div", { "aria-live": "polite" });
  const models = h("div", { class: "cards" });
  const report = h("div", { class: "stack" }, h("p", { class: "muted" }, "Loading…"));
  const hint = h("p", { class: "muted" });

  const filters = {
    range: RANGES[params.get("range")] ? params.get("range") : "24h",
    kind: params.get("kind") === "p50" ? "p50" : "avg",
  };
  let data = null;
  let names = [];
  let charts = new AbortController();

  const set = (name) => (value) => {
    filters[name] = value;
    remember(filters);
    if (name === "range") load();
    else show();
  };

  main.append(note,
      h("section", {}, h("h2", {}, "Slots in use now"),
        h("p", { class: "muted" }, "By everyone together. When all slots of a model are in use, a request may be answered by another model or be refused."), models),
      h("section", {}, h("h2", {}, "Your requests"),
        h("div", { class: "filters" }, rangeChoice(filters.range, set("range")),
          choice("Speeds", [["avg", "Average"], ["p50", "Median"]], filters.kind, set("kind"))),
        report, hint));

  async function live() {
    if (document.hidden) return;
    try {
      const answer = await api(`${path}models`, { signal });
      names = answer.models.map(({ name }) => name);
      who?.(answer.key);
      hint.textContent = `Requests are kept for ${answer.days} days.`;
      models.replaceChildren(...answer.models.map((model) =>
        h("section", { class: "card", "aria-label": model.name }, h("h3", {}, model.name),
          slotMeter(model.in_use, model.slots),
          !model.allowed && h("p", { class: "muted" }, refused))));
      note.replaceChildren();
    } catch (error) {
      if (signal.aborted) return;
      note.replaceChildren(message("warning", `${error.message} The numbers below are old; trying again…`));
    }
  }

  async function load() {
    report.classList.add("loading");
    const { range } = filters;
    try {
      const answer = await api(`${path}performance${query({ from: Date.now() - RANGES[range].ms })}`, { signal });
      // Another range was chosen in the meantime.
      if (range !== filters.range) return;
      data = answer;
      show();
    } catch (error) {
      if (signal.aborted) return;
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

  signal.addEventListener("abort", () => charts.abort());
  await live();
  if (signal.aborted) return;
  const timer = setInterval(live, LIVE_MS);
  signal.addEventListener("abort", () => clearInterval(timer));
  refresh(load, signal);
}
