<script lang="ts">
  let {
    series,
    kind = "area",
  }: {
    series: { label: string; color: string }[];
    kind?: "area" | "line";
  } = $props();
</script>

<ul class="legend">
  {#each series as { label, color } (label)}
    <li>
      <span
        class="swatch {kind}"
        aria-hidden="true"
        style:background="var({color})"
      ></span>{label}
    </li>
  {/each}
</ul>
