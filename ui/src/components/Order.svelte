<script lang="ts">
  // A list that is sorted by dragging, or with buttons.
  import { tick } from "svelte";

  interface Props {
    id: string;
    labelledby: string;
    describedby: string;
    value: string[];
    options: string[];
    empty: string;
  }

  let {
    id,
    labelledby,
    describedby,
    value = $bindable(),
    options,
    empty,
  }: Props = $props();

  let dragged: number | null = null;
  let list: HTMLOListElement;
  const rest = $derived(options.filter((name) => !value.includes(name)));

  function move(from: number, to: number) {
    if (to < 0 || to >= value.length || from === to) return;
    const next = [...value];
    next.splice(to, 0, ...next.splice(from, 1));
    value = next;
  }

  /** Keeps the focus on the button of the entry that moved. */
  async function step(from: number, to: number, button: number) {
    const name = value[from]!;
    move(from, to);
    await tick();
    list
      .querySelector(`[data-name="${CSS.escape(name)}"]`)
      ?.querySelectorAll("button")
      [button]?.focus();
  }

  function add(select: HTMLSelectElement) {
    value = [...value, select.value];
    select.value = "";
  }
</script>

<div
  {id}
  role="group"
  aria-labelledby={labelledby}
  aria-describedby={describedby}
>
  <ol class="order" bind:this={list}>
    {#each value as name, i (name)}
      <li
        draggable="true"
        data-name={name}
        ondragstart={(event) => {
          dragged = i;
          if (!event.dataTransfer) return;
          event.dataTransfer.effectAllowed = "move";
          event.dataTransfer.setData("text/plain", name);
        }}
        ondragover={(event) => dragged !== null && event.preventDefault()}
        ondrop={(event) => {
          event.preventDefault();
          if (dragged !== null) move(dragged, i);
          dragged = null;
        }}
        ondragend={() => (dragged = null)}
      >
        <span class="grip" aria-hidden="true">⠿</span>
        <span class="grow">{name}</span>
        <button
          type="button"
          aria-label="Move {name} up"
          disabled={i === 0}
          onclick={() => step(i, i - 1, 0)}
        >
          ↑
        </button>
        <button
          type="button"
          aria-label="Move {name} down"
          disabled={i === value.length - 1}
          onclick={() => step(i, i + 1, 1)}
        >
          ↓
        </button>
        <button
          type="button"
          aria-label="Remove {name}"
          onclick={() => (value = value.filter((other) => other !== name))}
        >
          ✕
        </button>
      </li>
    {/each}
  </ol>
  {#if !value.length}<p class="muted">{empty}</p>{/if}
  {#if rest.length}
    <select
      aria-label="Add to the list"
      onchange={(event) => add(event.currentTarget)}
    >
      <option value="">Add…</option>
      {#each rest as name (name)}
        <option value={name}>{name}</option>
      {/each}
    </select>
  {/if}
</div>
