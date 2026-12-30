<script lang="ts">
  import { duration } from "../lib/format.ts";
  import type { LiveBackend } from "../lib/types.ts";
  import Status from "./Status.svelte";

  let { backend, now }: { backend: LiveBackend; now: number } = $props();
</script>

{#if !backend.enabled}
  <Status kind="neutral" text="Disabled" />
{:else if backend.model_enabled === false}
  <Status kind="neutral" text="Model disabled" />
{:else if backend.health.state === "up"}
  <Status kind="good" text="Up" />
{:else if backend.health.state === "down"}
  <Status
    kind="critical"
    text="Down for {duration(Math.max(0, now - backend.health.down_since!))}"
  />
{:else}
  <Status kind="neutral" text="Not checked yet" />
{/if}
