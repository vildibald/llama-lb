// Requests to the admin API. Paths are relative, so the UI also works below a sub-path.

export class ApiError extends Error {
  constructor(status, text, problems) {
    super(text);
    this.status = status;
    this.problems = problems ?? [];
  }
}

/** Fired on `window` when the session has ended. */
export const SIGNED_OUT = "signed-out";

export async function api(path, { method = "GET", body, signal } = {}) {
  const headers = { "X-Requested-With": "llama-lb" };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  let response;
  try {
    response = await fetch(`api/${path}`, {
      method, headers, signal, body: body === undefined ? undefined : JSON.stringify(body),
    });
  } catch (error) {
    if (error.name === "AbortError") throw error;
    throw new ApiError(0, "The server cannot be reached.");
  }
  const text = await response.text();
  let answer = null;
  try {
    answer = text ? JSON.parse(text) : null;
  } catch {
    // Not from llama-lb but, for example, from a proxy in between.
  }
  if (response.ok) return answer;
  if (response.status === 401 && path !== "login") window.dispatchEvent(new Event(SIGNED_OUT));
  throw new ApiError(response.status, answer?.error ?? (text.slice(0, 300) || `Error ${response.status}`), answer?.problems);
}

export function query(params) {
  const set = Object.entries(params).filter(([, value]) => value !== undefined && value !== null && value !== "");
  return set.length ? `?${new URLSearchParams(set)}` : "";
}
