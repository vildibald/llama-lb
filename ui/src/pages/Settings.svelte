<script lang="ts">
  import { onMount } from "svelte";

  import DiffDialog from "../components/DiffDialog.svelte";
  import Form from "../components/Form.svelte";
  import Message from "../components/Message.svelte";
  import { api, explain, query } from "../lib/api.ts";
  import { pageSignal } from "../lib/page.ts";
  import { sections, type Section } from "../lib/settings.ts";
  import type { List, Model, Settings } from "../lib/types.ts";

  const signal = pageSignal();
  let values = $state.raw<Settings | null>(null);
  let shown = $state.raw<Section[]>([]);
  /** Grows to start the form of a section anew: the others keep changes that are not saved. */
  let versions = $state<Record<string, number>>({});
  let note = $state("");
  let failure = $state("");
  let comparing = $state(false);
  let viewing = $state(false);
  let config = $state("");

  async function showConfig() {
    try {
      config = JSON.stringify(
        await api("config/effective", { signal }),
        null,
        2,
      );
    } catch (error) {
      if (!signal.aborted) config = explain(error);
    }
  }

  async function renew(section: Section, text: string) {
    values = await api<Settings>("settings", { signal });
    versions[section.id] = (versions[section.id] ?? 0) + 1;
    note = text;
    if (viewing) await showConfig();
  }

  async function save(section: Section, changed: Record<string, unknown>) {
    if (!Object.keys(changed).length) return;
    await api("settings", { method: "PATCH", body: { [section.id]: changed } });
    await renew(section, `${section.title} was saved.`);
  }

  async function reset(section: Section, field: string) {
    await api(`settings/reset${query({ section: section.id, field })}`, {
      method: "POST",
    });
    await renew(section, `${section.title} was reset.`);
  }

  onMount(() => {
    Promise.all([
      api<Settings>("settings", { signal }),
      api<List<{ id: string }>>("openrouter", { signal }),
      api<List<Model>>("models", { signal }),
    ]).then(
      ([found, accounts, models]) => {
        values = found;
        shown = sections(accounts.items, models.items);
      },
      (error: unknown) => {
        if (!signal.aborted) failure = explain(error);
      },
    );
  });
</script>

<div class="buttons">
  <button type="button" onclick={() => (comparing = true)}>
    Compare with YAML
  </button>
</div>
<div class="note" aria-live="polite">
  {#if note}<Message kind="info" text={note} />{/if}
  {#if failure}<Message kind="error" text={failure} />{/if}
</div>
<div class="stack">
  {#if values}
    {#each shown as section (section.id)}
      <section class="card" aria-label={section.title}>
        <h2>{section.title}</h2>
        {#key versions[section.id]}
          <Form
            fields={section.fields}
            item={values[section.id]}
            save={(changed) => save(section, changed)}
            reset={(field) => reset(section, field)}
          />
        {/key}
      </section>
    {/each}
  {/if}
</div>
<details
  class="card"
  ontoggle={(event) => {
    viewing = event.currentTarget.open;
    if (viewing) void showConfig();
  }}
>
  <summary>Show the configuration in use, with secrets masked</summary>
  <pre class="scroll">{config}</pre>
</details>
{#if comparing}
  <DiffDialog onclose={() => (comparing = false)} />
{/if}

<style>
  .note {
    margin-top: 1rem;
  }
</style>
