<script lang="ts">
  // The commands without a key: the downloaded script uses the first working key it finds in the
  // local configuration. To set up with a specific key, create a new key and use its command.
  import { installCommands, serverOrigin } from "../lib/install.ts";
  import CommandRow from "./CommandRow.svelte";
  import PlainHttpWarning from "./PlainHttpWarning.svelte";

  const commands = installCommands(
    serverOrigin(location.origin, location.pathname),
  );
</script>

<section class="card">
  <h2>Set up opencode or omp on another machine</h2>
  <PlainHttpWarning />
  <p>
    Run one of these on a machine that already has a llama-lb key in its
    opencode or omp configuration. It uses the first working key it finds there
    and writes the llama-lb provider into the tool's configuration.
  </p>
  <div class="stack">
    {#each commands as { tool, command } (tool)}
      <CommandRow {command} label="Install {tool} with a local key" />
    {/each}
  </div>
</section>
