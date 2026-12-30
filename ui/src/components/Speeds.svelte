<script lang="ts">
  // The speeds of a backend or account. Without `text`, there are no tokens to measure.
  import { duration, NONE, number, speed } from "../lib/format.ts";
  import type { Speeds, Stats } from "../lib/types.ts";

  let { speeds, text = true }: { speeds: Speeds; text?: boolean } = $props();

  const WINDOW_MINUTES = 5;

  const pair = (
    stats: Stats,
    format: (value: number) => string,
    unit: string,
  ) =>
    stats.count
      ? `${format(stats.avg)}${unit}, median ${format(stats.p50)}`
      : NONE;
  const summed = (value: number | null) =>
    value === null ? NONE : `${speed(value)} t/s`;

  const rows = $derived([
    ...(text
      ? [
          ["Prefill", pair(speeds.prefill, speed, " t/s")],
          ["Generation", pair(speeds.tg, speed, " t/s")],
          ["Prefill, summed", summed(speeds.summed.prefill)],
          ["Generation, summed", summed(speeds.summed.tg)],
          ["First token", pair(speeds.ttft_ms, duration, "")],
        ]
      : []),
    ["Requests per minute", number(speeds.requests / WINDOW_MINUTES, 1)],
  ]);
</script>

<dl>
  {#each rows as [label, value] (label)}
    <dt>{label}</dt>
    <dd>{value}</dd>
  {/each}
</dl>
