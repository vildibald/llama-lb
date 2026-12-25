import { api } from "../api.js";
import { h, status, time } from "../dom.js";
import { entries } from "../entries.js";

/** The only time the key can be seen. */
function created({ id, key }) {
  const text = h("input", { value: key, readonly: true, "aria-label": "The new API key", onfocus: () => text.select() });
  const copy = h("button", { type: "button", class: "primary", onclick: async () => {
    text.select();
    try {
      await navigator.clipboard.writeText(key);
      copy.textContent = "Copied";
    } catch {
      copy.textContent = "Press Ctrl+C";
    }
  } }, "Copy");
  return h("div", { class: "message warning", id: "new-key" },
    h("p", {}, `${id} was created. Copy the key now: it is not stored and will not be shown again.`),
    h("div", { class: "row" }, text, copy));
}

export function keys(main, context) {
  return entries(main, context, {
    path: "keys",
    kind: "api_key",
    id: "id",
    noun: "API key",
    load: async (signal) => {
      const [models, accounts] = await Promise.all([api("models", { signal }), api("openrouter", { signal })]);
      return { models: models.items.map((m) => m.name), accounts: accounts.items.map((a) => a.id) };
    },
    columns: [
      { title: "Name", cell: (k) => k.name || k.id },
      { title: "Key", cell: (k) => (k.key_prefix ? `${k.key_prefix}…` : "–") },
      { title: "Models", cell: (k) => (k.models.includes("*") ? "all" : k.models.join(", ") || "none") },
      { title: "Last used", cell: (k) => time(k.last_used_at) },
      { title: "State", cell: (k) => (k.enabled ? status("good", "Enabled") : status("neutral", "Disabled")) },
    ],
    fields: ({ models, accounts }) => [
      { name: "name", label: "Name", type: "text", required: true, hint: "Who or what uses the key." },
      { name: "models", label: "Models", type: "several", options: models, any: "All models, also new ones", initial: ["*"] },
      { name: "max_slots", label: "Maximum slots", type: "number", min: 1, required: false, hint: "How many local slots the key may hold at once. Empty: no limit." },
      { name: "allow_model_fallback", label: "Model fallback", type: "check", text: "Another local model may answer when the requested one is busy", initial: true },
      { name: "openrouter_fallback", label: "OpenRouter fallback", type: "check", text: "OpenRouter may answer when all local slots are in use", initial: true },
      { name: "openrouter_account", label: "OpenRouter account", type: "select", options: [["", "The default account"], ...accounts.map((id) => [id, id])] },
      { name: "openrouter_model", label: "OpenRouter model", type: "text", placeholder: "The default model of the account" },
    ],
    created,
  });
}
