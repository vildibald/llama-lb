// Small helpers to build pages. Text always goes in as text, never as HTML.

export function h(tag, props = {}, ...children) {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (value === null || value === undefined || value === false) continue;
    if (name.startsWith("on")) element.addEventListener(name.slice(2), value);
    else if (name === "value") element.value = value;
    else element.setAttribute(name, value === true ? "" : value);
  }
  element.append(...children.flat(Infinity).filter((c) => c !== null && c !== undefined && c !== false));
  return element;
}

/** The Swagger UI of this server. Relative, so that it also works below a base path. */
export function apiDocs() {
  return h("a", { href: "../docs/" }, "API docs");
}

const plain = new Intl.NumberFormat("en", { maximumFractionDigits: 0 });
const short = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 1 });

export const NONE = "–";

export function number(value, digits = 0) {
  if (value === null || value === undefined) return NONE;
  if (digits) return value.toLocaleString("en", { minimumFractionDigits: digits, maximumFractionDigits: digits });
  return Math.abs(value) < 10000 ? plain.format(value) : short.format(value);
}

/** A speed: a decimal only where it matters. */
export function speed(value) {
  return number(value, value !== null && value < 100 && value % 1 ? 1 : 0);
}

export function duration(ms) {
  if (ms === null || ms === undefined) return NONE;
  if (ms < 1000) return `${Math.round(ms)} ms`;
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds.toFixed(1)} s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return `${hours} h ${minutes % 60} min`;
  return `${Math.floor(hours / 24)} days`;
}

export function time(ms) {
  if (!ms) return "never";
  return new Date(ms).toLocaleString(undefined, {
    year: "numeric", month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", second: "2-digit",
  });
}

/** A state is never told by its colour alone. */
export function status(kind, text) {
  const icon = { good: "●", critical: "✕", warning: "▲", neutral: "○" }[kind];
  return h("span", { class: `status ${kind}` }, h("span", { class: "icon", "aria-hidden": "true" }, icon), text);
}

export function message(kind, text) {
  return h("p", { class: `message ${kind}`, role: kind === "error" ? "alert" : "status" }, text);
}

export function slotMeter(used, total) {
  const fill = h("div", { class: used >= total ? "full" : null });
  fill.style.width = `${total ? Math.min(100, (100 * used) / total) : 0}%`;
  return h("div", { class: "slots" },
    h("div", { class: "row" }, h("span", {}, "Slots"), h("span", {}, `${used} / ${total}`)),
    h("div", { class: "meter", "aria-hidden": "true" }, fill));
}
