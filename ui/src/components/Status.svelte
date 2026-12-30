<script lang="ts">
  // A state is never told by its colour alone.
  const ICONS = { good: "●", critical: "✕", warning: "▲", neutral: "○" };

  let { kind, text }: { kind: keyof typeof ICONS; text: string } = $props();
</script>

<span class="status {kind}">
  <span class="mark" aria-hidden="true">{ICONS[kind]}</span>{text}
</span>
