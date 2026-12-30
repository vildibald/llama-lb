<script lang="ts">
  // Something the user can copy, with a button that does it.
  let {
    command,
    label,
    primary = false,
  }: { command: string; label: string; primary?: boolean } = $props();

  let input: HTMLInputElement;
  let said = $state("Copy");

  async function copy() {
    input.select();
    try {
      await navigator.clipboard.writeText(command);
      said = "Copied";
    } catch {
      said = "Press Ctrl+C";
    }
  }
</script>

<div class="row command">
  <input
    bind:this={input}
    value={command}
    readonly
    aria-label={label}
    onfocus={() => input.select()}
  />
  <button type="button" class={{ primary }} onclick={copy}>{said}</button>
</div>
