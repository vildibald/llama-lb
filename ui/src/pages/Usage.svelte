<script lang="ts">
  // The same as the page for holders of an API key, but over all keys of the user.
  import UsageReport from "../components/UsageReport.svelte";

  let {
    params,
    remember,
  }: { params: URLSearchParams; remember: (values: object) => void } = $props();
</script>

<UsageReport
  path="my/usage/"
  {params}
  {remember}
  refused="You may not use this model."
/>
