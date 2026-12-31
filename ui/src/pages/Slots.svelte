<script lang="ts">
  import { onMount, untrack } from "svelte";

  import Choice from "../components/Choice.svelte";
  import Legend from "../components/Legend.svelte";
  import Message from "../components/Message.svelte";
  import Select from "../components/Select.svelte";
  import TimeChart from "../components/TimeChart.svelte";
  import { api, explain, query } from "../lib/api.ts";
  import { color, steps } from "../lib/charts.ts";
  import { NONE, number } from "../lib/format.ts";
  import { onOverview } from "../lib/live.ts";
  import { nameOf, namer } from "../lib/names.ts";
  import { pageSignal, refresh } from "../lib/page.ts";
  import { range, RANGE_OPTIONS, RANGES } from "../lib/ranges.ts";
  import type { Overview, SlotUsage } from "../lib/types.ts";

  interface Props {
    params: URLSearchParams;
    remember: (values: object) => void;
  }

  let { params, remember }: Props = $props();

  /** Keys with a colour of their own. The eighth is left out to keep them easy to tell apart. */
  const OWN_COLORS = 7;
  const OTHER = "Other keys";
  const slots = (value: number) => number(value, 2);
  const hours = (value: number) => number(value, 1);

  interface Row {
    id: string;
    name: string;
    now: number;
    share: number;
    where: string[];
    avg: number;
    peak: number;
    hours: number;
    requests: number;
  }

  interface Column {
    id: string;
    title: string;
    value?: (row: Row) => string | number;
    text?: boolean;
  }

  const COLUMNS: Column[] = [
    {
      id: "name",
      title: "API key",
      value: (r) => r.name.toLowerCase(),
      text: true,
    },
    { id: "now", title: "Slots now", value: (r) => r.now },
    { id: "share", title: "Share of capacity", value: (r) => r.share },
    { id: "where", title: "Now on", text: true },
    { id: "avg", title: "Average slots", value: (r) => r.avg },
    { id: "peak", title: "Peak on one backend", value: (r) => r.peak },
    { id: "hours", title: "Slot-hours", value: (r) => r.hours },
    { id: "requests", title: "Requests", value: (r) => r.requests },
  ];

  const signal = pageSignal();
  let filters = $state(
    (() => ({
      range: range(params.get("range")),
      key: params.get("key") ?? "",
      backend: params.get("backend") ?? "",
      model: params.get("model") ?? "",
    }))(),
  );
  let sort = $state({ by: "hours", up: false });
  let past = $state.raw<SlotUsage | null>(null);
  let overview = $state.raw<Overview | null>(null);
  let connected = $state(true);
  let loading = $state(false);
  let failure = $state("");
  /** Colour position by key id. */
  let colors = $state.raw(new Map<string, number>());

  function set(name: keyof typeof filters, value: string) {
    Object.assign(filters, { [name]: value });
    remember($state.snapshot(filters));
    if (name === "range") void load();
  }

  type Entry = { api_key_id: string; backend_id: string; model: string };
  const matches = (entry: Entry) =>
    (!filters.key || entry.api_key_id === filters.key) &&
    (!filters.backend || entry.backend_id === filters.backend) &&
    (!filters.model || entry.model === filters.model);

  const items = $derived((past?.items ?? []).filter(matches));
  const holders = $derived((overview?.holders ?? []).filter(matches));
  const capacity = $derived(
    (overview?.backends ?? []).filter(
      (b) =>
        b.enabled &&
        (!filters.backend || b.id === filters.backend) &&
        (!filters.model || b.model === filters.model),
    ),
  );

  /** The name of a key, or its id when it has none. */
  function name(id: string, live = overview): string {
    const key = past?.keys[id];
    const known =
      key?.name ||
      live?.holders?.find((holder) => holder.api_key_id === id)?.name ||
      id;
    return key?.deleted ? `${known} (deleted)` : known;
  }

  const backendName = $derived(namer(overview?.backends ?? []));
  const modelName = $derived(
    namer(
      (overview?.backends ?? []).map((b) => ({
        id: b.model,
        display_name: b.model_display_name,
      })),
    ),
  );

  /** The busiest keys of the period get a colour. Filters do not change it. */
  function assignColors() {
    const total = new Map<string, number>();
    for (const item of past?.items ?? []) {
      total.set(
        item.api_key_id,
        (total.get(item.api_key_id) ?? 0) + item.slot_hours,
      );
    }
    const busiest = [...total.keys()]
      .sort((a, b) => total.get(b)! - total.get(a)! || a.localeCompare(b))
      .slice(0, OWN_COLORS);
    // Keys that already have a colour keep it.
    const kept = new Map([...colors].filter(([id]) => busiest.includes(id)));
    const taken = [...kept.values()];
    const free = Array.from({ length: OWN_COLORS }, (_, i) => i).filter(
      (i) => !taken.includes(i),
    );
    for (const id of busiest) if (!kept.has(id)) kept.set(id, free.shift()!);
    colors = kept;
  }

  /** Adds colours for keys that are new since the last load, as long as there are any. */
  function assignNew() {
    const next = new Map(colors);
    for (const { api_key_id: id } of overview?.holders ?? []) {
      if (next.has(id) || next.size >= OWN_COLORS) continue;
      const used = [...next.values()];
      next.set(
        id,
        Array.from({ length: OWN_COLORS }, (_, i) => i).find(
          (i) => !used.includes(i),
        )!,
      );
    }
    if (next.size !== colors.size) colors = next;
  }

  /** Sums `value` of the entries per key with a colour, and of all others, in a fixed order. */
  function byColor<T extends { api_key_id: string }, V>(
    entries: T[],
    value: (entries: T[]) => V,
    live = overview,
  ) {
    const groups = [...colors]
      .sort((a, b) => a[1] - b[1])
      .map(([id, position]) => ({
        label: name(id, live),
        color: color(position),
        entries: entries.filter((e) => e.api_key_id === id),
      }));
    groups.push({
      label: OTHER,
      color: color(-1),
      entries: entries.filter((e) => !colors.has(e.api_key_id)),
    });
    return groups
      .filter((g) => g.entries.length)
      .map((g) => ({ ...g, value: value(g.entries) }));
  }

  const sumSlots = (entries: { slots: number }[]) =>
    entries.reduce((total, entry) => total + entry.slots, 0);

  const used = $derived(sumSlots(holders));
  const total = $derived(capacity.reduce((sum, b) => sum + b.slots, 0));
  const most = $derived(
    Math.max(1, ...capacity.map((b) => Math.max(b.slots, b.in_flight))),
  );
  const bars = $derived(
    capacity.map((backend) => {
      const groups = byColor(
        holders.filter((holder) => holder.backend_id === backend.id),
        sumSlots,
      );
      const inUse = sumSlots(groups.flatMap((g) => g.entries));
      return {
        backend,
        groups,
        inUse,
        text:
          groups.map(({ label, value }) => `${label} ${value}`).join(", ") ||
          "idle",
        context: (overview?.slot_prompts ?? []).filter(
          (p) =>
            p.backend_id === backend.id &&
            (!filters.key || p.api_key_id === filters.key) &&
            (!filters.model || p.model === filters.model),
        ),
      };
    }),
  );

  /** One row per key. */
  const table = $derived.by(() => {
    const found = new Map<string, Row>();
    const row = (id: string) => {
      if (!found.has(id)) {
        found.set(id, {
          id,
          name: name(id),
          now: 0,
          share: 0,
          where: [],
          avg: 0,
          peak: 0,
          hours: 0,
          requests: 0,
        });
      }
      return found.get(id)!;
    };
    for (const item of items) {
      const r = row(item.api_key_id);
      r.avg += item.avg_slots;
      r.peak = Math.max(r.peak, item.peak);
      r.hours += item.slot_hours;
      r.requests += item.requests;
    }
    for (const holder of holders) {
      const r = row(holder.api_key_id);
      r.now += holder.slots;
      r.where.push(`${backendName(holder.backend_id)} ${holder.slots}`);
    }
    for (const r of found.values()) r.share = total ? r.now / total : 0;
    return [...found.values()];
  });

  const sorted = $derived.by(() => {
    const value = COLUMNS.find(({ id }) => id === sort.by)!.value!;
    return [...table].sort(
      (a, b) =>
        (value(a) < value(b)
          ? -1
          : value(a) > value(b)
            ? 1
            : a.id.localeCompare(b.id)) * (sort.up ? 1 : -1),
    );
  });

  const sums = $derived.by((): Row => {
    const add = (key: "now" | "share" | "avg" | "hours" | "requests") =>
      table.reduce((sum, r) => sum + r[key], 0);
    return {
      id: "",
      name: "",
      now: add("now"),
      share: add("share"),
      where: [],
      avg: add("avg"),
      peak: Math.max(0, ...table.map((r) => r.peak)),
      hours: add("hours"),
      requests: add("requests"),
    };
  });

  const cells = (r: Row) => [
    r.now,
    `${Math.round(100 * r.share)}%`,
    r.where.join(", ") || NONE,
    slots(r.avg),
    r.peak,
    hours(r.hours),
    number(r.requests),
  ];

  function sortBy({ id, text }: Column) {
    sort = { by: id, up: sort.by === id ? !sort.up : Boolean(text) };
  }

  // The chart of the past does not follow every live event, which would draw it anew.
  const chart = $derived.by(() => {
    if (!past) return null;
    const live = untrack(() => overview);
    const { period } = past;
    const times = steps(period);
    const series = byColor(
      items,
      (entries) => {
        const values = times.map(() => 0);
        for (const point of entries.flatMap((entry) => entry.points)) {
          values[(point.ts - period.from) / period.step]! += point.avg_slots;
        }
        return values;
      },
      live,
    ).map(({ label, color, value }) => ({ label, color, values: value }));
    return {
      times,
      series,
      average: items.reduce((sum, item) => sum + item.avg_slots, 0),
      hours: items.reduce((sum, item) => sum + item.slot_hours, 0),
    };
  });

  const ranking = $derived(
    table.filter((r) => r.hours > 0).sort((a, b) => b.hours - a.hours),
  );

  const unique = (values: string[]) => [...new Set(values)].sort();
  const seen = $derived([...(past?.items ?? []), ...(overview?.holders ?? [])]);
  const options = $derived({
    key: unique(seen.map((e) => e.api_key_id)).map((id): [string, string] => [
      id,
      name(id),
    ]),
    backend: unique([
      ...seen.map((e) => e.backend_id),
      ...(overview?.backends ?? []).map((b) => b.id),
    ]).map((id): [string, string] => [id, backendName(id)]),
    model: unique([
      ...seen.map((e) => e.model),
      ...(overview?.backends ?? []).map((b) => b.model),
    ]).map((id): [string, string] => [id, modelName(id)]),
  });

  const swatch = (id: string) => `var(${color(colors.get(id) ?? -1)})`;

  async function load() {
    loading = true;
    const chosen = filters.range;
    try {
      const loaded = await api<SlotUsage>(
        `slot-usage${query({ from: Date.now() - RANGES[chosen].ms })}`,
        { signal },
      );
      // Another range was chosen in the meantime.
      if (chosen !== filters.range) return;
      past = loaded;
      assignColors();
      assignNew();
      failure = "";
    } catch (error) {
      if (!signal.aborted) failure = explain(error);
    }
    loading = false;
  }

  onMount(() => {
    refresh(load, signal);
    return onOverview((latest, isConnected) => {
      connected = isConnected;
      overview = latest ?? overview;
      assignNew();
    });
  });
</script>

<div class="filters">
  <Choice
    label="Time range"
    options={RANGE_OPTIONS}
    value={filters.range}
    onchange={(value) => set("range", value)}
  />
  {#each [["key", "API key"], ["backend", "Backend"], ["model", "Model"]] as const as [id, label] (id)}
    <Select
      {label}
      options={options[id]}
      value={filters[id]}
      onchange={(value) => set(id, value)}
    />
  {/each}
</div>
<div aria-live="polite">
  {#if !connected}
    <Message
      kind="warning"
      text="Connection lost. The live numbers are old; trying again…"
    />
  {/if}
</div>
<div class="stack">
  <section class="card" aria-label="Slots in use now">
    {#if !overview}
      <p class="muted">Loading…</p>
    {:else}
      <div class="row">
        <h2>Slots in use now</h2>
        <span class="muted">{used} of {total} slots</span>
      </div>
      <Legend series={byColor(holders, sumSlots)} />
      {#if !capacity.length}
        <p class="empty">No backend matches the filters.</p>
      {/if}
      <div class="bars">
        {#each bars as { backend, groups, inUse, text, context } (backend.id)}
          <div>{nameOf(backend)}</div>
          <div role="img" aria-label={text}>
            <div
              class="track"
              style:width="{(100 * Math.max(backend.slots, inUse)) / most}%"
            >
              {#each groups as { label, color: fill, value } (label)}
                <div
                  class="part"
                  title="{label}: {value}"
                  style:background="var({fill})"
                  style:flex-grow={value}
                ></div>
              {/each}
              <div
                class="rest"
                style:flex-grow={Math.max(0, backend.slots - inUse)}
              ></div>
            </div>
          </div>
          <div class="number">
            {inUse} / {backend.slots}
            {#if backend.text && context.length > 0}
              <div class="muted">
                context {context.map((p) => p.prompt_tokens ?? NONE).join(", ")}
              </div>
            {/if}
          </div>
        {/each}
      </div>
    {/if}
  </section>
  <section class="card" aria-label="Usage per API key">
    <h2>Usage per API key</h2>
    {#if table.length}
      <div class="scroll">
        <table>
          <thead>
            <tr>
              {#each COLUMNS as column (column.id)}
                {const order = $derived(
                  sort.by === column.id
                    ? sort.up
                      ? "ascending"
                      : "descending"
                    : undefined,
                )}
                <th
                  scope="col"
                  class={{ number: !column.text }}
                  aria-sort={order}
                >
                  {#if column.value}
                    <button
                      type="button"
                      class="sort"
                      onclick={() => sortBy(column)}
                    >
                      {column.title}{#if order}<span aria-hidden="true">
                          {sort.up ? " ↑" : " ↓"}
                        </span>{/if}
                    </button>
                  {:else}
                    {column.title}
                  {/if}
                </th>
              {/each}
            </tr>
          </thead>
          <tbody>
            {#each sorted as row (row.id)}
              <tr>
                <th scope="row">
                  <span
                    class="swatch"
                    aria-hidden="true"
                    style:background={swatch(row.id)}
                  ></span>{row.name}
                </th>
                {#each cells(row) as cell, i (i)}
                  <td class={{ number: !COLUMNS[i + 1]!.text }}>{cell}</td>
                {/each}
              </tr>
            {/each}
          </tbody>
          <tfoot>
            <tr>
              <th scope="row">Total</th>
              {#each cells(sums) as cell, i (i)}
                <td class={{ number: !COLUMNS[i + 1]!.text }}>{cell}</td>
              {/each}
            </tr>
          </tfoot>
        </table>
      </div>
    {:else}
      <p class="empty">No API key used a slot in this period.</p>
    {/if}
    <p class="muted">
      “Now” is live. The other numbers are for the last {RANGES[
        filters.range
      ].label.replace(/^1 /, "")}, idle time included. Requests to OpenRouter
      use no slots.
    </p>
  </section>
  <div class={["stack", { loading }]}>
    {#if failure}
      <Message kind="error" text={failure} />
    {:else if chart}
      <TimeChart
        title="Average slots over time"
        note="{slots(chart.average)} on average"
        times={chart.times}
        series={chart.series}
        format={slots}
        stacked
      />
      <section class="card" aria-label="Slot-hours per API key">
        <div class="row">
          <h2>Slot-hours per API key</h2>
          <span class="muted">{hours(chart.hours)} in total</span>
        </div>
        {#if ranking.length}
          <div class="bars">
            {#each ranking as row (row.id)}
              <div>{row.name}</div>
              <div>
                <div
                  class="bar"
                  title="{row.name}: {hours(row.hours)} slot-hours"
                  style:width="{(100 * row.hours) / ranking[0]!.hours}%"
                  style:background={swatch(row.id)}
                ></div>
              </div>
              <div class="number">{hours(row.hours)}</div>
            {/each}
          </div>
        {:else}
          <p class="empty">No data in this period.</p>
        {/if}
      </section>
    {/if}
  </div>
</div>
