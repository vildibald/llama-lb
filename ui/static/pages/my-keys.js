import { h, time } from "../dom.js";
import { entries } from "../entries.js";
import { created, expiresCell, CODE, FILES, filesCell, keyFields, modelsCell, stateCell } from "./keys.js";
import { installPanel } from "./key-install.js";
import { api } from "../api.js";

/** The user's own keys. The answer also has what the user may choose from. */
export function myKeys(main, context) {
  main.append(h("p", { class: "muted" }, "Keys for your own programs. All of them together stay within the limits of your account."));
  return entries(main, context, {
    path: "my/keys",
    id: "id",
    noun: "API key",
    ownOnly: true,
    load: (signal) => api("my/keys", { signal }),
    columns: [
      { title: "Name", cell: (k) => k.name || k.id },
      { title: "Key", cell: (k) => (k.key_prefix ? `${k.key_prefix}…` : "–") },
      { title: "Models", cell: modelsCell },
      { title: "Files", cell: filesCell },
      { title: "Last used", cell: (k) => time(k.last_used_at) },
      { title: "Expires", cell: expiresCell },
      { title: "State", cell: stateCell },
    ],
    fields: (mine, item) => [
      { name: "name", label: "Name", type: "text", required: true, hint: "What uses the key." },
      ...keyFields,
      {
        name: "models", label: "Models", type: "several", initial: ["*"], any: "All models you may use, also new ones",
        // A model that is gone or not allowed any more stays, so that it can be unchecked.
        options: [...new Set([...mine.models, ...(item?.models ?? []).filter((name) => name !== "*")])],
      },
      {
        name: "max_slots", label: "Maximum slots", type: "number", min: 1, required: false,
        hint: `How many local slots the key may hold at once. ${mine.max_slots ? `Empty: up to the ${mine.max_slots} that all your keys share.` : "Empty: no limit."}`,
      },
      mine.allow_model_fallback && { name: "allow_model_fallback", label: "Model fallback", type: "check", text: "Another local model may answer when the requested one is busy", initial: true },
      mine.openrouter_fallback && { name: "openrouter_fallback", label: "OpenRouter fallback", type: "check", text: "OpenRouter may answer when all local slots are in use", initial: true },
      mine.web_search && { name: "web_search", label: "Web search", type: "check", text: "The web_search tool of Responses may send queries to outside search engines" },
      mine.files && { name: "files", label: "Files", type: "check", text: FILES, hint: mine.max_storage_mb ? `All your files together may take ${mine.max_storage_mb} MiB.` : "" },
      mine.code_interpreter && { name: "code_interpreter", label: "Code", type: "check", text: CODE },
      {
        name: "mcp_servers", label: "MCP servers", type: "several", initial: [], any: "All MCP servers you may use, also new ones",
        hint: "Whose tools the mcp tool of Responses may call.",
        options: [...new Set([...mine.mcp_servers, ...(item?.mcp_servers ?? []).filter((id) => id !== "*")])],
      },
    ].filter((field) => field && (field.name !== "mcp_servers" || field.options.length)),
    created,
    more: () => installPanel(),
  });
}
