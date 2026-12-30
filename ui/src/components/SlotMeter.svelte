<script lang="ts">
  let { used, total }: { used: number; total: number } = $props();
</script>

<div class="slots">
  <div class="row"><span>Slots</span><span>{used} / {total}</span></div>
  <div class="meter" aria-hidden="true">
    <div
      class={{ full: used >= total }}
      style:width="{total ? Math.min(100, (100 * used) / total) : 0}%"
    ></div>
  </div>
</div>
