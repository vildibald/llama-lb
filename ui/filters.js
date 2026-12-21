// The row of filters above the charts of a page.

import { h } from "./dom.js";

const HOUR = 3600_000;

export const RANGES = {
  "1h": { label: "1 hour", ms: HOUR },
  "24h": { label: "24 hours", ms: 24 * HOUR },
  "7d": { label: "7 days", ms: 7 * 24 * HOUR },
  "30d": { label: "30 days", ms: 30 * 24 * HOUR },
};

/** Buttons of which one is chosen. */
export function choice(label, options, value, onchange) {
  const group = h("div", { class: "choice", role: "group", "aria-label": label });
  for (const [id, text] of options) {
    group.append(h("button", {
      type: "button",
      "aria-pressed": String(id === value),
      onclick: (event) => {
        for (const button of group.children) button.setAttribute("aria-pressed", String(button === event.target));
        onchange(id);
      },
    }, text));
  }
  return group;
}

export function rangeChoice(value, onchange) {
  return choice("Time range", Object.entries(RANGES).map(([id, { label }]) => [id, label]), value, onchange);
}

/** A list with "all" as the first option. */
export function select(label, onchange) {
  const list = h("select", { onchange: () => onchange(list.value) });
  const element = h("label", { class: "filter" }, label, list);
  return {
    element,
    /** `options` are pairs of value and text. A chosen value stays even when it is not among them. */
    update(options, value) {
      const all = [["", "All"], ...options];
      if (value && !options.some(([id]) => id === value)) all.push([value, value]);
      list.replaceChildren(...all.map(([id, text]) => h("option", { value: id }, text)));
      list.value = value ?? "";
    },
  };
}

/** Runs `load` now, then every minute while the page is visible. */
export function refresh(load, signal) {
  load();
  const timer = setInterval(() => document.hidden || load(), 60_000);
  signal.addEventListener("abort", () => clearInterval(timer));
}
