<script lang="ts">
  // A chart card, with a legend, a readout and the same data as a table.
  import type { Snippet } from "svelte";

  import { draw, type Series } from "../lib/charts.ts";
  import { NONE, time } from "../lib/format.ts";
  import Legend from "./Legend.svelte";

  interface Props {
    title: string;
    note?: string;
    times: number[];
    series: Series[];
    format: (value: number) => string;
    stacked?: boolean;
    /** Goes next to the title. */
    control?: Snippet;
  }

  let {
    title,
    note,
    times,
    series,
    format,
    stacked = false,
    control,
  }: Props = $props();

  let plot = $state<HTMLElement>();
  /** The table can have hundreds of rows, so it is only built once it is opened. */
  let opened = $state(false);

  const isEmpty = $derived(
    !series.some(({ values }) => values.some((value) => value !== null)),
  );
  const rows = $derived(
    opened
      ? times
          .map((t, i) => [t, series.map(({ values }) => values[i]!)] as const)
          .filter(([, values]) => values.some((value) => value !== null))
      : [],
  );

  $effect(() => {
    if (!plot) return;
    return draw(plot, { times, series, format, stacked });
  });
</script>

<section class="card chart">
  <div class="row">
    <h2>{title}</h2>
    {#if note}<span class="muted grow">{note}</span>{/if}
    {@render control?.()}
  </div>
  {#if series.length > 1}
    <Legend {series} kind={stacked ? "area" : "line"} />
  {/if}
  {#if isEmpty}
    <p class="empty">No data in this period.</p>
  {:else}
    <!-- The keyboard moves the readout of the chart. -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div
      class="plot"
      tabindex="0"
      role="img"
      aria-label="{title}. The table below has the same data."
      bind:this={plot}
    ></div>
    <details ontoggle={(event) => (opened ||= event.currentTarget.open)}>
      <summary>Show as table</summary>
      {#if opened}
        <div class="scroll">
          <table>
            <caption class="hidden">{title}</caption>
            <thead>
              <tr>
                <th scope="col">Time</th>
                {#each series as { label } (label)}
                  <th scope="col" class="number">{label}</th>
                {/each}
              </tr>
            </thead>
            <tbody>
              {#each rows as [t, values] (t)}
                <tr>
                  <th scope="row">{time(t)}</th>
                  {#each values as value, i (i)}
                    <td class="number">
                      {value === null ? NONE : format(value)}
                    </td>
                  {/each}
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    </details>
  {/if}
</section>
