// The sections of the settings page and their fields.

import type { Field, Option } from "./fields.ts";

export interface Section {
  id: string;
  title: string;
  fields: Field[];
}

export const sections = (
  accounts: { id: string }[],
  models: { name: string }[],
): Section[] => [
  {
    id: "routing",
    title: "Routing",
    fields: [
      {
        name: "model_fallback",
        label: "Model fallback",
        type: "check",
        text: "Try other local models when the requested one is busy",
      },
      {
        name: "openrouter_fallback",
        label: "OpenRouter fallback",
        type: "check",
        text: "Try OpenRouter when all local slots are in use",
      },
      {
        name: "queue_wait_ms",
        label: "Wait for a free slot, in milliseconds",
        type: "number",
        hint: "Before OpenRouter is asked or the request is refused. 0: do not wait.",
      },
      {
        name: "session_affinity",
        label: "Session affinity",
        type: "check",
        text: "Keep the requests of a session on the same backend while it is up",
      },
      {
        name: "affinity_wait_ms",
        label: "Wait for the session's own backend, in milliseconds",
        type: "number",
        hint: "When all its slots are in use, before the request goes elsewhere. 0: do not wait.",
      },
      {
        name: "max_attempts",
        label: "Attempts",
        type: "number",
        min: 1,
        hint: "How many backends a request is tried on when the connection fails.",
      },
    ],
  },
  {
    id: "health",
    title: "Health checks",
    fields: [
      {
        name: "interval_secs",
        label: "Seconds between checks",
        type: "number",
        min: 1,
      },
      {
        name: "dead_interval_secs",
        label: "Seconds between checks of a backend that is down",
        type: "number",
        min: 1,
      },
      {
        name: "timeout_secs",
        label: "Timeout in seconds",
        type: "number",
        min: 1,
      },
      {
        name: "mark_dead_on_connect_error",
        label: "Failed requests",
        type: "check",
        text: "Take a backend out of routing as soon as a request cannot connect",
      },
    ],
  },
  {
    id: "retention",
    title: "History",
    fields: [
      {
        name: "request_log_days",
        label: "Days to keep the request log",
        type: "number",
        min: 1,
      },
      {
        name: "responses_days",
        label: "Days to keep Responses and conversations",
        type: "number",
        min: 1,
        hint: "Also deletes whole conversations and their items, including conversations that never had a response. Active Responses are kept until they finish or fail.",
      },
      {
        name: "stats_days",
        label: "Days to keep performance and slot usage",
        type: "number",
        min: 1,
      },
    ],
  },
  {
    id: "clients",
    title: "Client setup",
    fields: [
      {
        name: "main_model",
        label: "Main model",
        type: "select",
        options: [
          ["", "None"],
          ...models.map(({ name }): Option => [name, name]),
        ],
        hint: "The default model in setups of opencode and omp. None, or one the API key may not use: the first model it may use.",
      },
    ],
  },
  {
    id: "web_search",
    title: "Web search",
    fields: [
      {
        name: "url",
        label: "Address of SearXNG",
        type: "text",
        placeholder: "http://10.0.0.5:8080",
        hint: "Its JSON format has to be turned on. Only API keys with web search may use it. Empty: no searches.",
      },
      {
        name: "max_results",
        label: "Results for the model",
        type: "number",
        min: 1,
        hint: "Of one search.",
      },
      {
        name: "timeout_secs",
        label: "Timeout in seconds",
        type: "number",
        min: 1,
      },
      {
        name: "max_searches",
        label: "Searches for one response",
        type: "number",
        min: 1,
      },
    ],
  },
  {
    id: "files",
    title: "Files",
    fields: [
      {
        name: "max_file_mb",
        label: "Largest file in MiB",
        type: "number",
        min: 1,
        hint: "At most 512.",
      },
      {
        name: "max_storage_mb",
        label: "Space in MiB",
        type: "number",
        min: 1,
        hint: "For the files of an API key, or of all keys of a standard user, unless they have a limit of their own. Files are in the database.",
      },
    ],
  },
  {
    id: "file_search",
    title: "File search",
    fields: [
      {
        name: "embedding_model",
        label: "Model for embeddings",
        type: "text",
        placeholder: "embeddinggemma-300m",
        hint: "One of a backend, or the one of OpenRouter below. All texts in vector stores go to it. Empty: files are only searched by words, not by meaning. After a change, new vectors are made.",
      },
      {
        name: "query_prefix",
        label: "Text before questions",
        type: "text",
        exact: true,
        hint: "Some models want one, see their description.",
      },
      {
        name: "document_prefix",
        label: "Text before parts of files",
        type: "text",
        exact: true,
        hint: "Some models want one. After a change, new vectors are made.",
      },
      {
        name: "max_results",
        label: "Results for the model",
        type: "number",
        min: 1,
        hint: "Of one search, if the client does not say. At most 50.",
      },
      {
        name: "max_searches",
        label: "Searches for one response",
        type: "number",
        min: 1,
      },
    ],
  },
  {
    id: "code_interpreter",
    title: "Code",
    fields: [
      {
        name: "url",
        label: "Address of the sandbox",
        type: "text",
        placeholder: "unix:/run/sandbox/sandbox.sock",
        hint: "Python of models runs there. Only API keys with code may use it. Empty: no code runs.",
      },
      {
        name: "token",
        label: "Token",
        type: "secret",
        hint: "What the sandbox has as SANDBOX_TOKEN.",
      },
      {
        name: "timeout_secs",
        label: "Seconds for one call",
        type: "number",
        min: 1,
      },
      {
        name: "max_calls",
        label: "Calls for one response",
        type: "number",
        min: 1,
      },
      {
        name: "max_memory_mb",
        label: "Memory of a container in MiB",
        type: "number",
        min: 128,
        hint: "At most. The sandbox has a limit of its own, SANDBOX_MAX_MEMORY_MB.",
      },
      {
        name: "max_containers",
        label: "Containers of an API key at once",
        type: "number",
        min: 1,
        hint: "More end the one that was not used for the longest time, unless a client has made it.",
      },
    ],
  },
  {
    id: "openrouter",
    title: "OpenRouter",
    fields: [
      {
        name: "default_account",
        label: "Default account",
        type: "select",
        options: [["", "None"], ...accounts.map(({ id }): Option => [id, id])],
        hint: "For API keys that name no account.",
      },
      {
        name: "embedding_model",
        label: "Model for embeddings",
        type: "text",
        placeholder: "vendor/model",
        hint: "Used when no backend makes embeddings for the requested model, also for unknown names. Vectors of different models cannot be compared, so make stored ones again after a change. Empty: no embeddings from OpenRouter.",
      },
      { name: "base_url", label: "Address", type: "text", required: true },
    ],
  },
];
