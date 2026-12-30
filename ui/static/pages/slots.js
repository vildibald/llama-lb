import { api, query } from "../api.js";
import { color, legend, steps, timeChart } from "../charts.js";
import { h, message, NONE, number } from "../dom.js";
import { rangeChoice, RANGES, refresh, select } from "../filters.js";
import { onOverview } from "../live.js";

/** Keys with a colour of their own. The eighth colour is left out to keep them easy to tell apart. */
const OWN_COLORS = 7;
const OTHER = "Other keys";
const slots = (value) => number(value, 2);
const hours = (value) => number(value, 1);

const COLUMNS = [
  { id: "name", title: "API key", value: (r) => r.name.toLowerCase(), text: true },
  { id: "now", title: "Slots now", value: (r) => r.now },
  { id: "share", title: "Share of capacity", value: (r) => r.share },
  { id: "where", title: "Now on", text: true },
  { id: "avg", title: "Average slots", value: (r) => r.avg },
  { id: "peak", title: "Peak on one backend", value: (r) => r.peak },
  { id: "hours", title: "Slot-hours", value: (r) => r.hours },
  { id: "requests", title: "Requests", value: (r) => r.requests },
];

export function slotUsage(main, { params, signal, remember }) {
  const filters = {
    range: RANGES[params.get("range")] ? params.get("range") : "24h",
    key: params.get("key") ?? "",
    backend: params.get("backend") ?? "",
    model: params.get("model") ?? "",
  };
  const sort = { by: "hours", up: false };
  let history = null;
  let overview = null;
  /** Colour position by key id. */
  let colors = new Map();
  let charts = new AbortController();
  signal.addEventListener("abort", () => charts.abort());

  const set = (name) => (value) => {
    filters[name] = value;
    remember(filters);
    if (name === "range") load();
    else show();
  };
  const lists = { key: select("API key", set("key")), backend: select("Backend", set("backend")), model: select("Model", set("model")) };
  const note = h("div", { "aria-live": "polite" });
  const live = h("section", { class: "card", "aria-label": "Slots in use now" }, h("p", { class: "muted" }, "Loading…"));
  const rows = h("section", { class: "card", "aria-label": "Usage per API key" });
  const past = h("div", { class: "stack" });
  main.append(
    h("div", { class: "filters" }, rangeChoice(filters.range, set("range")), Object.values(lists).map((l) => l.element)),
    note, h("div", { class: "stack" }, live, rows, past));

  const matches = (entry) => (!filters.key || entry.api_key_id === filters.key)
    && (!filters.backend || entry.backend_id === filters.backend)
    && (!filters.model || entry.model === filters.model);
  const items = () => (history?.items ?? []).filter(matches);
  const holders = () => (overview?.holders ?? []).filter(matches);
  const capacity = () => (overview?.backends ?? []).filter((b) => b.enabled
    && (!filters.backend || b.id === filters.backend) && (!filters.model || b.model === filters.model));

  /** The name of a key, or its id when it has none. */
  function name(id) {
    const key = history?.keys[id];
    const known = key?.name || overview?.holders.find((holder) => holder.api_key_id === id)?.name || id;
    return key?.deleted ? `${known} (deleted)` : known;
  }

  /** The busiest keys of the period get a colour. Filters do not change it. */
  function assignColors() {
    const total = new Map();
    for (const item of history?.items ?? []) total.set(item.api_key_id, (total.get(item.api_key_id) ?? 0) + item.slot_hours);
    const busiest = [...total.keys()].sort((a, b) => total.get(b) - total.get(a) || a.localeCompare(b)).slice(0, OWN_COLORS);
    // Keys that already have a colour keep it.
    const kept = new Map([...colors].filter(([id]) => busiest.includes(id)));
    const free = Array.from({ length: OWN_COLORS }, (_, i) => i).filter((i) => ![...kept.values()].includes(i));
    for (const id of busiest) if (!kept.has(id)) kept.set(id, free.shift());
    colors = kept;
  }

  /** Adds colours for keys that are new since the last load, as long as there are any. */
  function assignNew() {
    for (const { api_key_id: id } of overview?.holders ?? []) {
      if (colors.has(id) || colors.size >= OWN_COLORS) continue;
      const used = [...colors.values()];
      colors.set(id, Array.from({ length: OWN_COLORS }, (_, i) => i).find((i) => !used.includes(i)));
    }
  }

  /** Sums `value` of the entries per key with a colour, and of all others together, in a fixed order. */
  function byColor(entries, value) {
    const groups = [...colors].sort((a, b) => a[1] - b[1])
      .map(([id, position]) => ({ label: name(id), color: color(position), entries: entries.filter((e) => e.api_key_id === id) }));
    groups.push({ label: OTHER, color: color(-1), entries: entries.filter((e) => !colors.has(e.api_key_id)) });
    return groups.filter((g) => g.entries.length).map((g) => ({ ...g, value: value(g.entries) }));
  }

  function show() {
    showLive();
    showRows();
    showPast();
    const options = (values) => [...new Set(values)].sort();
    const seen = [...(history?.items ?? []), ...(overview?.holders ?? [])];
    lists.key.update(options(seen.map((e) => e.api_key_id)).map((id) => [id, name(id)]), filters.key);
    lists.backend.update(options([...seen.map((e) => e.backend_id), ...(overview?.backends ?? []).map((b) => b.id)]).map((id) => [id, id]), filters.backend);
    lists.model.update(options([...seen.map((e) => e.model), ...(overview?.backends ?? []).map((b) => b.model)]).map((id) => [id, id]), filters.model);
  }

  function showLive() {
    if (!overview) return;
    const backends = capacity();
    const all = holders();
    const used = all.reduce((sum, holder) => sum + holder.slots, 0);
    const most = Math.max(1, ...backends.map((b) => Math.max(b.slots, b.in_flight)));
    const sum = (entries) => entries.reduce((total, entry) => total + entry.slots, 0);
    live.replaceChildren(
      h("div", { class: "row" }, h("h2", {}, "Slots in use now"),
        h("span", { class: "muted" }, `${used} of ${backends.reduce((total, b) => total + b.slots, 0)} slots`)),
      legend(byColor(all, sum)),
      backends.length ? "" : h("p", { class: "empty" }, "No backend matches the filters."),
      h("div", { class: "bars" }, backends.map((backend) => {
        const groups = byColor(all.filter((holder) => holder.backend_id === backend.id), sum);
        const bar = h("div", { class: "track" }, groups.map(({ label, color: fill, value }) => {
          const part = h("div", { class: "part", title: `${label}: ${value}` });
          part.style.background = `var(${fill})`;
          part.style.flexGrow = value;
          return part;
        }));
        const inUse = sum(groups.flatMap((g) => g.entries));
        const rest = h("div", { class: "rest" });
        rest.style.flexGrow = Math.max(0, backend.slots - inUse);
        bar.append(rest);
        bar.style.width = `${(100 * Math.max(backend.slots, inUse)) / most}%`;
        const text = groups.map(({ label, value }) => `${label} ${value}`).join(", ") || "idle";
        const context = (overview?.slot_prompts ?? []).filter((p) => p.backend_id === backend.id
          && (!filters.key || p.api_key_id === filters.key)
          && (!filters.model || p.model === filters.model));
        return [h("div", {}, backend.id), h("div", { role: "img", "aria-label": text }, bar),
          h("div", { class: "number" }, `${inUse} / ${backend.slots}`,
            backend.text && context.length > 0 && h("div", { class: "muted" },
              `context ${context.map((p) => p.prompt_tokens ?? NONE).join(", ")}`))];
      })));
  }

  /** One row per key. */
  function table() {
    const found = new Map();
    const row = (id) => {
      if (!found.has(id)) found.set(id, { id, name: name(id), now: 0, share: 0, where: [], avg: 0, peak: 0, hours: 0, requests: 0 });
      return found.get(id);
    };
    for (const item of items()) {
      const r = row(item.api_key_id);
      r.avg += item.avg_slots;
      r.peak = Math.max(r.peak, item.peak);
      r.hours += item.slot_hours;
      r.requests += item.requests;
    }
    const total = capacity().reduce((sum, backend) => sum + backend.slots, 0);
    for (const holder of holders()) {
      const r = row(holder.api_key_id);
      r.now += holder.slots;
      r.where.push(`${holder.backend_id} ${holder.slots}`);
    }
    for (const r of found.values()) r.share = total ? r.now / total : 0;
    return [...found.values()];
  }

  function showRows() {
    const data = table();
    const { value } = COLUMNS.find(({ id }) => id === sort.by);
    data.sort((a, b) => (value(a) < value(b) ? -1 : value(a) > value(b) ? 1 : a.id.localeCompare(b.id)) * (sort.up ? 1 : -1));
    const cells = (r) => [r.now, `${Math.round(100 * r.share)}%`, r.where.join(", ") || NONE, slots(r.avg), r.peak, hours(r.hours), number(r.requests)];
    const line = (r) => cells(r).map((cell, i) => h("td", { class: COLUMNS[i + 1].text ? null : "number" }, cell));
    const add = (key) => data.reduce((sum, r) => sum + r[key], 0);
    const all = { now: add("now"), share: add("share"), where: [], avg: add("avg"), peak: Math.max(0, ...data.map((r) => r.peak)), hours: add("hours"), requests: add("requests") };

    const heading = ({ id, title, value: sortable, text }) => {
      const order = sort.by === id ? (sort.up ? "ascending" : "descending") : null;
      return h("th", { scope: "col", class: text ? null : "number", "aria-sort": order },
        sortable ? h("button", { type: "button", class: "sort", "data-column": id, onclick: () => {
          sort.up = sort.by === id ? !sort.up : Boolean(text);
          sort.by = id;
          showRows();
        } }, title, order && h("span", { "aria-hidden": "true" }, sort.up ? " ↑" : " ↓")) : title);
    };
    // The table is built again for every event, which must not take the focus away.
    const focused = rows.contains(document.activeElement) ? document.activeElement.dataset.column : null;
    rows.replaceChildren(h("h2", {}, "Usage per API key"),
      data.length ? h("div", { class: "scroll" }, h("table", {},
        h("thead", {}, h("tr", {}, COLUMNS.map(heading))),
        h("tbody", {}, data.map((r) => h("tr", {}, h("th", { scope: "row" }, mark(r.id), r.name), line(r)))),
        h("tfoot", {}, h("tr", {}, h("th", { scope: "row" }, "Total"), line(all)))))
        : h("p", { class: "empty" }, "No API key used a slot in this period."),
      h("p", { class: "muted" }, `“Now” is live. The other numbers are for the last ${RANGES[filters.range].label.replace(/^1 /, "")}, idle time included. Requests to OpenRouter use no slots.`));
    if (focused) rows.querySelector(`[data-column="${focused}"]`)?.focus();
  }

  function mark(id) {
    const swatch = h("span", { class: "swatch", "aria-hidden": "true" });
    swatch.style.background = `var(${color(colors.get(id) ?? -1)})`;
    return swatch;
  }

  function showPast() {
    if (!history) return;
    charts.abort();
    charts = new AbortController();
    const { period } = history;
    const times = steps(period);
    const all = items();
    const series = byColor(all, (entries) => {
      const values = times.map(() => 0);
      for (const point of entries.flatMap((entry) => entry.points)) values[(point.ts - period.from) / period.step] += point.avg_slots;
      return values;
    }).map(({ value, ...rest }) => ({ ...rest, values: value }));
    const sum = (key) => all.reduce((total, item) => total + item[key], 0);
    past.replaceChildren(
      timeChart({ title: "Average slots over time", note: `${slots(sum("avg_slots"))} on average`, times, series, format: slots, stacked: true, signal: charts.signal }),
      ranking(sum("slot_hours")));
  }

  function ranking(total) {
    const data = table().filter((r) => r.hours > 0).sort((a, b) => b.hours - a.hours);
    const most = data[0]?.hours ?? 1;
    return h("section", { class: "card", "aria-label": "Slot-hours per API key" },
      h("div", { class: "row" }, h("h2", {}, "Slot-hours per API key"), h("span", { class: "muted" }, `${hours(total)} in total`)),
      data.length ? h("div", { class: "bars" }, data.map((r) => {
        const bar = h("div", { class: "bar", title: `${r.name}: ${hours(r.hours)} slot-hours` });
        bar.style.width = `${(100 * r.hours) / most}%`;
        bar.style.background = `var(${color(colors.get(r.id) ?? -1)})`;
        return [h("div", {}, r.name), h("div", {}, bar), h("div", { class: "number" }, hours(r.hours))];
      })) : h("p", { class: "empty" }, "No data in this period."));
  }

  async function load() {
    past.classList.add("loading");
    const { range } = filters;
    try {
      const loaded = await api(`slot-usage${query({ from: Date.now() - RANGES[range].ms })}`, { signal });
      // Another range was chosen in the meantime.
      if (range !== filters.range) return;
      history = loaded;
      assignColors();
      assignNew();
      show();
    } catch (error) {
      if (!signal.aborted) past.replaceChildren(message("error", error.message));
    }
    past.classList.remove("loading");
  }

  onOverview((latest, connected) => {
    note.replaceChildren(...(connected ? [] : [message("warning", "Connection lost. The live numbers are old; trying again…")]));
    const isFirst = !overview;
    overview = latest ?? overview;
    if (!overview) return;
    assignNew();
    showLive();
    showRows();
    if (isFirst) show();
  }, signal);
  refresh(load, signal);
}
