// Charts over time, drawn by uPlot.

import uPlot from "uplot";

import { time } from "./format.ts";
import type { Period } from "./types.ts";

export const COLORS = 8;
/** Colour of the entity at a fixed position, or of everything that has no colour of its own. */
export const color = (index: number) =>
  index >= 0 && index < COLORS ? `--series-${index + 1}` : "--other";

const HEIGHT = 240;

export interface Series {
  label: string;
  color: string;
  /** One for each time; null is a gap. */
  values: (number | null)[];
}

export interface ChartData {
  times: number[];
  series: Series[];
  format: (value: number) => string;
  /** Draws the values on top of each other. */
  stacked: boolean;
}

/** The start of every step of a period from the API. */
export function steps({ from, to, step }: Period): number[] {
  return Array.from(
    { length: Math.ceil((to - from) / step) },
    (_, i) => from + i * step,
  );
}

const css = (name: string) =>
  getComputedStyle(document.documentElement).getPropertyValue(name).trim();

function element(tag: string, className: string, text = ""): HTMLElement {
  const made = document.createElement(tag);
  made.className = className;
  made.textContent = text;
  return made;
}

/** Draws into `plot`, and returns what removes the chart again. */
export function draw(
  plot: HTMLElement,
  { times, series, format, stacked }: ChartData,
): () => void {
  const tip = element("div", "tooltip");
  tip.hidden = true;
  // Drawn from the largest sum down, so each area leaves only its own part visible.
  const sums: number[][] = [];
  if (stacked) {
    let below = times.map(() => 0);
    for (const { values } of series) {
      below = values.map((value, i) => below[i]! + (value ?? 0));
      sums.unshift(below);
    }
  }
  const drawn = stacked ? [...series].reverse() : series;
  // Not the variables, because extensions that darken pages only change the styles of elements.
  const style = getComputedStyle(plot);
  const axis = {
    stroke: () => style.color,
    font: "12px system-ui, sans-serif",
    grid: { stroke: () => style.borderTopColor, width: 1 },
    ticks: { show: false },
  };
  const chart = new uPlot(
    {
      width: 600,
      height: HEIGHT,
      legend: { show: false },
      cursor: {
        y: false,
        drag: { x: false, y: false },
        points: { show: !stacked, size: 9 },
      },
      scales: {
        y: { range: (_, __, max) => [0, max > 0 ? max * 1.08 : 1] },
      },
      axes: [
        {
          ...axis,
          size: 30,
          grid: { show: false },
          values: (_, splits, __, ___, step) =>
            splits.map((split) => tick(split, step)),
        },
        { ...axis, size: 64, values: (_, splits) => splits.map(format) },
      ],
      series: [
        {},
        ...drawn.map(({ color: name }): uPlot.Series =>
          stacked
            ? {
                stroke: () => style.backgroundColor,
                width: 1,
                fill: () => css(name),
                paths: uPlot.paths.stepped!({ align: 1 }),
                points: { show: false },
              }
            : {
                stroke: () => css(name),
                width: 2,
                points: {
                  show: true,
                  size: 6,
                  width: 0,
                  fill: () => css(name),
                  filter: lonely,
                },
              },
        ),
      ],
      hooks: { setCursor: [(u) => readout(u)] },
    },
    [
      times.map((t) => t / 1000),
      ...(stacked ? sums : drawn.map(({ values }) => values)),
    ],
    plot,
  );
  plot.append(tip);

  function readout(u: uPlot) {
    const { idx, left } = u.cursor;
    if (idx === null || idx === undefined || left === undefined || left < 0) {
      tip.hidden = true;
      return;
    }
    const known = series.filter(
      ({ values }) =>
        values[idx] !== null && (!stacked || (values[idx] ?? 0) > 0),
    );
    const entry = (swatchClass: string, value: number, label: string) => {
      const line = element("div", "entry");
      const swatch = element("span", swatchClass);
      line.append(swatch, element("strong", "", format(value)), label);
      return { line, swatch };
    };
    const lines = known.map(({ label, values, color: name }) => {
      const { line, swatch } = entry("swatch line", values[idx]!, label);
      swatch.style.background = `var(${name})`;
      return line;
    });
    if (stacked && known.length > 1) {
      const total = known.reduce((sum, { values }) => sum + values[idx]!, 0);
      lines.push(entry("swatch", total, "Total").line);
    }
    if (!known.length) lines.push(element("div", "", "No data"));
    tip.replaceChildren(element("div", "muted", time(times[idx])), ...lines);
    tip.hidden = false;
    const x = left + u.over.offsetLeft;
    const fits = x + 16 + tip.offsetWidth < plot.clientWidth;
    tip.style.left = `${fits ? x + 16 : Math.max(0, x - 16 - tip.offsetWidth)}px`;
  }

  const events = new AbortController();
  const { signal } = events;
  plot.addEventListener(
    "keydown",
    (event) => {
      const step = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
      if (!step) return;
      event.preventDefault();
      const idx = Math.min(
        times.length - 1,
        Math.max(0, (chart.cursor.idx ?? times.length) + step),
      );
      chart.setCursor({
        left: chart.valToPos(times[idx]! / 1000, "x"),
        top: 10,
      });
    },
    { signal },
  );
  plot.addEventListener(
    "blur",
    () => chart.setCursor({ left: -10, top: -10 }),
    { signal },
  );
  const size = new ResizeObserver(() => {
    if (plot.clientWidth) {
      chart.setSize({ width: plot.clientWidth, height: HEIGHT });
    }
  });
  size.observe(plot);
  matchMedia("(prefers-color-scheme: dark)").addEventListener(
    "change",
    () => chart.redraw(),
    { signal },
  );

  return () => {
    events.abort();
    size.disconnect();
    chart.destroy();
    tip.remove();
  };
}

/** Values between two gaps, which a line alone would not show. */
function lonely(u: uPlot, index: number): number[] {
  const values = u.data[index]!;
  const found: number[] = [];
  for (let i = 0; i < values.length; i++) {
    if (
      values[i] !== null &&
      (values[i - 1] ?? null) === null &&
      (values[i + 1] ?? null) === null
    ) {
      found.push(i);
    }
  }
  return found;
}

function tick(seconds: number, step: number): string {
  const date = new Date(seconds * 1000);
  const isMidnight = date.getHours() === 0 && date.getMinutes() === 0;
  return step >= 86400 || isMidnight
    ? date.toLocaleDateString(undefined, { day: "numeric", month: "short" })
    : date.toLocaleTimeString(undefined, {
        hour: "2-digit",
        minute: "2-digit",
      });
}
