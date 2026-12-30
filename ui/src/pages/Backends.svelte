<script lang="ts">
  import { onMount } from "svelte";

  import BackendState from "../components/BackendState.svelte";
  import Entries, { type Tools } from "../components/Entries.svelte";
  import Status from "../components/Status.svelte";
  import { api, explain } from "../lib/api.ts";
  import { MODALITIES, type Field, type Option } from "../lib/fields.ts";
  import { NONE, time } from "../lib/format.ts";
  import { onOverview } from "../lib/live.ts";
  import type {
    Backend,
    BackendEvent,
    List,
    Model,
    Overview,
  } from "../lib/types.ts";

  const ENGINES: Option[] = [
    ["generic", "Other"],
    ["basalt", "basalt"],
    ["radiance", "radiance"],
    ["strata", "strata"],
    ["qengine", "QEngine"],
    ["comfyui", "ComfyUI"],
    ["wan2gp", "WanGP"],
    ["llamacpp", "llama.cpp"],
    ["vllm", "vLLM"],
    ["sglang", "SGLang"],
  ];

  interface Data {
    models: string[];
    events: BackendEvent[];
  }

  let overview = $state.raw<Overview | null>(null);
  onMount(() => onOverview((latest) => (overview = latest)));

  async function load(signal: AbortSignal): Promise<Data> {
    const [models, events] = await Promise.all([
      api<List<Model>>("models", { signal }),
      api<List<BackendEvent>>("backend-events?limit=50", { signal }),
    ]);
    return {
      models: models.items.map((model) => model.name),
      events: events.items,
    };
  }

  function actions(
    { id }: Backend,
    _: Data,
    { say, reload }: Tools,
  ): [string, () => void][] {
    const check = async () => {
      try {
        const health = await api<{ state: string; last_error?: string }>(
          `backends/${encodeURIComponent(id)}/check`,
          { method: "POST" },
        );
        await reload();
        if (health.state === "up") say("info", `${id} is up.`);
        else say("error", `${id} is down: ${health.last_error}`);
      } catch (error) {
        say("error", explain(error));
      }
    };
    return [["Check now", () => void check()]];
  }

  const fields = ({ models }: Data, item: Backend | undefined): Field[] => [
    {
      name: "id",
      label: "Id",
      type: "text",
      required: true,
      createOnly: true,
      hint: "A short name. It cannot be changed later.",
    },
    {
      name: "model",
      label: "Model",
      type: "select",
      options: [
        ...(item ? [] : [["", "Choose…"] as Option]),
        ...models.map((m): Option => [m, m]),
      ],
    },
    {
      name: "base_url",
      label: "Address",
      type: "text",
      required: true,
      placeholder: "http://192.168.1.10:8080",
    },
    {
      name: "slots",
      label: "Slots",
      type: "number",
      min: 1,
      initial: 1,
      hint: "How many requests it handles at the same time.",
    },
    {
      name: "engine",
      label: "Engine",
      type: "select",
      options: ENGINES,
      initial: "generic",
    },
    {
      name: "api",
      label: "Formats",
      type: "several",
      options: [
        "openai",
        "anthropic",
        "responses",
        "embeddings",
        "images",
        "videos",
      ],
      initial: ["openai", "anthropic"],
      hint: "Only what the backend knows itself: with openai but without responses, llama-lb makes responses of chats. ComfyUI servers need none: their workflows decide. ComfyUI and WanGP serve ComfyUI's API by themselves.",
    },
    {
      name: "workflows",
      label: "Workflows",
      type: "objects",
      shownIf: { name: "engine", value: "comfyui", otherwise: {} },
      options: [
        ["generations", "Pictures"],
        ["edits", "Edited pictures"],
        ["videos", "Videos"],
      ],
      placeholder: "JSON of “Export (API)”",
      hint: "To answer image and video requests of other clients. Placeholders such as {{prompt}}, {{seed}} or {{num_inference_steps=20}} take the fields of a request, see docs/media.md.",
    },
    {
      name: "input",
      label: "Input",
      type: "several",
      options: MODALITIES,
      hint: "What requests may contain. Nothing checked: what the model says, or else the preset of the engine, text and image.",
    },
    {
      name: "output",
      label: "Output",
      type: "several",
      options: MODALITIES,
      hint: "What answers may contain. Nothing checked: what the model says, or else the preset of the engine. ComfyUI without workflows makes image and video, the others what their formats say. Video models of Radiance and WanGP make images too, as frames.",
    },
    {
      name: "upstream_model",
      label: "Model name on the backend",
      type: "text",
      hint: "Only if it differs from the model's name here.",
    },
    { name: "api_key", label: "Key of the backend", type: "secret" },
    {
      name: "health_path",
      label: "Path of the health check",
      type: "text",
      initial: "/health",
      required: true,
    },
    {
      name: "enabled",
      label: "Enabled",
      type: "check",
      text: "Gets requests",
      initial: true,
    },
  ];

  const takesAndMakes = (backend: Backend) =>
    `${backend.input.join(", ")} → ${[...backend.output, ...backend.api.filter((name) => name === "embeddings")].join(", ")}`;
</script>

<Entries
  path="backends"
  kind="backend"
  noun="backend"
  {load}
  titles={["Backend", "Model", "State", "Takes → makes", "Address"]}
  {actions}
  {fields}
>
  {#snippet cells(backend: Backend & { model: string })}
    {const live = $derived(
      overview?.backends.find(({ id }) => id === backend.id),
    )}
    <th scope="row">{backend.id}</th>
    <td>{backend.model}</td>
    <td>
      {#if live}
        <BackendState backend={live} now={overview!.ts} />
        <span class="muted"> {live.in_flight} / {live.slots} slots</span>
      {:else}
        {NONE}
      {/if}
    </td>
    <td>{takesAndMakes(backend)}</td>
    <td>{backend.base_url}</td>
  {/snippet}
  {#snippet more({ events }: Data)}
    <section class="card">
      <h2>Up and down history</h2>
      {#if events.length}
        <div class="scroll">
          <table>
            <thead>
              <tr>
                {#each ["Time", "Backend", "State", "Reason"] as title (title)}
                  <th scope="col">{title}</th>
                {/each}
              </tr>
            </thead>
            <tbody>
              {#each events as event, i (i)}
                <tr>
                  <td>{time(event.ts)}</td>
                  <td>{event.backend_id}</td>
                  <td>
                    <Status
                      kind={event.kind === "up" ? "good" : "critical"}
                      text={event.kind === "up" ? "Up" : "Down"}
                    />
                  </td>
                  <td>{event.detail ?? ""}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {:else}
        <p class="empty">No backend has gone down yet.</p>
      {/if}
    </section>
  {/snippet}
</Entries>
