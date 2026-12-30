// Charts over time, drawn by uPlot, each with a legend, a readout and the same data as a table.

import { h, time } from "./dom.js";
import uPlot from "./vendor/uPlot.esm.js";

export const COLORS = 8;
/** Colour of the entity at a fixed position, or of everything that has no colour of its own. */
export const color = (index) => (index >= 0 && index < COLORS ? `--series-${index + 1}` : "--other");

const HEIGHT = 240;
const css = (name) => getComputedStyle(document.documentElement).getPropertyValue(name).trim();
const swatch = (name, kind) => {
  const mark = h("span", { class: `swatch ${kind}`, "aria-hidden": "true" });
  mark.style.background = `var(${name})`;
  return mark;
};

export function legend(series, kind = "area") {
  return h("ul", { class: "legend" }, series.map(({ label, color: name }) => h("li", {}, swatch(name, kind), label)));
}

/**
 * A chart card. `series` have `label`, `color` and `values`, one for each of `times`; null is a gap.
 * With `stacked`, the values are drawn on top of each other. `control` goes next to the title.
 */
export function timeChart({ title, note, times, series, format, stacked = false, control, signal }) {
  const plot = h("div", { class: "plot", tabindex: "0", role: "img", "aria-label": `${title}. The table below has the same data.` });
  const isEmpty = !series.some(({ values }) => values.some((value) => value !== null));
  const card = h("section", { class: "card chart" },
    h("div", { class: "row" }, h("h2", {}, title), note && h("span", { class: "muted grow" }, note), control),
    series.length > 1 && legend(series, stacked ? "area" : "line"),
    isEmpty ? h("p", { class: "empty" }, "No data in this period.") : plot,
    !isEmpty && table({ title, times, series, format }));
  if (!isEmpty) draw({ plot, times, series, format, stacked, signal });
  return card;
}

function draw({ plot, times, series, format, stacked, signal }) {
  const tip = h("div", { class: "tooltip", hidden: true });
  // Drawn from the largest sum down, so each area leaves only its own part visible.
  const sums = [];
  if (stacked) {
    let below = times.map(() => 0);
    for (const { values } of series) {
      below = values.map((value, i) => below[i] + (value ?? 0));
      sums.unshift(below);
    }
  }
  const drawn = stacked ? [...series].reverse() : series;
  const axis = {
    stroke: () => css("--ink-2"),
    font: "12px system-ui, sans-serif",
    grid: { stroke: () => css("--grid"), width: 1 },
    ticks: { show: false },
  };
  const chart = new uPlot({
    width: 600,
    height: HEIGHT,
    legend: { show: false },
    cursor: { y: false, drag: { x: false, y: false }, points: { show: !stacked, size: 9 } },
    scales: { y: { range: (_, __, max) => [0, max > 0 ? max * 1.08 : 1] } },
    axes: [
      { ...axis, size: 30, grid: { show: false }, values: (_, splits, __, ___, step) => splits.map((s) => tick(s, step)) },
      { ...axis, size: 64, values: (_, splits) => splits.map(format) },
    ],
    series: [{}, ...drawn.map(({ color: name }) => (stacked
      ? { stroke: () => css("--surface"), width: 1, fill: () => css(name), paths: uPlot.paths.stepped({ align: 1 }), points: { show: false } }
      : { stroke: () => css(name), width: 2, points: { show: true, size: 6, width: 0, fill: () => css(name), filter: lonely } }))],
    hooks: { setCursor: [(u) => readout(u)] },
  }, [times.map((t) => t / 1000), ...(stacked ? sums : drawn.map(({ values }) => values))], plot);
  plot.append(tip);

  function readout(u) {
    const { idx, left } = u.cursor;
    if (idx === null || idx === undefined || left < 0) {
      tip.hidden = true;
      return;
    }
    const known = series.filter(({ values }) => values[idx] !== null && (!stacked || values[idx] > 0));
    const total = stacked && known.length > 1 && known.reduce((sum, { values }) => sum + values[idx], 0);
    tip.replaceChildren(h("div", { class: "muted" }, time(times[idx])),
      ...known.map(({ label, values, color: name }) =>
        h("div", { class: "entry" }, swatch(name, "line"), h("strong", {}, format(values[idx])), label)),
      total ? h("div", { class: "entry" }, h("span", { class: "swatch" }), h("strong", {}, format(total)), "Total") : "",
      known.length ? "" : h("div", {}, "No data"));
    tip.hidden = false;
    const x = left + u.over.offsetLeft;
    const fits = x + 16 + tip.offsetWidth < plot.clientWidth;
    tip.style.left = `${fits ? x + 16 : Math.max(0, x - 16 - tip.offsetWidth)}px`;
  }

  plot.addEventListener("keydown", (event) => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    if (!step) return;
    event.preventDefault();
    const idx = Math.min(times.length - 1, Math.max(0, (chart.cursor.idx ?? times.length) + step));
    chart.setCursor({ left: chart.valToPos(times[idx] / 1000, "x"), top: 10 });
  });
  plot.addEventListener("blur", () => chart.setCursor({ left: -10, top: -10 }));

  const size = new ResizeObserver(() => plot.clientWidth && chart.setSize({ width: plot.clientWidth, height: HEIGHT }));
  size.observe(plot);
  const theme = matchMedia("(prefers-color-scheme: dark)");
  theme.addEventListener("change", () => chart.redraw(), { signal });
  signal.addEventListener("abort", () => {
    size.disconnect();
    chart.destroy();
  });
}

/** Values between two gaps, which a line alone would not show. */
function lonely(u, index) {
  const values = u.data[index];
  const found = [];
  for (let i = 0; i < values.length; i++) {
    if (values[i] !== null && (values[i - 1] ?? null) === null && (values[i + 1] ?? null) === null) found.push(i);
  }
  return found;
}

function tick(seconds, step) {
  const date = new Date(seconds * 1000);
  const isMidnight = date.getHours() === 0 && date.getMinutes() === 0;
  return step >= 86400 || isMidnight
    ? date.toLocaleDateString(undefined, { day: "numeric", month: "short" })
    : date.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

/** Built when it is opened: it can have hundreds of rows. */
function table({ title, times, series, format }) {
  const details = h("details", {}, h("summary", {}, "Show as table"));
  details.addEventListener("toggle", () => {
    const rows = times
      .map((t, i) => [t, series.map(({ values }) => values[i])])
      .filter(([, values]) => values.some((value) => value !== null));
    details.append(h("div", { class: "scroll" }, h("table", {},
      h("caption", { class: "hidden" }, title),
      h("thead", {}, h("tr", {}, h("th", { scope: "col" }, "Time"), series.map(({ label }) => h("th", { scope: "col", class: "number" }, label)))),
      h("tbody", {}, rows.map(([t, values]) => h("tr", {}, h("th", { scope: "row" }, time(t)),
        values.map((value) => h("td", { class: "number" }, value === null ? "–" : format(value)))))))));
  }, { once: true });
  return details;
}

/** The start of every step of a period from the API. */
export function steps({ from, to, step }) {
  return Array.from({ length: Math.ceil((to - from) / step) }, (_, i) => from + i * step);
}
