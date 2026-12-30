// What the pages of API keys and users share.

import { api } from "./api.ts";
import type { Field, Option } from "./fields.ts";
import type { List, Model } from "./types.ts";

export const FILES =
  "Files may be uploaded, which llama-lb keeps, searched, and used in Responses";
export const CODE =
  "The code_interpreter tool of Responses may run Python in the sandbox, and clients may use containers";
export const WEB_SEARCH =
  "The web_search tool of Responses may send queries to outside search engines";
export const MODEL_FALLBACK =
  "Another local model may answer when the requested one is busy";
export const OPENROUTER_FALLBACK =
  "OpenRouter may answer when all local slots are in use";

export interface Choices {
  models: string[];
  accounts: string[];
  servers: string[];
}

export async function choices(signal: AbortSignal): Promise<Choices> {
  const [models, accounts, servers] = await Promise.all([
    api<List<Model>>("models", { signal }),
    api<List<{ id: string }>>("openrouter", { signal }),
    api<List<{ id: string }>>("mcp-servers", { signal }),
  ]);
  return {
    models: models.items.map((m) => m.name),
    accounts: accounts.items.map((a) => a.id),
    servers: servers.items.map((s) => s.id),
  };
}

/** What decides which requests a key, or all keys of a user, may make. */
export const limitFields = (
  { models, accounts, servers }: Choices,
  {
    who,
    slots,
    space,
  }: { who?: string | undefined; slots: string; space: string },
): Field[] => [
  {
    name: "models",
    label: "Models",
    type: "several",
    options: models,
    any: "All models, also new ones",
    initial: ["*"],
  },
  {
    name: "max_slots",
    label: "Maximum slots",
    type: "number",
    min: 1,
    required: false,
    hint: `${slots} Empty: no limit.`,
  },
  {
    name: "allow_model_fallback",
    label: "Model fallback",
    type: "check",
    text: MODEL_FALLBACK,
    initial: true,
  },
  {
    name: "openrouter_fallback",
    label: "OpenRouter fallback",
    type: "check",
    text: OPENROUTER_FALLBACK,
    initial: true,
  },
  { name: "web_search", label: "Web search", type: "check", text: WEB_SEARCH },
  { name: "files", label: "Files", type: "check", text: FILES },
  { name: "code_interpreter", label: "Code", type: "check", text: CODE },
  {
    name: "max_storage_mb",
    label: "Space for files in MiB",
    type: "number",
    min: 1,
    required: false,
    hint: `${space} Empty: the limit in the settings.`,
  },
  {
    name: "mcp_servers",
    label: "MCP servers",
    type: "several",
    options: servers,
    any: "All MCP servers, also new ones",
    initial: [],
    hint: "Whose tools the mcp tool of Responses may call.",
  },
  {
    name: "openrouter_account",
    label: "OpenRouter account",
    type: "select",
    options: [
      ["", "The default account"],
      ...accounts.map((id): Option => [id, id]),
    ],
    hint: who,
  },
  {
    name: "openrouter_model",
    label: "OpenRouter model",
    type: "text",
    placeholder: "The default model of the account",
  },
];

/** What a key has in addition to its limits. */
export const keyFields: Field[] = [
  {
    name: "scopes",
    label: "Endpoints",
    type: "several",
    options: [
      "chat",
      "responses",
      "embeddings",
      "images",
      "videos",
      "comfyui",
      "mcp",
    ],
    any: "All endpoints, also new ones",
    initial: ["*"],
  },
  {
    name: "expires_at",
    label: "Expires",
    type: "datetime",
    required: false,
    hint: "The key stops working at this time. Empty: never.",
  },
];

export const modelsText = (item: { models: string[] }) =>
  item.models.includes("*") ? "all" : item.models.join(", ") || "none";
