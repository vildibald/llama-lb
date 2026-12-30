import { api } from "../api.js";
import { duration } from "../dom.js";
import { entries } from "../entries.js";

export function openrouter(main, context) {
  return entries(main, context, {
    path: "openrouter",
    kind: "openrouter_account",
    id: "id",
    noun: "OpenRouter account",
    load: async (signal) => ({ settings: (await api("settings", { signal })).openrouter }),
    columns: [
      { title: "Account", cell: (a, { settings }) => (settings.default_account === a.id ? `${a.id} (default)` : a.id) },
      { title: "Key", cell: (a) => a.api_key ?? "none" },
      { title: "Default model", cell: (a) => a.default_model },
    ],
    fields: () => [
      { name: "id", label: "Id", type: "text", required: true, createOnly: true, hint: "A short name. It cannot be changed later." },
      { name: "api_key", label: "OpenRouter key", type: "secret" },
      { name: "default_model", label: "Default model", type: "text", required: true, placeholder: "vendor/model", hint: "Used unless an API key names another one." },
    ],
    actions: ({ id }, { say }) => [["Test", async () => {
      say("info", `Asking OpenRouter with ${id}…`);
      try {
        const result = await api(`openrouter/${encodeURIComponent(id)}/test`, { method: "POST" });
        if (result.ok) say("info", `${id} works: ${result.model} answered in ${duration(result.duration_ms)}.`);
        else say("error", `${id} does not work: ${result.message}`);
      } catch (error) {
        say("error", error.message);
      }
    }]],
  });
}
