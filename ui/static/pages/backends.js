import { api } from "../api.js";
import { h, status, time } from "../dom.js";
import { entries } from "../entries.js";
import { MODALITIES } from "../forms.js";
import { onOverview } from "../live.js";
import { state } from "./dashboard.js";

const ENGINES = [["generic", "Other"], ["basalt", "basalt"], ["radiance", "radiance"], ["strata", "strata"], ["qengine", "QEngine"], ["comfyui", "ComfyUI"], ["wan2gp", "WanGP"], ["llamacpp", "llama.cpp"], ["vllm", "vLLM"], ["sglang", "SGLang"]];

export function backends(main, context) {
  let overview = null;
  let content = null;

  /** Only the state and the slots change by themselves, so an open form is left alone. */
  function live() {
    for (const cell of content?.querySelectorAll("[data-live]") ?? []) {
      const backend = overview?.backends.find(({ id }) => id === cell.dataset.live);
      if (backend) cell.replaceChildren(state(backend, overview.ts), h("span", { class: "muted" }, ` ${backend.in_flight} / ${backend.slots} slots`));
    }
  }
  onOverview((latest) => {
    overview = latest;
    live();
  }, context.signal);

  return entries(main, context, {
    path: "backends",
    kind: "backend",
    id: "id",
    noun: "backend",
    load: async (signal) => {
      const [models, events] = await Promise.all([api("models", { signal }), api("backend-events?limit=50", { signal })]);
      return { models: models.items.map((model) => model.name), events: events.items };
    },
    columns: [
      { title: "Backend", cell: (b) => b.id },
      { title: "Model", cell: (b) => b.model },
      { title: "State", cell: (b) => h("span", { "data-live": b.id }, "–") },
      { title: "Takes → makes", cell: (b) => `${b.input.join(", ")} → ${[...b.output, ...b.api.filter((name) => name === "embeddings")].join(", ")}` },
      { title: "Address", cell: (b) => b.base_url },
    ],
    fields: ({ models }, item) => [
      { name: "id", label: "Id", type: "text", required: true, createOnly: true, hint: "A short name. It cannot be changed later." },
      { name: "model", label: "Model", type: "select", options: [...(item ? [] : [["", "Choose…"]]), ...models.map((m) => [m, m])] },
      { name: "base_url", label: "Address", type: "text", required: true, placeholder: "http://192.168.1.10:8080" },
      { name: "slots", label: "Slots", type: "number", min: 1, initial: 1, hint: "How many requests it handles at the same time." },
      { name: "engine", label: "Engine", type: "select", options: ENGINES, initial: "generic" },
      { name: "api", label: "Formats", type: "several", options: ["openai", "anthropic", "responses", "embeddings", "images", "videos"], initial: ["openai", "anthropic"], hint: "Only what the backend knows itself: with openai but without responses, llama-lb makes responses of chats. ComfyUI servers need none: their workflows decide. ComfyUI and WanGP serve ComfyUI's API by themselves." },
      { name: "workflows", label: "Workflows", type: "objects", shownIf: { name: "engine", value: "comfyui", otherwise: {} }, options: [["generations", "Pictures"], ["edits", "Edited pictures"], ["videos", "Videos"]], placeholder: "JSON of “Export (API)”", hint: "To answer image and video requests of other clients. Placeholders such as {{prompt}}, {{seed}} or {{num_inference_steps=20}} take the fields of a request, see docs/media.md." },
      { name: "input", label: "Input", type: "several", options: MODALITIES, hint: "What requests may contain. Nothing checked: what the model says, or else the preset of the engine, text and image." },
      { name: "output", label: "Output", type: "several", options: MODALITIES, hint: "What answers may contain. Nothing checked: what the model says, or else the preset of the engine. ComfyUI without workflows makes image and video, the others what their formats say. Video models of Radiance and WanGP make images too, as frames." },
      { name: "upstream_model", label: "Model name on the backend", type: "text", hint: "Only if it differs from the model's name here." },
      { name: "api_key", label: "Key of the backend", type: "secret" },
      { name: "health_path", label: "Path of the health check", type: "text", initial: "/health", required: true },
      { name: "enabled", label: "Enabled", type: "check", text: "Gets requests", initial: true },
    ],
    actions: ({ id }, { say, reload }) => [["Check now", async () => {
      try {
        const health = await api(`backends/${encodeURIComponent(id)}/check`, { method: "POST" });
        await reload();
        if (health.state === "up") say("info", `${id} is up.`);
        else say("error", `${id} is down: ${health.last_error}`);
      } catch (error) {
        say("error", error.message);
      }
    }]],
    more: ({ events }) => h("section", { class: "card" }, h("h2", {}, "Up and down history"), events.length
      ? h("div", { class: "scroll" }, h("table", {},
        h("thead", {}, h("tr", {}, ["Time", "Backend", "State", "Reason"].map((t) => h("th", { scope: "col" }, t)))),
        h("tbody", {}, events.map((e) => h("tr", {}, h("td", {}, time(e.ts)), h("td", {}, e.backend_id),
          h("td", {}, e.kind === "up" ? status("good", "Up") : status("critical", "Down")), h("td", {}, e.detail ?? ""))))))
      : h("p", { class: "empty" }, "No backend has gone down yet.")),
    shown: (element) => {
      content = element;
      live();
    },
  });
}
