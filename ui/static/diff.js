// What the database changes compared with the YAML file.

import { api } from "./api.js";
import { h, message } from "./dom.js";

const KINDS = {
  model: "Model",
  backend: "Backend",
  openrouter_account: "OpenRouter account",
  mcp_server: "MCP server",
  api_key: "API key",
  settings: "Settings",
};
const STATUS = { changed: "changed", added: "only in the database", deleted: "deleted" };

/** Shows the differences in a dialog: all of them, or only those of one entry. */
export async function showDiff({ kind, id } = {}) {
  const content = h("div", { class: "stack" }, h("p", { class: "muted" }, "Loading…"));
  const dialog = h("dialog", { class: "diff", "aria-label": "Compared with the YAML file", onclose: () => dialog.remove() },
    h("div", { class: "row" }, h("h2", {}, id ? `${id} compared with the YAML file` : "Compared with the YAML file"),
      h("button", { type: "button", onclick: () => dialog.close() }, "Close")),
    content);
  // A dialog belongs to its page and goes away with it.
  window.addEventListener("hashchange", () => dialog.close(), { once: true });
  document.body.append(dialog);
  dialog.showModal();
  try {
    const { entries } = await api("config/diff");
    const shown = entries.filter((entry) => !kind || (entry.kind === kind && entry.id === id));
    content.replaceChildren(...(shown.length ? shown.map(section)
      : [h("p", { class: "empty" }, id ? "The values are the same as in the YAML file." : "The database changes nothing.")]));
  } catch (error) {
    content.replaceChildren(message("error", error.message));
  }
}

function text(value) {
  if (value === null) return "–";
  return typeof value === "string" ? value : JSON.stringify(value);
}

function section({ kind, id, status, fields }) {
  return h("section", {}, h("h3", {}, `${KINDS[kind]} ${id} `, h("span", { class: "badge" }, STATUS[status])),
    h("div", { class: "scroll" }, h("table", {},
      h("thead", {}, h("tr", {}, ["Field", "YAML file", "In use"].map((title) => h("th", { scope: "col" }, title)))),
      h("tbody", {}, fields.map(({ field, yaml, current }) => h("tr", {}, h("th", { scope: "row" }, field),
        h("td", { class: "old" }, status === "added" ? "–" : text(yaml)),
        h("td", { class: "new" }, status === "deleted" ? "–" : text(current),
          // Both are masked, so they can look the same.
          field === "api_key" && status === "changed" && h("span", { class: "muted" }, " (different key)"))))))));
}
