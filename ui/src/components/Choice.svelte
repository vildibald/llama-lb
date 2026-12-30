<script lang="ts">
  // Buttons of which one is chosen.
  interface Props {
    label: string;
    options: [string, string][];
    value: string;
    onchange: (id: string) => void;
  }

  let { label, options, value, onchange }: Props = $props();
</script>

<div class="choice" role="group" aria-label={label}>
  {#each options as [id, text] (id)}
    <button
      type="button"
      aria-pressed={id === value}
      onclick={() => onchange(id)}
    >
      {text}
    </button>
  {/each}
</div>
