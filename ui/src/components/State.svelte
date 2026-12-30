<script lang="ts">
  // Whether an API key or a user works.
  import Status from "./Status.svelte";

  let { item }: { item: { enabled: boolean; expires_at?: number | null } } =
    $props();
</script>

{#if !item.enabled}
  <Status kind="neutral" text="Disabled" />
{:else if item.expires_at && item.expires_at <= Date.now()}
  <Status kind="warning" text="Expired" />
{:else}
  <Status kind="good" text="Enabled" />
{/if}
