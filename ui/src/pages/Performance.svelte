<script lang="ts">
  import { onMount } from "svelte";

  import Choice from "../components/Choice.svelte";
  import Message from "../components/Message.svelte";
  import Select from "../components/Select.svelte";
  import SpeedReport from "../components/SpeedReport.svelte";
  import { api, explain, query } from "../lib/api.ts";
  import { namer } from "../lib/names.ts";
  import { pageSignal, refresh } from "../lib/page.ts";
  import { range, RANGE_OPTIONS, RANGES } from "../lib/ranges.ts";
  import { groupBy, type Kind } from "../lib/speeds.ts";
  import type {
    Backend,
    List,
    Model,
    Period,
    Point,
    Throughput,
  } from "../lib/types.ts";

  interface Props {
    params: URLSearchParams;
    remember: (values: object) => void;
  }

  let { params, remember }: Props = $props();

  const OPENROUTER = "openrouter:";
  type Mode = "request" | "sum";
  const mode = (value: string | null): Mode =>
    value === "sum" ? "sum" : "request";

  const signal = pageSignal();
  let filters = $state(
    (() => ({
      range: range(params.get("range")),
      by: (params.get("by") === "model" ? "model" : "backend") as
        "model" | "backend",
      kind: (params.get("kind") === "p50" ? "p50" : "avg") as Kind,
      model: params.get("model") ?? "",
      // How each speed chart counts.
      tg: mode(params.get("tg")),
      prefill: mode(params.get("prefill")),
    }))(),
  );
  let data = $state.raw<{
    period: Period;
    points: Point[];
    throughput: Throughput;
    by: string;
    backends: Backend[];
    models: Model[];
  } | null>(null);
  let loading = $state(false);
  let failure = $state("");

  function set(name: keyof typeof filters, value: string) {
    Object.assign(filters, { [name]: value });
    remember($state.snapshot(filters));
    // Summed speeds come from the server for one grouping and model.
    if (["range", "by", "model"].includes(name)) void load();
  }

  async function load() {
    loading = true;
    const { range, by, model } = filters;
    try {
      const from = Date.now() - RANGES[range].ms;
      const [stats, throughput, backends, models] = await Promise.all([
        api<{ period: Period; points: Point[] }>(`stats${query({ from })}`, {
          signal,
        }),
        api<Throughput>(`throughput${query({ from, by, model })}`, { signal }),
        api<List<Backend>>("backends", { signal }),
        api<List<Model>>("models", { signal }),
      ]);
      // Something else was chosen in the meantime.
      if (
        range !== filters.range ||
        by !== filters.by ||
        model !== filters.model
      ) {
        return;
      }
      data = {
        ...stats,
        throughput,
        by,
        backends: backends.items,
        models: models.items,
      };
      failure = "";
    } catch (error) {
      if (!signal.aborted) failure = explain(error);
    }
    loading = false;
  }

  /** Which line something belongs to. */
  const key = $derived(
    filters.by === "backend"
      ? (p: { target: string; model: string }) => p.target
      : (p: { target: string; model: string }) =>
          p.target.startsWith(OPENROUTER) ? OPENROUTER + p.model : p.model,
  );
  const backendName = $derived(namer(data?.backends ?? []));
  const modelName = $derived(namer(data?.models ?? []));
  /** How a line is called. */
  const label = $derived((line: string) => {
    const isBackend = filters.by === "backend";
    if (!line.startsWith(OPENROUTER)) {
      return isBackend ? backendName(line) : modelName(line);
    }
    const rest = line.slice(OPENROUTER.length);
    return isBackend ? `OpenRouter (${rest})` : `${rest} (OpenRouter)`;
  });
  // Until the answer for another grouping is here, the old one does not fit the lines.
  const fits = $derived(data && data.by === filters.by ? data : null);
  // Lines keep their colour whatever the filter is: it comes from the position among all of them.
  const order = $derived.by(() => {
    if (!fits) return [];
    const known =
      fits.by === "backend"
        ? fits.backends.map((b) => b.id)
        : fits.models.map((m) => m.name);
    const found = [...new Set(fits.points.map(key))].sort();
    return [...known, ...found.filter((line) => !known.includes(line))];
  });
  const groups = $derived(
    groupBy(
      fits?.points.filter((p) => !filters.model || p.model === filters.model) ??
        [],
      key,
    ),
  );
  const models = $derived(
    [
      ...new Set([
        ...(data?.models.map((m) => m.name) ?? []),
        ...(data?.points.map((p) => p.model) ?? []),
      ]),
    ].map((model): [string, string] => [model, modelName(model)]),
  );
  const summed = $derived(
    fits && {
      data: {
        ...fits.throughput,
        lines: new Map(fits.throughput.lines.map((line) => [key(line), line])),
      },
      modes: { tg: filters.tg, prefill: filters.prefill },
      choose: (key: "tg" | "prefill", chosen: Mode) => set(key, chosen),
    },
  );

  onMount(() => refresh(load, signal));
</script>

<div class="filters">
  <Choice
    label="Time range"
    options={RANGE_OPTIONS}
    value={filters.range}
    onchange={(value) => set("range", value)}
  />
  <Choice
    label="Lines"
    options={[
      ["backend", "By backend"],
      ["model", "By model"],
    ]}
    value={filters.by}
    onchange={(value) => set("by", value)}
  />
  <Choice
    label="Speeds"
    options={[
      ["avg", "Average"],
      ["p50", "Median"],
    ]}
    value={filters.kind}
    onchange={(value) => set("kind", value)}
  />
  <Select
    label="Model"
    options={models}
    value={filters.model}
    onchange={(value) => set("model", value)}
  />
</div>
<div class={["stack", { loading }]}>
  {#if failure}
    <Message kind="error" text={failure} />
  {:else if fits && summed}
    <SpeedReport
      period={fits.period}
      {groups}
      {order}
      {label}
      kind={filters.kind}
      first={filters.by === "backend" ? "Backend" : "Model"}
      {summed}
    />
  {:else}
    <p class="muted">Loading…</p>
  {/if}
</div>
