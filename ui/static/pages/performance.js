import { api, query } from "../api.js";
import { h, message } from "../dom.js";
import { choice, rangeChoice, RANGES, refresh, select } from "../filters.js";
import { groupBy, speedReport } from "../speeds.js";

const OPENROUTER = "openrouter:";

export function performance(main, { params, signal, remember }) {
  const filters = {
    range: RANGES[params.get("range")] ? params.get("range") : "24h",
    by: params.get("by") === "model" ? "model" : "backend",
    kind: params.get("kind") === "p50" ? "p50" : "avg",
    model: params.get("model") ?? "",
    // How each speed chart counts.
    tg: params.get("tg") === "sum" ? "sum" : "request",
    prefill: params.get("prefill") === "sum" ? "sum" : "request",
  };
  const set = (name) => (value) => {
    filters[name] = value;
    remember(filters);
    // Summed speeds come from the server for one grouping and model.
    if (["range", "by", "model"].includes(name)) load();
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
    const { range, by, model: chosen } = filters;
    try {
      const from = Date.now() - RANGES[range].ms;
      const [stats, throughput, backends, models] = await Promise.all([
        api(`stats${query({ from })}`, { signal }),
        api(`throughput${query({ from, by, model: chosen })}`, { signal }),
        api("backends", { signal }),
        api("models", { signal }),
      ]);
      // Something else was chosen in the meantime.
      if (range !== filters.range || by !== filters.by || chosen !== filters.model) return;
      data = { ...stats, throughput, by, backends: backends.items.map((b) => b.id), models: models.items.map((m) => m.name) };
      show();
    } catch (error) {
      if (!signal.aborted) content.replaceChildren(message("error", error.message));
    }
    content.classList.remove("loading");
  }

  function show() {
    // Until the answer for another grouping is here, the old one does not fit the lines.
    if (!data || data.by !== filters.by) return;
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

    const groups = groupBy(points.filter((p) => !filters.model || p.model === filters.model), name);
    content.replaceChildren(...speedReport({
      period,
      groups,
      order,
      kind: filters.kind,
      first: filters.by === "backend" ? "Backend" : "Model",
      signal: charts.signal,
      summed: {
        data: { ...data.throughput, lines: new Map(data.throughput.lines.map((line) => [name(line), line])) },
        modes: { tg: filters.tg, prefill: filters.prefill },
        choose: (key, mode) => set(key)(mode),
      },
    }));
  }

  refresh(load, signal);
}
