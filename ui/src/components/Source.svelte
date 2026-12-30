<script lang="ts">
  // Where an entry comes from.
  import type { Origin } from "../lib/types.ts";

  let { origin }: { origin: Origin | undefined } = $props();
</script>

{#if !origin?.in_yaml}
  <span class="badge">added here</span>
{:else if !origin.overridden.length}
  <span class="badge">YAML</span>
{:else}
  <span class="badge changed" title="Changed: {origin.overridden.join(', ')}">
    YAML, changed
  </span>
{/if}
