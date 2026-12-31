<script lang="ts">
  import { onMount } from "svelte";

  import Message from "../components/Message.svelte";
  import Select from "../components/Select.svelte";
  import Status from "../components/Status.svelte";
  import { api, ApiError, explain, query } from "../lib/api.ts";
  import { duration, NONE, number, speed, time } from "../lib/format.ts";
  import { namer } from "../lib/names.ts";
  import { pageSignal } from "../lib/page.ts";
  import type { Backend, List, LogEntry } from "../lib/types.ts";

  interface Props {
    params: URLSearchParams;
    remember: (values: object) => void;
  }

  let { params, remember }: Props = $props();

  const ROUTES: [string, string][] = [
    ["primary", "Requested model"],
    ["model_fallback", "Another model"],
    ["openrouter", "OpenRouter"],
  ];
  const STATUSES: [string, string][] = [
    ["ok", "Successful"],
    ["error", "All errors"],
    ["429", "429, all busy"],
    ["499", "499, client left or cancelled"],
    ["502", "502"],
    ["503", "503"],
    ["504", "504"],
  ];
  const COLUMNS = [
    "Time",
    "API key",
    "Model",
    "Target",
    "Route",
    "Status",
    "Prompt",
    "Generated",
    "First token",
    "Prefill",
    "Generation",
    "Duration",
  ];
  const FIRST_NUMBER = 6;
  const FILTERS = [
    ["key", "API key"],
    ["model", "Model"],
    ["target", "Target"],
    ["route", "Route"],
    ["status", "Status"],
  ] as const;
  type Name = (typeof FILTERS)[number][0];

  interface Page {
    items: LogEntry[];
    next: number | null;
    keys?: Record<string, { name?: string | null; deleted?: boolean }>;
  }

  const signal = pageSignal();
  let filters = $state(
    (() =>
      Object.fromEntries(
        FILTERS.map(([name]) => [name, params.get(name) ?? ""]),
      ) as Record<Name, string>)(),
  );
  let rows = $state.raw<LogEntry[]>([]);
  let next = $state<number | null>(null);
  let failure = $state("");
  let loaded = $state(false);
  let request = 0;
  let stream: EventSource | null = null;
  let retry: ReturnType<typeof setTimeout> | undefined;
  // True once older requests have been paged in: live entries must not then trim the table, which
  // would drop rows the user just loaded.
  let paged = false;
  // Grows whenever live entries trim the table, so a paged load that was in flight while trimming
  // can discard its now-gapped result.
  let generation = 0;

  function stop() {
    stream?.close();
    clearTimeout(retry);
    stream = null;
  }

  /** Loads the latest requests, or those before one that is shown already. */
  async function load(before?: number) {
    // Only a reload from the top closes the stream, so paging older requests leaves live updates
    // running. Closing at once also keeps a failed reload from adding rows for the old filters.
    if (!before) {
      stop();
      paged = false;
    }
    const mine = ++request;
    const generationAtStart = generation;
    try {
      const page = await api<Page>(`logs${query({ ...filters, before })}`, {
        signal,
      });
      // The filters have changed in the meantime.
      if (mine !== request) return;
      // Live entries trimmed the table while paging: the page was fetched from a `next` that is no
      // longer shown, so appending it would leave a gap. Keep the trim-updated `next`.
      if (before && generation !== generationAtStart) return;
      if (before) {
        rows = [...rows, ...page.items];
        paged = true;
      } else {
        rows = page.items;
        // 0 when empty: entries logged before the stream opens are not lost. A successful load
        // always sets the stream from its first row.
        openStream(page.items[0]?.id ?? 0);
      }
      next = page.next;
      failure = "";
      loaded = true;
    } catch (error) {
      if (signal.aborted) return;
      if (!before) {
        // Drop rows for the previous filters and do not open the stream with the new filters.
        rows = [];
        next = null;
      }
      failure = explain(error);
    }
  }

  /** Puts new entries on top as they are logged, without replaying what is shown. */
  function openStream(after: number) {
    stop();
    if (signal.aborted) return;
    const source = new EventSource(
      `api/logs/stream${query({ ...filters, after })}`,
    );
    stream = source;
    source.onmessage = (event) => {
      if (signal.aborted) return;
      let items: LogEntry[] | undefined;
      try {
        items = (JSON.parse(event.data) as { items: LogEntry[] }).items;
      } catch {
        return;
      }
      if (!items?.length) return;
      const seen = new Set(rows.map((entry) => entry.id));
      const fresh = items.filter((entry) => !seen.has(entry.id));
      if (!fresh.length) return;
      let shown = [...fresh.reverse(), ...rows];
      // Keep the table bounded, but only on the first page. Trimming drops the oldest shown rows,
      // so page from the oldest row that remains: the trimmed rows are fetched again.
      if (!paged && shown.length > 500) {
        shown = shown.slice(0, 500);
        generation++;
        next = shown.at(-1)!.id;
      }
      rows = shown;
      loaded = true;
      failure = "";
    };
    source.onerror = () => {
      // The browser reconnects by itself after a lost connection, but not after an error answer.
      if (stream !== source || source.readyState !== EventSource.CLOSED) return;
      stream = null;
      const again = () =>
        (retry = setTimeout(() => openStream(rows[0]?.id ?? 0), 3000));
      // Only retry while the session is still valid. A 401 means it has ended (api() shows the
      // login page); other probe failures do not prove that.
      api("me").then(
        () => {
          if (!signal.aborted) again();
        },
        (error: unknown) => {
          const ended = error instanceof ApiError && error.status === 401;
          if (!signal.aborted && !ended) again();
        },
      );
    };
  }

  function set(name: Name, value: string) {
    filters[name] = value;
    remember($state.snapshot(filters));
    void load();
  }

  let names = $state.raw(new Map<string, string>());
  let backendName = $state.raw(namer([]));
  let options = $state.raw<Record<Name, [string, string][]>>({
    key: [],
    model: [],
    target: [],
    route: ROUTES,
    status: STATUSES,
  });

  async function start() {
    const [keys, models, backends, accounts] = await Promise.all([
      api<List<{ id: string; name?: string | null }>>("keys", { signal }),
      api<List<{ name: string }>>("models", { signal }),
      api<List<Backend>>("backends", { signal }),
      api<List<{ id: string }>>("openrouter", { signal }),
    ]);
    names = new Map(keys.items.map((key) => [key.id, key.name || key.id]));
    backendName = namer(backends.items);
    options = {
      ...options,
      key: [...names],
      model: models.items.map(({ name }) => [name, name]),
      target: [
        ...backends.items.map(({ id }): [string, string] => [
          id,
          backendName(id),
        ]),
        ...accounts.items.map(({ id }): [string, string] => [
          `openrouter:${id}`,
          `OpenRouter (${id})`,
        ]),
      ],
    };
    await load();
  }

  const modelOf = (entry: LogEntry) =>
    entry.served_model && entry.served_model !== entry.requested_model
      ? `${entry.requested_model} → ${entry.served_model}`
      : entry.requested_model || NONE;
  const routeOf = (entry: LogEntry) =>
    ROUTES.find(([id]) => id === entry.route)?.[1] ?? NONE;

  onMount(() => {
    start().catch((error: unknown) => {
      if (!signal.aborted) failure = explain(error);
    });
    return stop;
  });
</script>

<div class="filters">
  {#each FILTERS as [name, label] (name)}
    <Select
      {label}
      options={options[name]}
      value={filters[name]}
      onchange={(value) => set(name, value)}
    />
  {/each}
  <button type="button" onclick={() => load()}>Refresh</button>
</div>
<section class="card">
  <div class="scroll tall">
    <table class="log">
      <thead>
        <tr>
          {#each COLUMNS as title, i (title)}
            <th scope="col" class={{ number: i >= FIRST_NUMBER }}>{title}</th>
          {/each}
        </tr>
      </thead>
      <tbody>
        {#each rows as entry (entry.id)}
          <tr>
            <td>{time(entry.ts)}</td>
            <td>{names.get(entry.api_key_id) ?? entry.api_key_id}</td>
            <td>
              {modelOf(entry)}
              {#if entry.error}<div class="problem">{entry.error}</div>{/if}
            </td>
            <td>{entry.target ? backendName(entry.target) : NONE}</td>
            <td>{routeOf(entry)}</td>
            <td>
              <div>
                <Status
                  kind={entry.status < 400
                    ? "good"
                    : entry.status < 500
                      ? "warning"
                      : "critical"}
                  text={String(entry.status)}
                />
                {#if entry.attempts > 1}
                  <div class="hint">{entry.attempts} attempts</div>
                {/if}
              </div>
            </td>
            <td class="number">{number(entry.prompt_tokens)}</td>
            <td class="number">{number(entry.completion_tokens)}</td>
            <td class="number">{duration(entry.ttft_ms)}</td>
            <td class="number">{speed(entry.prefill_tps)}</td>
            <td class="number">{speed(entry.tg_tps)}</td>
            <td class="number">{duration(entry.duration_ms)}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  {#if failure}
    <Message kind="error" text={failure} />
  {:else if loaded && !rows.length}
    <p class="empty">No request matches the filters.</p>
  {/if}
  {#if next !== null}
    <button type="button" onclick={() => load(next!)}>
      Show older requests
    </button>
  {/if}
</section>
