<script lang="ts">
  // A form for an entry, or for a new one without it. Every field knows where its value comes from.
  import { untrack } from "svelte";

  import { ApiError, explain } from "../lib/api.ts";
  import {
    parseObject,
    placeProblems,
    read,
    start,
    type Field,
    type Raw,
    type Secret,
    type Several,
  } from "../lib/fields.ts";
  import type { Origin } from "../lib/types.ts";
  import Message from "./Message.svelte";
  import Order from "./Order.svelte";

  type Values = Record<string, unknown>;

  interface Props {
    fields: Field[];
    /** Its values; without it, the form is for a new entry. */
    item?: (Values & { origin?: Origin | undefined }) | undefined;
    submit?: string;
    /** Gets the values that were changed; for a new entry, all that were filled in. */
    save: (values: Values) => Promise<void>;
    cancel?: (() => void) | undefined;
    /** Brings back the value of the file. */
    reset?: ((field: string) => Promise<void>) | undefined;
    /** Whether the first input gets the focus. */
    focus?: boolean;
  }

  let {
    fields,
    item,
    submit = "Save",
    save,
    cancel,
    reset,
    focus = false,
  }: Props = $props();

  const uid = $props.id();
  // The values of the entry only count when the form opens.
  const raw = $state<Record<string, Raw>>(
    untrack(() =>
      Object.fromEntries(
        fields.map((field) => [
          field.name,
          start(field, item ? item[field.name] : field.initial),
        ]),
      ),
    ),
  );

  /** What would be sent, where JSON that does not parse counts as itself. */
  function current(field: Field): unknown {
    const condition = field.shownIf;
    if (condition && !isShown(field)) return condition.otherwise;
    try {
      return read(field, raw[field.name]!);
    } catch {
      return raw[field.name];
    }
  }

  function isShown(field: Field): boolean {
    const condition = field.shownIf;
    return !condition || raw[condition.name] === condition.value;
  }

  const before = untrack(
    () =>
      new Map(
        fields.map((field) => [field.name, JSON.stringify(current(field))]),
      ),
  );

  let problems = $state<Record<string, string>>({});
  let general = $state<string[]>([]);
  let busy = $state(false);
  let form: HTMLFormElement;

  function values(): Values {
    const sent: Values = {};
    for (const field of fields) {
      const value = current(field);
      if (value === undefined) continue;
      if (
        item ? JSON.stringify(value) !== before.get(field.name) : value !== null
      ) {
        sent[field.name] = value;
      }
    }
    return sent;
  }

  async function run(action: () => Promise<void>) {
    problems = {};
    general = [];
    busy = true;
    try {
      await action();
    } catch (error) {
      const found =
        error instanceof ApiError && error.problems.length
          ? error.problems
          : [explain(error)];
      const id = item?.["id"] ?? item?.["name"] ?? values()["id"];
      const placed = placeProblems(
        found,
        fields.map((field) => field.name),
        id as string | undefined,
      );
      problems = placed.fields;
      general = placed.rest;
      requestAnimationFrame(() =>
        form
          ?.querySelector(".problem:not(:empty)")
          ?.scrollIntoView({ block: "nearest" }),
      );
    }
    busy = false;
  }

  /** The browser shows that an object is wrong, and does not send the form. */
  function checkObject(input: HTMLTextAreaElement) {
    try {
      parseObject(input.value);
      input.setCustomValidity("");
    } catch (error) {
      input.setCustomValidity(explain(error));
    }
  }

  /** The values a list may offer: those checked in the field it depends on. */
  function choices(name: string): string[] {
    const source = fields.find((field) => field.name === name)!;
    return read(source, raw[name]!) as string[];
  }

  $effect(() => {
    for (const field of fields) {
      if (field.type !== "select" || !field.dependsOn) continue;
      const chosen = raw[field.name] as string;
      if (chosen && !choices(field.dependsOn).includes(chosen)) {
        raw[field.name] = "";
      }
    }
  });

  $effect(() => {
    if (focus) {
      untrack(() => form)
        .querySelector<HTMLElement>("input:not([type=checkbox]), select")
        ?.focus();
    }
  });
</script>

<form
  class="fields"
  bind:this={form}
  onsubmit={(event) => {
    event.preventDefault();
    void run(() => save(values()));
  }}
>
  {#each fields.filter(isShown) as field (field.name)}
    {const id = $derived(`${uid}-${field.name}`)}
    {const problemId = $derived(`${id}-problem`)}
    {const isGroup = $derived(
      field.type === "several" ||
        field.type === "objects" ||
        field.type === "order",
    )}
    <div class="field">
      <div class="row">
        {#if isGroup}
          <span class="label" id="{id}-label">{field.label}</span>
        {:else if field.type === "check"}
          <span class="label">{field.label}</span>
        {:else}
          <label for={id}>{field.label}</label>
        {/if}
        {#if item?.origin?.in_yaml && item.origin.overridden.includes(field.name)}
          <span>
            <span class="badge changed">changed</span>
            <button
              type="button"
              class="link"
              disabled={busy}
              onclick={() => run(() => reset!(field.name))}
            >
              Reset to YAML
            </button>
          </span>
        {/if}
      </div>

      {#if field.type === "text"}
        <input
          {id}
          value={raw[field.name] as string}
          oninput={(event) => (raw[field.name] = event.currentTarget.value)}
          required={field.required}
          placeholder={field.placeholder}
          autocomplete="off"
          spellcheck="false"
          aria-describedby={problemId}
        />
      {:else if field.type === "number"}
        <input
          {id}
          type="number"
          min={field.min ?? 0}
          step="1"
          required={field.required ?? true}
          value={raw[field.name] as string}
          oninput={(event) => (raw[field.name] = event.currentTarget.value)}
          aria-describedby={problemId}
        />
      {:else if field.type === "datetime"}
        <input
          {id}
          type="datetime-local"
          required={field.required}
          value={raw[field.name] as string}
          oninput={(event) => (raw[field.name] = event.currentTarget.value)}
          aria-describedby={problemId}
        />
      {:else if field.type === "secret"}
        {const secret = $derived(raw[field.name] as Secret)}
        {const masked = $derived(item?.[field.name] as string | undefined)}
        <div>
          <input
            {id}
            type="password"
            autocomplete="new-password"
            required={field.required}
            minlength={field.minlength}
            placeholder={masked ? `${masked}, leave empty to keep it` : ""}
            bind:value={secret.text}
            aria-describedby={problemId}
          />
          {#if masked}
            <label class="check">
              <input type="checkbox" bind:checked={secret.remove} />
              Remove the stored key
            </label>
          {/if}
        </div>
      {:else if field.type === "check"}
        <label class="check">
          <input
            {id}
            type="checkbox"
            checked={raw[field.name] as boolean}
            onchange={(event) =>
              (raw[field.name] = event.currentTarget.checked)}
            aria-describedby={problemId}
          />
          {field.text}
        </label>
      {:else if field.type === "list"}
        <input
          {id}
          value={raw[field.name] as string}
          oninput={(event) => (raw[field.name] = event.currentTarget.value)}
          placeholder={field.placeholder}
          autocomplete="off"
          spellcheck="false"
          aria-describedby={problemId}
        />
      {:else if field.type === "select"}
        {const value = $derived(raw[field.name] as string)}
        {const options = $derived(
          field.dependsOn
            ? [
                ["", "Least-effort checked"],
                ...choices(field.dependsOn).map((option) => [option, option]),
              ]
            : (field.options ?? []).some(([option]) => option === value)
              ? field.options!
              : [...(field.options ?? []), [value, value]],
        )}
        <select
          {id}
          {value}
          onchange={(event) => (raw[field.name] = event.currentTarget.value)}
          aria-describedby={problemId}
        >
          {#each options as [option, text] (option)}
            <option value={option} selected={option === value}>{text}</option>
          {/each}
        </select>
      {:else if field.type === "several"}
        {const several = $derived(raw[field.name] as Several)}
        <div
          {id}
          role="group"
          class="checks"
          aria-labelledby="{id}-label"
          aria-describedby={problemId}
        >
          {#if field.any}
            <label class="check">
              <input type="checkbox" bind:checked={several.any} />
              {field.any}
            </label>
          {/if}
          {#each field.options as option (option)}
            <label class="check">
              <input
                type="checkbox"
                checked={several.chosen.includes(option)}
                disabled={several.any}
                onchange={(event) =>
                  (several.chosen = event.currentTarget.checked
                    ? [...several.chosen, option]
                    : several.chosen.filter((other) => other !== option))}
              />
              {option}
            </label>
          {/each}
        </div>
      {:else if field.type === "objects"}
        {const texts = $derived(raw[field.name] as Record<string, string>)}
        <div
          {id}
          role="group"
          class="objects"
          aria-labelledby="{id}-label"
          aria-describedby={problemId}
        >
          {#each field.options as [option, label] (option)}
            <label>
              {label}
              <textarea
                rows="4"
                spellcheck="false"
                placeholder={field.placeholder}
                value={texts[option]}
                oninput={(event) => {
                  texts[option] = event.currentTarget.value;
                  checkObject(event.currentTarget);
                }}></textarea>
            </label>
          {/each}
        </div>
      {:else}
        <Order
          {id}
          labelledby="{id}-label"
          describedby={problemId}
          options={field.options}
          empty={field.empty}
          bind:value={
            () => raw[field.name] as string[],
            (value) => (raw[field.name] = value)
          }
        />
      {/if}

      {#if field.hint}<div class="hint">{field.hint}</div>{/if}
      <div class="problem" id={problemId} role="alert">
        {problems[field.name]}
      </div>
    </div>
  {/each}
  <div>
    {#each general as text (text)}
      <Message kind="error" {text} />
    {/each}
  </div>
  <div class="buttons">
    <button class="primary" disabled={busy}>{submit}</button>
    {#if cancel}
      <button type="button" disabled={busy} onclick={cancel}>Cancel</button>
    {/if}
  </div>
</form>
