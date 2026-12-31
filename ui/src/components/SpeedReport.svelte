<script lang="ts">
  // Charts and a table of speeds, for the admin's performance page and the usage page.
  import { color, COLORS, steps, type Series } from "../lib/charts.ts";
  import { number, speed } from "../lib/format.ts";
  import {
    mean,
    measures,
    overTime,
    type Kind,
    type Measure,
  } from "../lib/speeds.ts";
  import type { Period, Point, SummedLine, Throughput } from "../lib/types.ts";
  import Choice from "./Choice.svelte";
  import Message from "./Message.svelte";
  import TimeChart from "./TimeChart.svelte";

  type Mode = "request" | "sum";

  interface Props {
    period: Period;
    /** The points of every line by its key. */
    groups: Map<string, Point[]>;
    /** All keys, also those that are filtered out: the position of a line decides its colour. */
    order: string[];
    /** What a line is called, if not like its key. */
    label?: (key: string) => string;
    kind: Kind;
    /** What the lines are. */
    first: string;
    /** With it, the speed charts can also show summed speeds. */
    summed?: {
      data: Omit<Throughput, "lines"> & { lines: Map<string, SummedLine> };
      modes: { tg: Mode; prefill: Mode };
      choose: (key: "tg" | "prefill", mode: Mode) => void;
    };
  }

  let {
    period,
    groups,
    order,
    label = (key) => key,
    kind,
    first,
    summed,
  }: Props = $props();

  const lines = $derived(order.filter((line) => groups.has(line)));
  const drawn = $derived(lines.filter((line) => order.indexOf(line) < COLORS));
  const times = $derived(steps(period));
  const kinds = $derived(measures(kind));
  const sums = $derived(summed ? kinds.filter((m) => m.key) : []);

  const perRequest = (measure: Measure): Series[] =>
    drawn
      .map((line) => ({
        label: label(line),
        color: color(order.indexOf(line)),
        values: overTime(
          groups.get(line)!,
          period,
          times.length,
          measure.value,
          measure.weight,
        ),
      }))
      .filter(({ values }) => values.some((v) => v !== null));

  /** Every line with the speeds of its requests added up, and the total of the local backends. */
  function summedChart(key: "tg" | "prefill") {
    const { data } = summed!;
    const at = steps(data.period);
    const values = (points: Throughput["total"]["points"]) => {
      const found = new Map(points.map((point) => [point.ts, point[key]]));
      return at.map((t) => found.get(t) ?? null);
    };
    const series: Series[] = order
      .filter((line, i) => i < COLORS && data.lines.has(line))
      .map((line) => ({
        label: label(line),
        color: color(order.indexOf(line)),
        values: values(data.lines.get(line)!.points),
      }));
    if (data.total.points.length) {
      series.push({
        label: "Total, local backends",
        color: "--ink",
        values: values(data.total.points),
      });
    }
    const days = Math.round((Date.now() - data.kept_from) / 86400000);
    return {
      note:
        data.period.from < data.kept_from - data.period.step
          ? `tokens per second; only the last ${days} days are known`
          : "tokens per second, requests running together added up",
      times: at,
      series: series.filter((line) => line.values.some((v) => v !== null)),
    };
  }

  const charts = $derived(
    kinds.map((measure) => {
      const { key, title, unit, format } = measure;
      const isSummed = summed && key && summed.modes[key] === "sum";
      return {
        key,
        title,
        format: (value: number) => (isSummed ? speed : format)(value),
        ...(isSummed
          ? { ...summedChart(key), title: `${title}, summed` }
          : { note: unit, times, series: perRequest(measure) }),
        choiceLabel: `${title}, how to count`,
      };
    }),
  );
</script>

{#if drawn.length < lines.length}
  <Message
    kind="info"
    text="The charts show {drawn.length} of {lines.length} lines. The table has all of them."
  />
{/if}
{#each charts as chart (chart.choiceLabel)}
  {#snippet control()}
    <Choice
      label={chart.choiceLabel}
      options={[
        ["request", "Per request"],
        ["sum", "Summed"],
      ]}
      value={summed!.modes[chart.key!]}
      onchange={(mode) => summed!.choose(chart.key!, mode as Mode)}
    />
  {/snippet}
  <TimeChart
    title={chart.title}
    note={chart.note}
    times={chart.times}
    series={chart.series}
    format={chart.format}
    control={summed && chart.key ? control : undefined}
  />
{/each}
<section class="card">
  <h2>Whole period</h2>
  {#if lines.length}
    <div class="scroll">
      <table>
        <thead>
          <tr>
            <th scope="col">{first}</th>
            {#each ["Requests", "Prompt tokens", "Generated tokens", ...kinds.map((m) => m.title), ...sums.map((m) => `${m.title}, summed`)] as title (title)}
              <th scope="col" class="number">{title}</th>
            {/each}
          </tr>
        </thead>
        <tbody>
          {#each lines as line (line)}
            {const points = $derived(groups.get(line)!)}
            <tr>
              <th scope="row">{label(line)}</th>
              {#each ["requests", "prompt_tokens", "completion_tokens"] as const as key (key)}
                <td class="number">
                  {number(points.reduce((total, p) => total + p[key], 0))}
                </td>
              {/each}
              {#each kinds as { title, value, weight, format } (title)}
                <td class="number">{format(mean(points, value, weight))}</td>
              {/each}
              {#each sums as { key } (key)}
                <td class="number">
                  {speed(summed!.data.lines.get(line)?.overall[key!] ?? null)}
                </td>
              {/each}
            </tr>
          {/each}
        </tbody>
        {#if sums.length}
          <tfoot>
            <tr>
              <th scope="row">Total, local backends</th>
              <td colspan={3 + kinds.length}></td>
              {#each sums as { key } (key)}
                <td class="number">
                  {speed(summed!.data.total.overall[key!])}
                </td>
              {/each}
            </tr>
          </tfoot>
        {/if}
      </table>
    </div>
  {:else}
    <p class="empty">No requests in this period.</p>
  {/if}
</section>
