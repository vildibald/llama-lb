<script lang="ts">
  let { kind, text }: { kind: "info" | "warning" | "error"; text: string } =
    $props();
</script>

<p class="message {kind}" role={kind === "error" ? "alert" : "status"}>
  {text}
</p>
