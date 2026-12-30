// Charts and a table of speeds, for the admin's performance page and the usage page.

import { color, COLORS, steps, timeChart } from "./charts.js";
import { duration, h, message, number, speed } from "./dom.js";
import { choice } from "./filters.js";

/** `value` and `weight` pick the numbers of a point; averages are weighted by the known requests. */
const measures = (kind) => [
  { key: "tg", title: "Generation speed", unit: "tokens per second", value: (p) => p[`tg_${kind}`], weight: (p) => p.tg_count, format: speed },
  { key: "prefill", title: "Prefill speed", unit: "prompt tokens per second, without cached ones", value: (p) => p[`prefill_${kind}`], weight: (p) => p.prefill_count, format: speed },
  { title: "Time to first token", unit: "median", value: (p) => p.ttft_p50, weight: (p) => p.requests, format: duration },
];

/**
 * `groups` has the points of every line by its label. `order` has all labels, also those that are
 * filtered out: the position of a line in it decides its colour.
 *
 * With `summed`, the speed charts can also show summed speeds. It has the answer of the
 * `throughput` API, its `lines` by label, the chosen `modes` by `tg` and `prefill`, and
 * `choose(key, mode)`.
 */
export function speedReport({ period, groups, order, kind, first, signal, summed }) {
  const lines = order.filter((label) => groups.has(label));
  const drawn = lines.filter((label) => order.indexOf(label) < COLORS);
  const times = steps(period);
  return [
    drawn.length < lines.length
      ? message("info", `The charts show ${drawn.length} of ${lines.length} lines. The table has all of them.`) : "",
    ...measures(kind).map(({ key, title, unit, value, weight, format }) => {
      const control = summed && key && choice(`${title}, how to count`, [["request", "Per request"], ["sum", "Summed"]],
        summed.modes[key], (mode) => summed.choose(key, mode));
      if (control && summed.modes[key] === "sum") return summedChart({ key, title, control, summed, order, signal });
      return timeChart({
        title,
        note: unit,
        times,
        format,
        signal,
        control,
        series: drawn.map((label) => ({
          label,
          color: color(order.indexOf(label)),
          values: overTime(groups.get(label), period, times.length, value, weight),
        })).filter(({ values }) => values.some((v) => v !== null)),
      });
    }),
    overall(lines, groups, kind, first, summed),
  ];
}

/** Every line with the speeds of its requests added up, and the total of the local backends. */
function summedChart({ key, title, control, summed, order, signal }) {
  const { period, lines, total, kept_from: keptFrom } = summed.data;
  const times = steps(period);
  const values = (points) => {
    const found = new Map(points.map((point) => [point.ts, point[key]]));
    return times.map((t) => found.get(t) ?? null);
  };
  const series = order.filter((label, i) => i < COLORS && lines.has(label))
    .map((label) => ({ label, color: color(order.indexOf(label)), values: values(lines.get(label).points) }));
  if (total.points.length) series.push({ label: "Total, local backends", color: "--ink", values: values(total.points) });
  const days = Math.round((Date.now() - keptFrom) / 86400000);
  return timeChart({
    title: `${title}, summed`,
    note: period.from < keptFrom - period.step ? `tokens per second; only the last ${days} days are known` : "tokens per second, requests running together added up",
    times,
    format: speed,
    signal,
    control,
    series: series.filter((line) => line.values.some((v) => v !== null)),
  });
}

function overall(lines, groups, kind, first, summed) {
  const kinds = measures(kind);
  const sums = summed ? kinds.filter((m) => m.key) : [];
  const cells = (found) => sums.map(({ key }) => h("td", { class: "number" }, speed(found?.overall[key] ?? null)));
  return h("section", { class: "card" }, h("h2", {}, "Whole period"),
    lines.length ? h("div", { class: "scroll" }, h("table", {},
      h("thead", {}, h("tr", {}, h("th", { scope: "col" }, first),
        ["Requests", "Prompt tokens", "Generated tokens", ...kinds.map((m) => m.title), ...sums.map((m) => `${m.title}, summed`)]
          .map((t) => h("th", { scope: "col", class: "number" }, t)))),
      h("tbody", {}, lines.map((label) => {
        const points = groups.get(label);
        const sum = (key) => points.reduce((total, p) => total + p[key], 0);
        return h("tr", {}, h("th", { scope: "row" }, label),
          ["requests", "prompt_tokens", "completion_tokens"].map((key) => h("td", { class: "number" }, number(sum(key)))),
          kinds.map(({ value, weight, format }) => h("td", { class: "number" }, format(mean(points, value, weight)))),
          cells(summed?.data.lines.get(label)));
      })),
      sums.length ? h("tfoot", {}, h("tr", {}, h("th", { scope: "row" }, "Total, local backends"),
        h("td", { colspan: 3 + kinds.length }), cells(summed.data.total))) : "")) : h("p", { class: "empty" }, "No requests in this period."));
}

/** Points by the label that `name` gives them. */
export function groupBy(points, name) {
  const groups = new Map();
  for (const point of points) {
    const label = name(point);
    if (!groups.has(label)) groups.set(label, []);
    groups.get(label).push(point);
  }
  return groups;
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
