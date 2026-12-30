<script lang="ts">
  // The page for holders of an API key. The browser asks for the key and sends it with every
  // request.
  import Icon from "./components/Icon.svelte";
  import UsageReport from "./components/UsageReport.svelte";

  let name = $state("");
  const params = new URLSearchParams(location.hash.slice(1));
  const remember = (filters: object) =>
    history.replaceState(
      null,
      "",
      `#${new URLSearchParams(filters as Record<string, string>)}`,
    );
</script>

<header>
  <span class="brand grow">llama-lb</span>
  <a class="docs" href="../docs/"><Icon name="docs" /> API docs</a>
  <span class="user">{name}</span>
</header>
<main>
  <h1>Usage</h1>
  <UsageReport
    {params}
    {remember}
    who={(key) => (name = key)}
    refused="Your key may not use this model."
  />
</main>
