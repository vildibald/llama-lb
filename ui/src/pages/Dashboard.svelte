<script lang="ts">
  import { onMount } from "svelte";

  import BackendState from "../components/BackendState.svelte";
  import Message from "../components/Message.svelte";
  import SlotMeter from "../components/SlotMeter.svelte";
  import SlotTable from "../components/SlotTable.svelte";
  import Speeds from "../components/Speeds.svelte";
  import { NONE, number, speed } from "../lib/format.ts";
  import { onOverview } from "../lib/live.ts";
  import { nameOf } from "../lib/names.ts";
  import type { Overview, Stats } from "../lib/types.ts";

  const WINDOW_MINUTES = 5;

  let overview = $state.raw<Overview | null>(null);
  let connected = $state(true);
  /** Backends whose slots are shown. */
  let open = $state<Record<string, boolean>>({});

  onMount(() =>
    onOverview((latest, isConnected) => {
      connected = isConnected;
      if (latest) overview = latest;
    }),
  );

  const usable = $derived(
    overview?.backends.filter(
      (b) => b.enabled && b.model_enabled && b.health.state !== "down",
    ) ?? [],
  );
  const total = (key: "in_flight" | "slots") =>
    usable.reduce((sum, backend) => sum + backend[key], 0);
  const share = (count: number) =>
    overview!.traffic.requests
      ? `${Math.round((100 * count) / overview!.traffic.requests)}%`
      : NONE;

  const toggle = (id: string) => (open[id] = !open[id]);
</script>

{#snippet tile(label: string, value: string, detail?: string)}
  <div class="tile">
    <div class="label">{label}</div>
    <div class="value">{value}</div>
    {#if detail}<div class="muted">{detail}</div>{/if}
  </div>
{/snippet}

{#snippet speedTile(label: string, stats: Stats | undefined)}
  {#if stats?.count}
    {@render tile(
      label,
      `${speed(stats.avg)} t/s`,
      `median ${speed(stats.p50)} t/s`,
    )}
  {:else}
    {@render tile(label, NONE)}
  {/if}
{/snippet}

{#snippet sumTile(label: string, value: number | null)}
  {@render tile(
    label,
    value === null ? NONE : `${speed(value)} t/s`,
    "requests running together added up",
  )}
{/snippet}

<div aria-live="polite">
  {#if !connected}
    <Message
      kind="warning"
      text="Connection lost. These numbers are old; trying again…"
    />
  {/if}
</div>
{#if !overview}
  <p class="muted">Loading…</p>
{:else}
  {const { traffic, aggregate, backends, openrouter, ts } = $derived(overview)}
  <section aria-label="Summary">
    <div class="tiles">
      {@render tile(
        "Slots in use",
        `${total("in_flight")} / ${total("slots")}`,
        "on backends that are up",
      )}
      {@render tile(
        "Requests per minute",
        number(traffic.requests / WINDOW_MINUTES, 1),
      )}
      {@render tile("Served by the requested model", share(traffic.primary))}
      {@render tile("Sent to another model", share(traffic.model_fallback))}
      {@render tile("Sent to OpenRouter", share(traffic.openrouter))}
      {@render tile("Refused, all slots busy", number(traffic.busy))}
      {@render tile("Failed", number(traffic.failed))}
      {#if aggregate}
        {@render speedTile("Prefill, all local backends", aggregate.prefill)}
        {@render speedTile("Generation, all local backends", aggregate.tg)}
        {@render sumTile("Prefill, summed", aggregate.summed.prefill)}
        {@render sumTile("Generation, summed", aggregate.summed.tg)}
      {/if}
    </div>
    <p class="muted">
      Requests and speeds are from the last {WINDOW_MINUTES} minutes.
    </p>
  </section>
  {#if !backends.length}
    <p>There are no backends yet.</p>
  {:else}
    <div class="cards">
      {#each backends as backend (backend.id)}
        {const slots = $derived(
          (overview.slot_prompts ?? []).filter(
            (p) => p.backend_id === backend.id,
          ),
        )}
        {const isOpen = $derived(!!open[backend.id])}
        <!-- The whole card can be clicked; the button is there for the keyboard, and its click ends up here too. -->
        <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
        <section
          class={["card", "clickable", { open: isOpen }]}
          aria-label={nameOf(backend)}
          onclick={(event) => {
            const target = event.target as Element;
            if (!target.closest(".slot-details")) toggle(backend.id);
          }}
        >
          <div class="row">
            <h2>{nameOf(backend)}</h2>
            <BackendState {backend} now={ts} />
          </div>
          <p class="muted">{backend.model_display_name ?? backend.model}</p>
          <SlotMeter used={backend.in_flight} total={backend.slots} />
          {#if backend.text && slots.length > 0}
            <p class="muted">
              Context: {slots.map((p) => p.prompt_tokens ?? NONE).join(", ")}
            </p>
          {/if}
          <Speeds speeds={backend.speeds} text={backend.text} />
          {#if backend.health.last_error}
            <p class="problem">{backend.health.last_error}</p>
          {/if}
          <button type="button" class="link" aria-expanded={isOpen}>
            {isOpen ? "Hide active slots" : "Show active slots"}
          </button>
          {#if isOpen}
            <SlotTable {slots} now={ts} text={backend.text} />
          {/if}
        </section>
      {/each}
    </div>
  {/if}
  {#if openrouter.length}
    <section>
      <h2>OpenRouter</h2>
      <div class="cards">
        {#each openrouter as account (account.id)}
          <section class="card" aria-label={account.id}>
            <h3>{account.id}</h3>
            <Speeds speeds={account.speeds} />
          </section>
        {/each}
      </div>
    </section>
  {/if}
{/if}
