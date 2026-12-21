import { api, query } from "../api.js";
import { color, COLORS, steps, timeChart } from "../charts.js";
import { duration, h, message, number, speed } from "../dom.js";
import { choice, rangeChoice, RANGES, refresh, select } from "../filters.js";

const OPENROUTER = "openrouter:";

/** `value` and `weight` pick the numbers of a point; averages are weighted by the known requests. */
const measures = (kind) => [
  { title: "Generation speed", unit: "tokens per second", value: (p) => p[`tg_${kind}`], weight: (p) => p.tg_count, format: speed },
  { title: "Prefill speed", unit: "prompt tokens per second, without cached ones", value: (p) => p[`prefill_${kind}`], weight: (p) => p.prefill_count, format: speed },
  { title: "Time to first token", unit: "median", value: (p) => p.ttft_p50, weight: (p) => p.requests, format: duration },
];

export function performance(main, { params, signal, remember }) {
  const filters = {
    range: RANGES[params.get("range")] ? params.get("range") : "24h",
    by: params.get("by") === "model" ? "model" : "backend",
    kind: params.get("kind") === "p50" ? "p50" : "avg",
    model: params.get("model") ?? "",
  };
  const set = (name) => (value) => {
    filters[name] = value;
    remember(filters);
    if (name === "range") load();
    else show();
  };
  const model = select("Model", set("model"));
  const content = h("div", { class: "stack" }, h("p", { class: "muted" }, "Loading…"));
  main.append(h("div", { class: "filters" },
    rangeChoice(filters.range, set("range")),
    choice("Lines", [["backend", "By backend"], ["model", "By model"]], filters.by, set("by")),
    choice("Speeds", [["avg", "Average"], ["p50", "Median"]], filters.kind, set("kind")),
    model.element), content);

  let data = null;
  let charts = new AbortController();
  signal.addEventListener("abort", () => charts.abort());

  async function load() {
    content.classList.add("loading");
    const { range } = filters;
    try {
      const [stats, backends, models] = await Promise.all([
        api(`stats${query({ from: Date.now() - RANGES[range].ms })}`, { signal }),
        api("backends", { signal }),
        api("models", { signal }),
      ]);
      // Another range was chosen in the meantime.
      if (range !== filters.range) return;
      data = { ...stats, backends: backends.items.map((b) => b.id), models: models.items.map((m) => m.name) };
      show();
    } catch (error) {
      if (!signal.aborted) content.replaceChildren(message("error", error.message));
    }
    content.classList.remove("loading");
  }

  function show() {
    if (!data) return;
    charts.abort();
    charts = new AbortController();
    const { period, points } = data;
    model.update([...new Set([...data.models, ...points.map((p) => p.model)])].map((name) => [name, name]), filters.model);

    // Lines keep their colour whatever the filter is: it comes from the position among all of them.
    const name = filters.by === "backend"
      ? (p) => (p.target.startsWith(OPENROUTER) ? `OpenRouter (${p.target.slice(OPENROUTER.length)})` : p.target)
      : (p) => (p.target.startsWith(OPENROUTER) ? `${p.model} (OpenRouter)` : p.model);
    const known = filters.by === "backend" ? data.backends : data.models;
    const found = [...new Set(points.map(name))].sort();
    const order = [...known, ...found.filter((label) => !known.includes(label))];

    const groups = new Map();
    for (const point of points) {
      if (filters.model && point.model !== filters.model) continue;
      const label = name(point);
      if (!groups.has(label)) groups.set(label, []);
      groups.get(label).push(point);
    }
    const lines = order.filter((label) => groups.has(label));
    const drawn = lines.filter((label) => order.indexOf(label) < COLORS);
    const times = steps(period);
    content.replaceChildren(
      drawn.length < lines.length
        ? message("info", `The charts show ${drawn.length} of ${lines.length} lines. The table has all of them.`) : "",
      ...measures(filters.kind).map(({ title, unit, value, weight, format }) => timeChart({
        title,
        note: unit,
        times,
        format,
        signal: charts.signal,
        series: drawn.map((label) => ({
          label,
          color: color(order.indexOf(label)),
          values: overTime(groups.get(label), period, times.length, value, weight),
        })).filter(({ values }) => values.some((v) => v !== null)),
      })),
      overall(lines, groups));
  }

  function overall(lines, groups) {
    const kinds = measures(filters.kind);
    return h("section", { class: "card" }, h("h2", {}, "Whole period"),
      h("div", { class: "scroll" }, h("table", {},
        h("thead", {}, h("tr", {}, h("th", { scope: "col" }, filters.by === "backend" ? "Backend" : "Model"),
          ["Requests", "Prompt tokens", "Generated tokens", ...kinds.map((m) => m.title)].map((t) => h("th", { scope: "col", class: "number" }, t)))),
        h("tbody", {}, lines.map((label) => {
          const points = groups.get(label);
          const sum = (key) => points.reduce((total, p) => total + p[key], 0);
          return h("tr", {}, h("th", { scope: "row" }, label),
            ["requests", "prompt_tokens", "completion_tokens"].map((key) => h("td", { class: "number" }, number(sum(key)))),
            kinds.map(({ value, weight, format }) => h("td", { class: "number" }, format(mean(points, value, weight)))));
        })))));
  }

  refresh(load, signal);
}

function mean(points, value, weight) {
  let sum = 0;
  let count = 0;
  for (const point of points) {
    if (value(point) === null) continue;
    sum += value(point) * weight(point);
    count += weight(point);
  }
  return count ? sum / count : null;
}

/** One value per step; steps without a measurement stay empty. */
function overTime(points, { from, step }, count, value, weight) {
  const slots = Array.from({ length: count }, () => []);
  for (const point of points) slots[(point.ts - from) / step].push(point);
  return slots.map((slot) => mean(slot, value, weight));
}
