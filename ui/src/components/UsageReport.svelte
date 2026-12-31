<script lang="ts">
  // How busy the models are, and the speeds of one's own requests.
  import { onMount } from "svelte";

  import { api, explain, query } from "../lib/api.ts";
  import { nameOf, namer, type Named } from "../lib/names.ts";
  import { pageSignal, refresh } from "../lib/page.ts";
  import { range, RANGE_OPTIONS, RANGES } from "../lib/ranges.ts";
  import { groupBy, type Kind } from "../lib/speeds.ts";
  import type { Period, Point } from "../lib/types.ts";
  import Choice from "./Choice.svelte";
  import Message from "./Message.svelte";
  import SlotMeter from "./SlotMeter.svelte";
  import SpeedReport from "./SpeedReport.svelte";

  interface Props {
    /** Of the API, before `models` and `performance`. */
    path?: string;
    /** The filters to start with. */
    params: URLSearchParams;
    remember: (filters: object) => void;
    /** Gets the name of whoever is asking. */
    who?: (name: string) => void;
    /** What to say about a model that may not be used. */
    refused: string;
  }

  let { path = "", params, remember, who, refused }: Props = $props();

  const LIVE_MS = 5000;
  /** Starts the key of a line for a model at OpenRouter. */
  const OPENROUTER = "openrouter:";
  const signal = pageSignal();

  interface LiveModel {
    name: string;
    display_name?: string | null;
    slots: number;
    in_use: number;
    allowed: boolean;
  }

  let filters = $state(
    (() => ({
      range: range(params.get("range")),
      kind: (params.get("kind") === "p50" ? "p50" : "avg") as Kind,
    }))(),
  );
  let models = $state.raw<LiveModel[]>([]);
  let days = $state<number | null>(null);
  /** Only changes when the models do, so that the charts are not drawn anew every few seconds. */
  let known = $state.raw<Named[]>([]);
  let data = $state.raw<{ period: Period; points: Point[] } | null>(null);
  let loading = $state(false);
  let warning = $state("");
  let failure = $state("");

  const groups = $derived(
    data &&
      groupBy(data.points, (point) =>
        point.openrouter ? OPENROUTER + point.model : point.model,
      ),
  );
  const names = $derived(known.map((model) => model.name!));
  const nameById = $derived(namer(known));
  const label = $derived((line: string) =>
    line.startsWith(OPENROUTER)
      ? `${line.slice(OPENROUTER.length)} (OpenRouter)`
      : nameById(line),
  );
  const order = $derived([
    ...names,
    ...[...(groups?.keys() ?? [])]
      .filter((line) => !names.includes(line))
      .sort(),
  ]);

  function set(name: "range" | "kind", value: string) {
    Object.assign(filters, { [name]: value });
    remember($state.snapshot(filters));
    if (name === "range") void load();
  }

  async function live() {
    if (document.hidden) return;
    try {
      const answer = await api<{
        key: string;
        days: number;
        models: LiveModel[];
      }>(`${path}models`, { signal });
      const found = answer.models.map(({ name, display_name }) => ({
        name,
        display_name,
      }));
      if (JSON.stringify(found) !== JSON.stringify(known)) known = found;
      who?.(answer.key);
      days = answer.days;
      models = answer.models;
      warning = "";
    } catch (error) {
      if (signal.aborted) return;
      warning = `${explain(error)} The numbers below are old; trying again…`;
    }
  }

  async function load() {
    loading = true;
    const chosen = filters.range;
    try {
      const answer = await api<{ period: Period; points: Point[] }>(
        `${path}performance${query({ from: Date.now() - RANGES[chosen].ms })}`,
        { signal },
      );
      // Another range was chosen in the meantime.
      if (chosen !== filters.range) return;
      data = answer;
      failure = "";
    } catch (error) {
      if (signal.aborted) return;
      failure = explain(error);
    }
    loading = false;
  }

  onMount(() => {
    void live().then(() => {
      if (signal.aborted) return;
      const timer = setInterval(live, LIVE_MS);
      signal.addEventListener("abort", () => clearInterval(timer));
      refresh(load, signal);
    });
  });
</script>

<div aria-live="polite">
  {#if warning}<Message kind="warning" text={warning} />{/if}
</div>
<section>
  <h2>Slots in use now</h2>
  <p class="muted">
    By everyone together. When all slots of a model are in use, a request may be
    answered by another model or be refused.
  </p>
  <div class="cards">
    {#each models as model (model.name)}
      <section class="card" aria-label={nameOf(model)}>
        <h3>{nameOf(model)}</h3>
        <SlotMeter used={model.in_use} total={model.slots} />
        {#if !model.allowed}<p class="muted">{refused}</p>{/if}
      </section>
    {/each}
  </div>
</section>
<section>
  <h2>Your requests</h2>
  <div class="filters">
    <Choice
      label="Time range"
      options={RANGE_OPTIONS}
      value={filters.range}
      onchange={(value) => set("range", value)}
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
  </div>
  <div class={["stack", { loading }]}>
    {#if failure}
      <Message kind="error" text={failure} />
    {:else if data && groups}
      <SpeedReport
        period={data.period}
        {groups}
        {order}
        {label}
        kind={filters.kind}
        first="Model"
      />
    {:else}
      <p class="muted">Loading…</p>
    {/if}
  </div>
  <p class="muted">
    {#if days !== null}Requests are kept for {days} days.{/if}
  </p>
</section>
