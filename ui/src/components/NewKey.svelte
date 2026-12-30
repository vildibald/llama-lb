<script lang="ts">
  // The only time the key can be seen.
  import { installCommands, serverOrigin } from "../lib/install.ts";
  import CommandRow from "./CommandRow.svelte";
  import PlainHttpWarning from "./PlainHttpWarning.svelte";

  let { id, secret }: { id: string; secret: string } = $props();

  const commands = $derived(
    installCommands(serverOrigin(location.origin, location.pathname), secret),
  );
</script>

<div class="message warning" id="new-key">
  <p>
    {id} was created. Copy the key now: it is not stored and will not be shown again.
  </p>
  {#key secret}
    <CommandRow command={secret} label="The new API key" primary />
    <PlainHttpWarning />
    <p>
      Or set up a tool with one command. It installs the tool and writes this
      key into its configuration:
    </p>
    {#each commands as { tool, command } (tool)}
      <CommandRow {command} label="Install {tool} with the new key" />
    {/each}
  {/key}
</div>
