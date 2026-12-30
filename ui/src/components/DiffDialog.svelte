<script lang="ts">
  // What the database changes compared with the YAML file: all of it, or only one entry.
  import { onMount } from "svelte";

  import { api, explain } from "../lib/api.ts";
  import type { DiffEntry } from "../lib/types.ts";
  import Message from "./Message.svelte";

  interface Props {
    kind?: string | undefined;
    id?: string | undefined;
    onclose: () => void;
  }

  let { kind, id, onclose }: Props = $props();

  const KINDS: Record<string, string> = {
    model: "Model",
    backend: "Backend",
    openrouter_account: "OpenRouter account",
    mcp_server: "MCP server",
    api_key: "API key",
    settings: "Settings",
  };
  const STATUS = {
    changed: "changed",
    added: "only in the database",
    deleted: "deleted",
  };

  let dialog: HTMLDialogElement;
  let shown = $state.raw<DiffEntry[] | null>(null);
  let problem = $state("");

  const text = (value: unknown) =>
    value === null
      ? "–"
      : typeof value === "string"
        ? value
        : JSON.stringify(value);

  onMount(() => {
    dialog.showModal();
    api<{ entries: DiffEntry[] }>("config/diff").then(
      ({ entries }) => {
        shown = entries.filter(
          (entry) => !kind || (entry.kind === kind && entry.id === id),
        );
      },
      (error: unknown) => (problem = explain(error)),
    );
  });
</script>

<dialog
  class="diff"
  aria-label="Compared with the YAML file"
  bind:this={dialog}
  {onclose}
>
  <div class="row">
    <h2>
      {id ? `${id} compared with the YAML file` : "Compared with the YAML file"}
    </h2>
    <button type="button" onclick={() => dialog.close()}>Close</button>
  </div>
  <div class="stack">
    {#if problem}
      <Message kind="error" text={problem} />
    {:else if !shown}
      <p class="muted">Loading…</p>
    {:else}
      {#each shown as entry (`${entry.kind} ${entry.id}`)}
        <section>
          <h3>
            {KINDS[entry.kind]}
            {entry.id} <span class="badge">{STATUS[entry.status]}</span>
          </h3>
          <div class="scroll">
            <table>
              <thead>
                <tr>
                  <th scope="col">Field</th>
                  <th scope="col">YAML file</th>
                  <th scope="col">In use</th>
                </tr>
              </thead>
              <tbody>
                {#each entry.fields as { field, yaml, current } (field)}
                  <tr>
                    <th scope="row">{field}</th>
                    <td>{entry.status === "added" ? "–" : text(yaml)}</td>
                    <td>
                      {entry.status === "deleted" ? "–" : text(current)}
                      <!-- Both are masked, so they can look the same. -->
                      {#if field === "api_key" && entry.status === "changed"}
                        <span class="muted">(different key)</span>
                      {/if}
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        </section>
      {:else}
        <p class="empty">
          {id
            ? "The values are the same as in the YAML file."
            : "The database changes nothing."}
        </p>
      {/each}
    {/if}
  </div>
</dialog>
