<script lang="ts" module>
  export interface Tools {
    /** Loads the list again. */
    reload: () => Promise<void>;
    /** Shows a message above the list. */
    say: (kind: "info" | "warning" | "error", text: string) => void;
  }

  export interface Entry {
    enabled?: boolean;
    origin?: import("../lib/types.ts").Origin | undefined;
  }
</script>

<script lang="ts" generics="Item extends Entry, Data">
  // A page that lists config entries of one kind and changes them in place.
  import { onMount, type Snippet } from "svelte";

  import { api, explain, explainAll } from "../lib/api.ts";
  import type { Field } from "../lib/fields.ts";
  import { pageSignal } from "../lib/page.ts";
  import type { List } from "../lib/types.ts";
  import DiffDialog from "./DiffDialog.svelte";
  import Form from "./Form.svelte";
  import Message from "./Message.svelte";
  import Source from "./Source.svelte";

  type Answer = { id: string; key?: string; username?: string };

  interface Props {
    /** Of the API. */
    path: string;
    /** The field with the id. */
    idField?: keyof Item & string;
    /** What one entry is called. */
    noun: string;
    /** Of the entries in the comparison with the YAML file. */
    kind?: string;
    /** The entries are never in the YAML file, so leave out everything about it. */
    ownOnly?: boolean;
    /** What to call an entry, if not by its id. */
    label?: (item: Item) => string;
    /** Whatever else the page needs, passed on as `data`. */
    load?: (signal: AbortSignal) => Promise<Data>;
    titles: string[];
    /** The cells of a row; the first one is its heading. */
    cells: Snippet<[Item, Data]>;
    /** For the form; `item` is unset for a new entry. */
    fields: (data: Data, item: Item | undefined) => Field[];
    /** More buttons. */
    actions?: (item: Item, data: Data, tools: Tools) => [string, () => void][];
    /** The question before an entry is deleted. */
    removal?: (name: string) => string;
    /** What to show after an entry was created, instead of a message. */
    created?: Snippet<[Answer]>;
    createdText?: (answer: Answer) => string;
    /** What to show below the list. */
    more?: Snippet<[Data, Tools]>;
  }

  let {
    path,
    idField = "id" as keyof Item & string,
    noun,
    kind,
    ownOnly = false,
    label,
    load,
    titles,
    cells,
    fields,
    actions,
    removal,
    created,
    createdText,
    more,
  }: Props = $props();

  type Note =
    | { kind: "info" | "warning" | "error"; text: string }
    | { kind: "created"; answer: Answer };

  const signal = pageSignal();
  let list = $state.raw<List<Item> | null>(null);
  let data = $state.raw<Data>(undefined as Data);
  let note = $state.raw<Note | null>(null);
  /** The id of the entry whose form is open; empty for a new one. */
  let open = $state<string | null>(null);
  /** Whether the form has just opened and gets the focus. */
  let opened = false;
  let diff = $state.raw<{ id: string } | null>(null);
  let failure = $state("");

  const idOf = (item: Item) => String(item[idField]);
  const nameOf = (item: Item) => label?.(item) ?? idOf(item);
  const nameById = (id: string) => {
    const item = list?.items.find((item) => idOf(item) === id);
    return item ? nameOf(item) : id;
  };
  const url = (id: string, rest = "") =>
    `${path}/${encodeURIComponent(id)}${rest}`;

  async function reload() {
    const [items, extra] = await Promise.all([
      api<List<Item>>(path, { signal }),
      load?.(signal) as Promise<Data>,
    ]);
    data = extra;
    list = items;
  }

  const tools: Tools = {
    reload,
    say: (kind, text) => (note = { kind, text }),
  };

  /** For buttons outside of a form. */
  async function act(action: () => Promise<unknown>, done?: string) {
    try {
      await action();
      await reload();
      if (done) tools.say("info", done);
    } catch (error) {
      if (!signal.aborted) tools.say("error", explainAll(error));
    }
  }

  function edit(id: string) {
    opened = open !== id;
    open = open === id ? null : id;
  }

  const close = () => (open = null);

  /** Only when it opens: not again after the list is loaded again. */
  function takeFocus(): boolean {
    const focus = opened;
    opened = false;
    return focus;
  }

  async function create(values: Record<string, unknown>) {
    const answer = await api<Answer>(path, { method: "POST", body: values });
    open = null;
    await reload();
    note = created
      ? { kind: "created", answer }
      : {
          kind: "info",
          text: createdText?.(answer) ?? `${nameById(answer.id)} was created.`,
        };
  }

  async function change(item: Item, values: Record<string, unknown>) {
    if (Object.keys(values).length) {
      await api(url(idOf(item)), { method: "PATCH", body: values });
    }
    open = null;
    await reload();
    tools.say("info", `${nameById(idOf(item))} was saved.`);
  }

  async function resetField(id: string, field: string) {
    await api(url(id, `/reset?field=${field}`), { method: "POST" });
    await reload();
  }

  function remove(item: Item) {
    const id = idOf(item);
    const name = nameOf(item);
    const question = item.origin?.in_yaml
      ? `Delete ${name}? You can bring it back later, because it is in the YAML file.`
      : (removal?.(name) ?? `Delete ${name} for good?`);
    if (confirm(question)) {
      void act(
        () => api(url(id), { method: "DELETE" }),
        `${name} was deleted.`,
      );
    }
  }

  const reset = (id: string) =>
    act(
      () => api(url(id, "/reset"), { method: "POST" }),
      `${nameById(id)} is as in the YAML file again.`,
    );

  onMount(() => {
    reload().catch((error: unknown) => {
      if (!signal.aborted) failure = explain(error);
    });
  });
</script>

<div aria-live="polite">
  {#if note?.kind === "created"}
    {@render created?.(note.answer)}
  {:else if note}
    <Message kind={note.kind} text={note.text} />
  {/if}
</div>

{#if failure}
  <Message kind="error" text={failure} />
{:else if !list}
  <p class="muted">Loading…</p>
{:else}
  <div class="stack">
    {#if open === ""}
      <section class="card">
        <h2>New {noun}</h2>
        <Form
          fields={fields(data, undefined).filter((field) => !field.editOnly)}
          submit="Create"
          cancel={close}
          save={create}
          focus={takeFocus()}
        />
      </section>
    {:else}
      <div>
        <button type="button" class="primary" onclick={() => edit("")}>
          New {noun}
        </button>
      </div>
    {/if}
    <section class="card">
      {#if list.items.length}
        <div class="scroll tall">
          <table>
            <thead>
              <tr>
                {#each [...titles, ...(ownOnly ? [] : ["Source"]), ""] as title, i (i)}
                  <th scope="col">{title}</th>
                {/each}
              </tr>
            </thead>
            <tbody>
              {#each list.items as item (idOf(item))}
                {const id = $derived(idOf(item))}
                {const origin = $derived(item.origin)}
                <tr data-id={id}>
                  {@render cells(item, data)}
                  {#if !ownOnly}<td><Source {origin} /></td>{/if}
                  <td class="actions">
                    <button
                      type="button"
                      aria-label="Edit {nameOf(item)}"
                      aria-expanded={open === id}
                      onclick={() => edit(id)}
                    >
                      Edit
                    </button>
                    {#each actions?.(item, data, tools) ?? [] as [text, action] (text)}
                      <button
                        type="button"
                        aria-label="{text} {nameOf(item)}"
                        onclick={action}
                      >
                        {text}
                      </button>
                    {/each}
                    {#if item.enabled !== undefined}
                      {const text = $derived(
                        item.enabled ? "Disable" : "Enable",
                      )}
                      <button
                        type="button"
                        aria-label="{text} {nameOf(item)}"
                        onclick={() =>
                          act(() =>
                            api(url(id), {
                              method: "PATCH",
                              body: { enabled: !item.enabled },
                            }),
                          )}
                      >
                        {text}
                      </button>
                    {/if}
                    {#if !ownOnly && (!origin?.in_yaml || origin.overridden.length > 0)}
                      <button
                        type="button"
                        aria-label="Diff {nameOf(item)}"
                        onclick={() => (diff = { id })}
                      >
                        Diff
                      </button>
                    {/if}
                    {#if origin?.in_yaml && origin.overridden.length > 0}
                      <button
                        type="button"
                        aria-label="Reset to YAML {nameOf(item)}"
                        onclick={() => reset(id)}
                      >
                        Reset to YAML
                      </button>
                    {/if}
                    <button
                      type="button"
                      aria-label="Delete {nameOf(item)}"
                      onclick={() => remove(item)}
                    >
                      Delete
                    </button>
                  </td>
                </tr>
                {#if open === id}
                  <tr class="editing">
                    <td colspan={titles.length + (ownOnly ? 1 : 2)}>
                      <!-- Loading the list again starts the form anew. -->
                      {#key list}
                        <Form
                          item={item as Record<string, unknown> & Item}
                          fields={fields(data, item).filter(
                            (field) => !field.createOnly,
                          )}
                          cancel={close}
                          save={(values) => change(item, values)}
                          reset={(field) => resetField(id, field)}
                          focus={takeFocus()}
                        />
                      {/key}
                    </td>
                  </tr>
                {/if}
              {/each}
            </tbody>
          </table>
        </div>
      {:else}
        <p class="empty">There is no {noun} yet.</p>
      {/if}
    </section>
    {#if list.deleted?.length}
      <section class="card">
        <h2>Deleted, but still in the YAML file</h2>
        <ul class="plain">
          {#each list.deleted as id (id)}
            <li>
              {id}
              <button
                type="button"
                aria-label="Bring back {id}"
                onclick={() => reset(id)}
              >
                Bring back
              </button>
              <button
                type="button"
                aria-label="Diff {id}"
                onclick={() => (diff = { id })}
              >
                Diff
              </button>
            </li>
          {/each}
        </ul>
      </section>
    {/if}
    {@render more?.(data, tools)}
  </div>
{/if}

{#if diff}
  <DiffDialog {kind} id={diff.id} onclose={() => (diff = null)} />
{/if}
