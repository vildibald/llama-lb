<script module lang="ts">
  /** Lines on a grid of 24. */
  const paths = {
    menu: "M4 7h16M4 12h16M4 17h16",
    close: "M6 6l12 12M18 6L6 18",
    logout: "M10 5H5v14h5M14 8l4 4-4 4M9 12h9",
    docs: "M12 6.5C10 5 7 4.5 4 5v13c3-.5 6 0 8 1.5c2-1.5 5-2 8-1.5V5c-3-.5-6 0-8 1.5zM12 6.5v13",
    dashboard: "M4 4h7v9H4zM13 4h7v5h-7zM13 11h7v9h-7zM4 15h7v5H4z",
    performance: "M4 19h16M4 15l5-5 4 3 7-8",
    slots: "M5 20V11M12 20V4M19 20v-6",
    backends: "M4 5h16v6H4zM4 13h16v6H4zM8 8v.01M8 16v.01",
    models: "M12 3l8 4.5v9L12 21l-8-4.5v-9zM4 7.5l8 4.5 8-4.5M12 12v9",
    keys: "M14 4a6 6 0 1 1-5.2 9L4 18v2h4v-2h2v-2h2l.8-1A6 6 0 0 1 14 4zM16 8v.01",
    users:
      "M9 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7zM3 20c0-4 3-6 6-6s6 2 6 6M16 4.5a3.5 3.5 0 0 1 0 6.5M17.5 14.5c2.2.8 3.5 2.700 3.5 5.500",
    openrouter:
      "M12 3a9 9 0 1 0 0 18a9 9 0 1 0 0-18zM3 12h18M12 3c-5 5-5 13 0 18M12 3c5 5 5 13 0 18",
    mcp: "M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0zM12 17v4",
    logs: "M8 6h12M8 12h12M8 18h12M4 6v.01M4 12v.01M4 18v.01",
    settings: "M4 7h10M18 7h2M4 17h4M12 17h8M16 5v4M10 15v4",
    account:
      "M12 3a9 9 0 1 0 0 18a9 9 0 1 0 0-18zM12 7.5a3 3 0 1 0 0 6a3 3 0 1 0 0-6zM6.500 19c1-3 3-4 5.500-4s4.500 1 5.500 4",
  };

  export type IconName = keyof typeof paths;
</script>

<script lang="ts">
  let { name }: { name: IconName } = $props();
</script>

<svg viewBox="0 0 24 24" aria-hidden="true"><path d={paths[name]} /></svg>

<style>
  svg {
    display: block;
    flex: none;
    width: 1.25rem;
    height: 1.25rem;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.75;
    stroke-linecap: round;
    stroke-linejoin: round;
  }
</style>
