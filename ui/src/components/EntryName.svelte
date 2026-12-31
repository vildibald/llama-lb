<script lang="ts">
  // The name of a backend or model, with the id next to it if that is another one.
  import { nameOf, type Named } from "../lib/names.ts";

  let { item }: { item: Named } = $props();
</script>

{nameOf(item)}
{#if item.display_name}
  <span class="muted">{item.id ?? item.name}</span>
{/if}
