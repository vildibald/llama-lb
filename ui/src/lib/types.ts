// The answers of the admin and usage API, as far as the pages use them. See openapi/openapi.json.

export interface User {
  id: number;
  username: string;
  role: "admin" | "standard";
  sso: boolean;
  rauthy?: boolean;
  can_move?: boolean;
  can_connect?: boolean;
  last_login_at?: number | null;
}

export interface Origin {
  in_yaml: boolean;
  overridden: string[];
}

export interface List<T> {
  items: T[];
  /** Ids that are deleted here but still in the YAML file. */
  deleted?: string[];
}

export interface Model {
  name: string;
  display_name?: string | null;
  aliases: string[];
  fallback_order: string[];
  enabled: boolean;
  origin?: Origin;
}

export interface Backend {
  id: string;
  display_name?: string | null;
  model: string;
  base_url: string;
  api: string[];
  input: string[];
  output: string[];
  enabled: boolean;
  origin?: Origin;
}

export interface Account {
  id: string;
  api_key?: string | null;
  default_model: string;
  origin?: Origin;
}

export interface McpServer {
  id: string;
  url: string;
  api_key?: string | null;
  allowed_tools: string[];
  enabled: boolean;
  origin?: Origin;
}

/** What decides which requests a key, or all keys of a user, may make. */
export interface Limits {
  models: string[];
  max_slots?: number | null;
  allow_model_fallback?: boolean;
  openrouter_fallback?: boolean;
  web_search?: boolean;
  files?: boolean;
  code_interpreter?: boolean;
  max_storage_mb?: number | null;
  mcp_servers: string[];
}

export interface ApiKey extends Limits {
  id: string;
  name?: string | null;
  user?: string | null;
  key_prefix?: string | null;
  file_bytes?: number;
  last_used_at?: number | null;
  expires_at?: number | null;
  enabled: boolean;
  origin?: Origin;
}

export interface MyKeys extends List<ApiKey>, Limits {}

export interface ListedUser extends Limits {
  id: number;
  username: string;
  role: "admin" | "standard";
  sso: boolean;
  keys: number;
  enabled: boolean;
  last_login_at?: number | null;
  expires_at?: number | null;
}

export interface SsoAccount {
  id: string;
  username: string;
  email: string;
  role?: string | null;
  enabled: boolean;
}

export interface Settings {
  [section: string]: Record<string, unknown> & { origin?: Origin };
}

export interface Stats {
  count: number;
  avg: number;
  p50: number;
}

export interface Summed {
  prefill: number | null;
  tg: number | null;
}

export interface Speeds {
  requests: number;
  prefill: Stats;
  tg: Stats;
  ttft_ms: Stats;
  summed: Summed;
}

export interface Health {
  state: "up" | "down" | "unknown";
  down_since?: number;
  last_error?: string | null;
}

export interface LiveBackend {
  id: string;
  display_name?: string | null;
  model: string;
  model_display_name?: string | null;
  enabled: boolean;
  model_enabled?: boolean;
  health: Health;
  in_flight: number;
  slots: number;
  text: boolean;
  speeds: Speeds;
}

export interface SlotPrompt {
  api_key_id: string;
  name: string;
  backend_id: string;
  model: string;
  prompt_tokens: number | null;
  completion_tokens: number | null;
  prefill_tps: number | null;
  tg_tps: number | null;
  prefill_estimated?: boolean;
  tg_estimated?: boolean;
  started_at: number;
}

export interface Holder {
  api_key_id: string;
  name: string;
  backend_id: string;
  model: string;
  slots: number;
}

export interface Overview {
  ts: number;
  backends: LiveBackend[];
  openrouter: { id: string; speeds: Speeds }[];
  traffic: {
    requests: number;
    primary: number;
    model_fallback: number;
    openrouter: number;
    busy: number;
    failed: number;
  };
  aggregate?: { prefill: Stats; tg: Stats; summed: Summed };
  slot_prompts?: SlotPrompt[];
  holders?: Holder[];
}

export interface BackendEvent {
  ts: number;
  backend_id: string;
  kind: "up" | "down";
  detail?: string | null;
}

export interface LogEntry {
  id: number;
  ts: number;
  api_key_id: string;
  key_name?: string | null;
  client_api: string;
  requested_model: string;
  served_model?: string | null;
  target?: string | null;
  route?: string | null;
  attempts: number;
  status: number;
  prompt_tokens?: number | null;
  completion_tokens?: number | null;
  ttft_ms?: number | null;
  prefill_tps?: number | null;
  tg_tps?: number | null;
  duration_ms: number;
  error?: string | null;
}

export interface Period {
  from: number;
  to: number;
  step: number;
}

export interface Point {
  ts: number;
  target: string;
  model: string;
  openrouter?: boolean;
  requests: number;
  prompt_tokens: number;
  completion_tokens: number;
  prefill_count: number;
  prefill_avg: number | null;
  prefill_p50: number | null;
  tg_count: number;
  tg_avg: number | null;
  tg_p50: number | null;
  ttft_p50: number | null;
}

export interface SummedPoint {
  ts: number;
  tg: number | null;
  prefill: number | null;
}

export interface SummedLine {
  target: string;
  model: string;
  points: SummedPoint[];
  overall: Summed;
}

export interface Throughput {
  period: Period;
  lines: SummedLine[];
  total: { points: SummedPoint[]; overall: Summed };
  kept_from: number;
}

export interface SlotUsageItem {
  api_key_id: string;
  backend_id: string;
  model: string;
  avg_slots: number;
  peak: number;
  slot_hours: number;
  requests: number;
  points: { ts: number; avg_slots: number }[];
}

export interface SlotUsage {
  period: Period;
  items: SlotUsageItem[];
  keys: Record<string, { name?: string | null; deleted?: boolean }>;
}

export interface DiffEntry {
  kind: string;
  id: string;
  status: "changed" | "added" | "deleted";
  fields: { field: string; yaml: unknown; current: unknown }[];
}
