import { api } from "../api.js";
import { h, status, time } from "../dom.js";
import { entries } from "../entries.js";
import { commandRow, installCommands, installPanel, plainHttpWarning } from "./key-install.js";

export const FILES = "Files may be uploaded, which llama-lb keeps, searched, and used in Responses";
export const CODE = "The code_interpreter tool of Responses may run Python in the sandbox, and clients may use containers";

/** What decides which requests a key, or all keys of a user, may make. */
export const limitFields = ({ models, accounts, servers }, { who, slots, space }) => [
  { name: "models", label: "Models", type: "several", options: models, any: "All models, also new ones", initial: ["*"] },
  { name: "max_slots", label: "Maximum slots", type: "number", min: 1, required: false, hint: `${slots} Empty: no limit.` },
  { name: "allow_model_fallback", label: "Model fallback", type: "check", text: "Another local model may answer when the requested one is busy", initial: true },
  { name: "openrouter_fallback", label: "OpenRouter fallback", type: "check", text: "OpenRouter may answer when all local slots are in use", initial: true },
  { name: "web_search", label: "Web search", type: "check", text: "The web_search tool of Responses may send queries to outside search engines" },
  { name: "files", label: "Files", type: "check", text: FILES },
  { name: "code_interpreter", label: "Code", type: "check", text: CODE },
  { name: "max_storage_mb", label: "Space for files in MiB", type: "number", min: 1, required: false, hint: `${space} Empty: the limit in the settings.` },
  { name: "mcp_servers", label: "MCP servers", type: "several", options: servers, any: "All MCP servers, also new ones", initial: [], hint: "Whose tools the mcp tool of Responses may call." },
  { name: "openrouter_account", label: "OpenRouter account", type: "select", options: [["", "The default account"], ...accounts.map((id) => [id, id])], hint: who },
  { name: "openrouter_model", label: "OpenRouter model", type: "text", placeholder: "The default model of the account" },
];

/** What a key has in addition to its limits. */
export const keyFields = [
  { name: "scopes", label: "Endpoints", type: "several", options: ["chat", "responses", "embeddings", "images", "videos", "comfyui", "mcp"], any: "All endpoints, also new ones", initial: ["*"] },
  { name: "expires_at", label: "Expires", type: "datetime", required: false, hint: "The key stops working at this time. Empty: never." },
];

export async function choices(signal) {
  const [models, accounts, servers] = await Promise.all(
    ["models", "openrouter", "mcp-servers"].map((path) => api(path, { signal })));
  return { models: models.items.map((m) => m.name), accounts: accounts.items.map((a) => a.id), servers: servers.items.map((s) => s.id) };
}

export const modelsCell = (item) => (item.models.includes("*") ? "all" : item.models.join(", ") || "none");
export const filesCell = ({ file_bytes: bytes }) => (bytes ? `${(bytes / 2 ** 20).toFixed(bytes < 10 * 2 ** 20 ? 1 : 0)} MiB` : "–");
export const expiresCell = (key) => time(key.expires_at);
export function stateCell(item) {
  if (!item.enabled) return status("neutral", "Disabled");
  return item.expires_at && item.expires_at <= Date.now() ? status("warning", "Expired") : status("good", "Enabled");
}

/** The only time the key can be seen. */
export function created({ id, key }) {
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
  const warning = plainHttpWarning();
  return h("div", { class: "message warning", id: "new-key" },
    h("p", {}, `${id} was created. Copy the key now: it is not stored and will not be shown again.`),
    h("div", { class: "row" }, text, copy),
    ...(warning ? [warning] : []),
    h("p", {}, "Or set up a tool with one command. It installs the tool and writes this key into its configuration:"),
    ...installCommands(key).map(({ tool, command }) => commandRow(command, `Install ${tool} with the new key`)));
}

export function keys(main, context) {
  return entries(main, context, {
    path: "keys",
    kind: "api_key",
    id: "id",
    noun: "API key",
    load: async (signal) => {
      const [data, users] = await Promise.all([choices(signal), api("users", { signal })]);
      return { ...data, users: users.items.map((u) => u.username) };
    },
    columns: [
      { title: "Name", cell: (k) => k.name || k.id },
      { title: "User", cell: (k) => k.user ?? "–" },
      { title: "Key", cell: (k) => (k.key_prefix ? `${k.key_prefix}…` : "–") },
      { title: "Models", cell: modelsCell },
      { title: "Files", cell: filesCell },
      { title: "Last used", cell: (k) => time(k.last_used_at) },
      { title: "Expires", cell: expiresCell },
      { title: "State", cell: stateCell },
    ],
    fields: (data, item) => [
      { name: "name", label: "Name", type: "text", required: true, hint: "Who or what uses the key." },
      // Keys of the YAML file belong to nobody.
      ...(item?.origin?.in_yaml ? [] : [{ name: "user", label: "User", type: "select", options: [["", "Nobody"], ...data.users.map((u) => [u, u])], hint: "The limits of a standard user apply to the key, and deleting the user deletes it." }]),
      ...keyFields,
      ...limitFields(data, {
        slots: "How many local slots the key may hold at once.",
        space: "For all files of the key together. The keys of a standard user also share the space of the user.",
        who: item?.user && "For the key of a standard user, the account and model set for the user apply.",
      }),
    ],
    created,
    more: () => installPanel(),
  });
}
