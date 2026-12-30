import { api } from "../api.js";
import { h, status } from "../dom.js";
import { entries } from "../entries.js";
import { MODALITIES } from "../forms.js";

/** From the least to the most effort, as in `src/proxy/effort.rs`. */
const EFFORTS = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

export function models(main, context) {
  return entries(main, context, {
    path: "models",
    kind: "model",
    id: "name",
    noun: "model",
    load: async (signal) => {
      const [all, backends, settings] = await Promise.all([api("models", { signal }), api("backends", { signal }), api("settings", { signal })]);
      return { names: all.items.map((model) => model.name), backends: backends.items, main: settings.clients.main_model };
    },
    columns: [
      { title: "Model", cell: (m, { main }) => (m.name === main
        ? [m.name, " ", h("span", { class: "badge changed", title: "The default model in new setups of opencode and omp" }, "Main")]
        : m.name) },
      { title: "Aliases", cell: (m) => m.aliases.join(", ") || "–" },
      { title: "Falls back to", cell: (m) => m.fallback_order.join(" → ") || "any other model" },
      { title: "Backends", cell: (m, { backends }) => backends.filter((b) => b.model === m.name).map((b) => b.id).join(", ") || "none" },
      { title: "State", cell: (m) => (m.enabled ? status("good", "Enabled") : status("neutral", "Disabled")) },
    ],
    actions: ({ name }, { say, reload }, { main }) => [[name === main ? "Unset main" : "Make main", async () => {
      try {
        await api("settings", { method: "PATCH", body: { clients: { main_model: name === main ? null : name } } });
        await reload();
        say("info", name === main
          ? "There is no main model now. Setups of opencode and omp use the first model the key may use."
          : `${name} is the main model now. Setups of opencode and omp make it the default.`);
      } catch (error) {
        say("error", [error.message, ...(error.problems ?? [])].join(" · "));
      }
    }]],
    fields: ({ names }, item) => [
      { name: "name", label: "Name", type: "text", required: true, createOnly: true, hint: "What clients ask for. It cannot be changed later." },
      { name: "aliases", label: "Aliases", type: "list", initial: [], placeholder: "default, gpt-4o", hint: "Other names for this model, separated by commas." },
      {
        name: "fallback_order", label: "Fall back to", type: "order", initial: [],
        options: names.filter((name) => name !== item?.name),
        empty: "Any other model, the one with the most free slots first.",
        hint: "Tried in this order when all slots of this model are in use. Drag to sort, or use the arrows.",
      },
      { name: "input", label: "Input", type: "several", options: MODALITIES, hint: "What requests may contain, for backends without a setting of their own. Nothing checked: the preset of each backend's engine." },
      { name: "output", label: "Output", type: "several", options: MODALITIES, hint: "What answers may contain, for backends without a setting of their own. Nothing checked: the preset of each backend's engine." },
      { name: "context_window", label: "Context window", type: "number", min: 1, required: false, hint: "For client setup scripts. Empty: the client's default." },
      { name: "max_output_tokens", label: "Maximum output", type: "number", min: 1, required: false, hint: "For client setup scripts. Empty: the client's default." },
      { name: "reasoning_efforts", label: "Reasoning efforts", type: "several", initial: [], options: EFFORTS, hint: "For client setup scripts. Empty: reasoning is left to the client." },
      { name: "default_reasoning_effort", label: "Default reasoning effort", type: "select", dependsOn: "reasoning_efforts", hint: "One of the checked efforts above, used by client setup scripts. Without one, the least-effort checked one is used." },
      { name: "enabled", label: "Enabled", type: "check", text: "Offered to clients", initial: true },
    ],
  });
}
