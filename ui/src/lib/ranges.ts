const HOUR = 3600_000;

export const RANGES = {
  "1h": { label: "1 hour", ms: HOUR },
  "24h": { label: "24 hours", ms: 24 * HOUR },
  "7d": { label: "7 days", ms: 7 * 24 * HOUR },
  "30d": { label: "30 days", ms: 30 * 24 * HOUR },
};

export type Range = keyof typeof RANGES;

export const RANGE_OPTIONS = Object.entries(RANGES).map(
  ([id, { label }]) => [id, label] as [string, string],
);

export function range(value: string | null): Range {
  return value !== null && value in RANGES ? (value as Range) : "24h";
}
