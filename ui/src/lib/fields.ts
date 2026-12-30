// The fields of the forms for config entries: what they start with and what they send.

export type Option = [value: string, text: string];

interface Common {
  name: string;
  label: string;
  hint?: string | undefined;
  /** Only for a new entry. */
  createOnly?: boolean;
  /** Only for an existing one. */
  editOnly?: boolean;
  initial?: unknown;
  /** The field is only there while the field `name` has this value, and else counts as `otherwise`. */
  shownIf?: { name: string; value: string; otherwise: unknown };
}

export type Field = Common &
  (
    | {
        type: "text";
        required?: boolean;
        placeholder?: string;
        /** Spaces at the ends count, and an empty text is one too. */
        exact?: boolean;
      }
    | { type: "number"; min?: number; required?: boolean }
    | { type: "datetime"; required?: boolean }
    | { type: "secret"; required?: boolean; minlength?: number }
    | { type: "check"; text: string }
    | { type: "list"; placeholder?: string }
    | { type: "select"; options?: Option[]; dependsOn?: string }
    | { type: "several"; options: string[]; any?: string }
    | { type: "objects"; options: Option[]; placeholder?: string }
    | { type: "order"; options: string[]; empty: string }
  );

export interface Secret {
  text: string;
  remove: boolean;
}

export interface Several {
  any: boolean;
  chosen: string[];
}

/** What a form keeps while it is edited. */
export type Raw =
  string | boolean | string[] | Secret | Several | Record<string, string>;

/** A time in the zone of the browser; the server has Unix milliseconds. */
export function localTime(ms: number): string {
  const offset = new Date(ms).getTimezoneOffset() * 60_000;
  return new Date(ms - offset).toISOString().slice(0, 16);
}

export function start(field: Field, value: unknown): Raw {
  switch (field.type) {
    case "secret":
      return { text: "", remove: false };
    case "check":
      return Boolean(value);
    case "datetime":
      return value ? localTime(value as number) : "";
    case "list":
      return ((value as string[] | undefined) ?? []).join(", ");
    case "several": {
      const chosen = (value as string[] | undefined) ?? [];
      return { any: Boolean(field.any) && chosen.includes("*"), chosen };
    }
    case "objects": {
      const found = (value ?? {}) as Record<string, unknown>;
      return Object.fromEntries(
        field.options.map(([option]) => [
          option,
          found[option] ? JSON.stringify(found[option], null, 2) : "",
        ]),
      );
    }
    case "order":
      return [...((value as string[] | undefined) ?? [])];
    default:
      return value === null || value === undefined ? "" : String(value);
  }
}

/** A JSON object, or nothing when the text is empty. */
export function parseObject(text: string): object | undefined {
  if (!text.trim()) return undefined;
  const parsed: unknown = JSON.parse(text);
  if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) {
    throw new SyntaxError("not a JSON object");
  }
  return parsed;
}

/** The value to send, or undefined to leave it alone. */
export function read(field: Field, raw: Raw): unknown {
  switch (field.type) {
    case "text":
      return field.exact ? raw : (raw as string).trim() || null;
    case "number":
      return raw === "" ? null : Number(raw);
    case "datetime":
      return raw ? new Date(raw as string).getTime() : null;
    // The server never sends the secret, so an empty field means no change.
    case "secret": {
      const { text, remove } = raw as Secret;
      return remove ? null : text.trim() || undefined;
    }
    case "check":
      return raw;
    case "list":
      return (raw as string)
        .split(",")
        .map((word) => word.trim())
        .filter(Boolean);
    case "select":
      return (raw as string) || null;
    case "several": {
      const { any, chosen } = raw as Several;
      return any
        ? ["*"]
        : field.options.filter((option) => chosen.includes(option));
    }
    case "objects":
      return Object.fromEntries(
        Object.entries(raw as Record<string, string>)
          .map(([option, text]) => [option, parseObject(text)])
          .filter(([, object]) => object !== undefined),
      );
    case "order":
      return [...(raw as string[])];
  }
}

/**
 * Where a problem of the server belongs. Problems look like `backends.gpu-1.slots: must be at
 * least 1`. A change can also break another entry, which then has to be named.
 */
export function placeProblems(
  problems: string[],
  names: string[],
  id: string | undefined,
): { fields: Record<string, string>; rest: string[] } {
  const fields: Record<string, string> = {};
  const rest: string[] = [];
  for (const problem of problems) {
    const [, field, text] =
      problem.match(/^\S*?([a-z0-9_]+)(?:\[\d+\])?: (.*)$/s) ?? [];
    const isOwn =
      !id ||
      problem.split(": ")[0]!.includes(`.${id}.`) ||
      !problem.includes(".");
    if (field && names.includes(field) && isOwn) fields[field] = text!;
    else rest.push(problem);
  }
  return { fields, rest };
}

/** What requests and answers may contain. */
export const MODALITIES = ["text", "image", "audio", "video"];
