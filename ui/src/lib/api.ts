// Requests to the admin API. Paths are relative, so the UI also works below a sub-path.

export class ApiError extends Error {
  status: number;
  problems: string[];

  constructor(status: number, text: string, problems: string[] = []) {
    super(text);
    this.status = status;
    this.problems = problems;
  }
}

/** Fired on `window` when the session has ended. */
export const SIGNED_OUT = "signed-out";

interface Options {
  method?: string;
  body?: unknown;
  signal?: AbortSignal | undefined;
}

export async function api<T = unknown>(
  path: string,
  { method = "GET", body, signal }: Options = {},
): Promise<T> {
  const headers: Record<string, string> = { "X-Requested-With": "llama-lb" };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  let response: Response;
  try {
    response = await fetch(`api/${path}`, {
      method,
      headers,
      signal: signal ?? null,
      body: body === undefined ? null : JSON.stringify(body),
    });
  } catch (error) {
    if (error instanceof Error && error.name === "AbortError") throw error;
    throw new ApiError(0, "The server cannot be reached.");
  }
  const text = await response.text();
  let answer: unknown = null;
  try {
    answer = text ? JSON.parse(text) : null;
  } catch {
    // Not from llama-lb but, for example, from a proxy in between.
  }
  if (response.ok) return answer as T;
  if (response.status === 401 && path !== "login") {
    window.dispatchEvent(new Event(SIGNED_OUT));
  }
  const failure = answer as { error?: string; problems?: string[] } | null;
  throw new ApiError(
    response.status,
    failure?.error ?? (text.slice(0, 300) || `Error ${response.status}`),
    failure?.problems,
  );
}

/** Only what is set, with the question mark, or nothing. */
export function query(params: Record<string, unknown>): string {
  const set = Object.entries(params)
    .filter(
      ([, value]) => value !== undefined && value !== null && value !== "",
    )
    .map(([name, value]) => [name, String(value)]);
  return set.length ? `?${new URLSearchParams(set)}` : "";
}

export function explain(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** The message of an error with all its problems. */
export function explainAll(error: unknown): string {
  const problems = error instanceof ApiError ? error.problems : [];
  return [explain(error), ...problems].join(" · ");
}
