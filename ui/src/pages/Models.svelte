<script lang="ts">
  import EntryName from "../components/EntryName.svelte";
  import Entries, { type Tools } from "../components/Entries.svelte";
  import Status from "../components/Status.svelte";
  import { api, explainAll } from "../lib/api.ts";
  import { MODALITIES, type Field } from "../lib/fields.ts";
  import { nameOf } from "../lib/names.ts";
  import type { Backend, List, Model, Settings } from "../lib/types.ts";

  /** From the least to the most effort, as in `src/proxy/effort.rs`. */
  const EFFORTS = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

  interface Data {
    names: string[];
    backends: Backend[];
    main: unknown;
  }

  async function load(signal: AbortSignal): Promise<Data> {
    const [all, backends, settings] = await Promise.all([
      api<List<Model>>("models", { signal }),
      api<List<Backend>>("backends", { signal }),
      api<Settings>("settings", { signal }),
    ]);
    return {
      names: all.items.map((model) => model.name),
      backends: backends.items,
      main: settings["clients"]?.["main_model"],
    };
  }

  function actions(
    model: Model,
    { main }: Data,
    { say, reload }: Tools,
  ): [string, () => void][] {
    const { name } = model;
    const toggle = async () => {
      try {
        await api("settings", {
          method: "PATCH",
          body: { clients: { main_model: name === main ? null : name } },
        });
        await reload();
        say(
          "info",
          name === main
            ? "There is no main model now. Setups of opencode and omp use the first model the key may use."
            : `${nameOf(model)} is the main model now. Setups of opencode and omp make it the default.`,
        );
      } catch (error) {
        say("error", explainAll(error));
      }
    };
    return [[name === main ? "Unset main" : "Make main", () => void toggle()]];
  }

  const fields = ({ names }: Data, item: Model | undefined): Field[] => [
    {
      name: "name",
      label: "Name",
      type: "text",
      required: true,
      createOnly: true,
      hint: "What clients ask for. It cannot be changed later.",
    },
    {
      name: "display_name",
      label: "Display name",
      type: "text",
      placeholder: item?.name ?? "Mistral 5 Nano",
      hint: "What people see on these pages, and in opencode and omp after their next setup. Clients cannot ask for it. Empty: the name.",
    },
    {
      name: "aliases",
      label: "Aliases",
      type: "list",
      initial: [],
      placeholder: "default, gpt-4o",
      hint: "Other names for this model, separated by commas.",
    },
    {
      name: "fallback_order",
      label: "Fall back to",
      type: "order",
      initial: [],
      options: names.filter((name) => name !== item?.name),
      empty: "Any other model, the one with the most free slots first.",
      hint: "Tried in this order when all slots of this model are in use. Drag to sort, or use the arrows.",
    },
    {
      name: "input",
      label: "Input",
      type: "several",
      options: MODALITIES,
      hint: "What requests may contain, for backends without a setting of their own. Nothing checked: the preset of each backend's engine.",
    },
    {
      name: "output",
      label: "Output",
      type: "several",
      options: MODALITIES,
      hint: "What answers may contain, for backends without a setting of their own. Nothing checked: the preset of each backend's engine.",
    },
    {
      name: "context_window",
      label: "Context window",
      type: "number",
      min: 1,
      required: false,
      hint: "For client setup scripts. Empty: the client's default.",
    },
    {
      name: "max_output_tokens",
      label: "Maximum output",
      type: "number",
      min: 1,
      required: false,
      hint: "For client setup scripts. Empty: the client's default.",
    },
    {
      name: "reasoning_efforts",
      label: "Reasoning efforts",
      type: "several",
      initial: [],
      options: EFFORTS,
      hint: "For client setup scripts. Empty: reasoning is left to the client.",
    },
    {
      name: "default_reasoning_effort",
      label: "Default reasoning effort",
      type: "select",
      dependsOn: "reasoning_efforts",
      hint: "One of the checked efforts above, used by client setup scripts. Without one, the least-effort checked one is used.",
    },
    {
      name: "enabled",
      label: "Enabled",
      type: "check",
      text: "Offered to clients",
      initial: true,
    },
  ];
</script>

<Entries
  path="models"
  kind="model"
  idField="name"
  noun="model"
  label={(model: Model) => nameOf(model)}
  {load}
  titles={["Model", "Aliases", "Falls back to", "Backends", "State"]}
  {actions}
  {fields}
>
  {#snippet cells(model: Model, { backends, main }: Data)}
    <th scope="row">
      <EntryName item={model} />
      {#if model.name === main}
        <span
          class="badge changed"
          title="The default model in new setups of opencode and omp"
        >
          Main
        </span>
      {/if}
    </th>
    <td>{model.aliases.join(", ") || "–"}</td>
    <td>{model.fallback_order.join(" → ") || "any other model"}</td>
    <td>
      {backends
        .filter((b) => b.model === model.name)
        .map(nameOf)
        .join(", ") || "none"}
    </td>
    <td>
      <Status
        kind={model.enabled ? "good" : "neutral"}
        text={model.enabled ? "Enabled" : "Disabled"}
      />
    </td>
  {/snippet}
</Entries>
