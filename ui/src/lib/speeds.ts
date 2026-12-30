import { duration, speed } from "./format.ts";
import type { Period, Point } from "./types.ts";

export type Kind = "avg" | "p50";

export interface Measure {
  key: "tg" | "prefill" | null;
  title: string;
  unit: string;
  value: (point: Point) => number | null;
  /** Averages are weighted by the known requests. */
  weight: (point: Point) => number;
  format: (value: number | null) => string;
}

export const measures = (kind: Kind): Measure[] => [
  {
    key: "tg",
    title: "Generation speed",
    unit: "tokens per second",
    value: (p) => p[`tg_${kind}`],
    weight: (p) => p.tg_count,
    format: speed,
  },
  {
    key: "prefill",
    title: "Prefill speed",
    unit: "prompt tokens per second, without cached ones",
    value: (p) => p[`prefill_${kind}`],
    weight: (p) => p.prefill_count,
    format: speed,
  },
  {
    key: null,
    title: "Time to first token",
    unit: "median",
    value: (p) => p.ttft_p50,
    weight: (p) => p.requests,
    format: duration,
  },
];

/** Points by the label that `name` gives them. */
export function groupBy(
  points: Point[],
  name: (point: Point) => string,
): Map<string, Point[]> {
  const groups = new Map<string, Point[]>();
  for (const point of points) {
    const label = name(point);
    if (!groups.has(label)) groups.set(label, []);
    groups.get(label)!.push(point);
  }
  return groups;
}

export function mean(
  points: Point[],
  value: Measure["value"],
  weight: Measure["weight"],
): number | null {
  let sum = 0;
  let count = 0;
  for (const point of points) {
    const found = value(point);
    if (found === null) continue;
    sum += found * weight(point);
    count += weight(point);
  }
  return count ? sum / count : null;
}

/** One value per step; steps without a measurement stay empty. */
export function overTime(
  points: Point[],
  { from, step }: Period,
  count: number,
  value: Measure["value"],
  weight: Measure["weight"],
): (number | null)[] {
  const slots: Point[][] = Array.from({ length: count }, () => []);
  for (const point of points) slots[(point.ts - from) / step]?.push(point);
  return slots.map((slot) => mean(slot, value, weight));
}
