import { api, query } from "../api.js";
import { duration, h, message, NONE, number, speed, status, time } from "../dom.js";
import { select } from "../filters.js";

const ROUTES = [["primary", "Requested model"], ["model_fallback", "Another model"], ["openrouter", "OpenRouter"]];
const STATUSES = [["ok", "Successful"], ["error", "All errors"], ["429", "429, all busy"], ["499", "499, client left"], ["502", "502"], ["503", "503"], ["504", "504"]];
const COLUMNS = ["Time", "API key", "Model", "Target", "Route", "Status", "Prompt", "Generated", "First token", "Prefill", "Generation", "Duration"];
const FIRST_NUMBER = 6;

export async function logs(main, { params, signal, remember }) {
  const filters = Object.fromEntries(["key", "model", "target", "route", "status"].map((name) => [name, params.get(name) ?? ""]));
  let names = new Map();
  let next = null;
  let request = 0;

  const lists = {};
  for (const [name, label] of [["key", "API key"], ["model", "Model"], ["target", "Target"], ["route", "Route"], ["status", "Status"]]) {
    lists[name] = select(label, (value) => {
      filters[name] = value;
      remember(filters);
      load();
    });
  }
  lists.route.update(ROUTES, filters.route);
  lists.status.update(STATUSES, filters.status);

  const rows = h("tbody", {});
  const note = h("div", {});
  const more = h("button", { type: "button", hidden: true, onclick: () => load(next) }, "Show older requests");
  main.append(
    h("div", { class: "filters" }, Object.values(lists).map((list) => list.element),
      h("button", { type: "button", onclick: () => load() }, "Refresh")),
    h("section", { class: "card" }, h("div", { class: "scroll tall" }, h("table", { class: "log" },
      h("thead", {}, h("tr", {}, COLUMNS.map((title, i) => h("th", { scope: "col", class: i >= FIRST_NUMBER ? "number" : null }, title)))), rows)),
      note, more));

  /** Loads the latest requests, or those before one that is shown already. */
  async function load(before) {
    const mine = ++request;
    try {
      const page = await api(`logs${query({ ...filters, before })}`, { signal });
      // The filters have changed in the meantime.
      if (mine !== request) return;
      const added = page.items.map(row);
      if (before) rows.append(...added);
      else rows.replaceChildren(...added);
      next = page.next;
      more.hidden = next === null;
      note.replaceChildren(rows.childElementCount ? "" : h("p", { class: "empty" }, "No request matches the filters."));
    } catch (error) {
      if (!signal.aborted) note.replaceChildren(message("error", error.message));
    }
  }

  function row(entry) {
    const model = entry.served_model && entry.served_model !== entry.requested_model
      ? `${entry.requested_model} → ${entry.served_model}` : entry.requested_model || NONE;
    const cells = [
      time(entry.ts), names.get(entry.api_key_id) || entry.api_key_id, model, entry.target ?? NONE,
      ROUTES.find(([id]) => id === entry.route)?.[1] ?? NONE,
      h("div", {}, status(entry.status < 400 ? "good" : entry.status < 500 ? "warning" : "critical", String(entry.status)),
        entry.attempts > 1 && h("div", { class: "hint" }, `${entry.attempts} attempts`)),
      number(entry.prompt_tokens), number(entry.completion_tokens), duration(entry.ttft_ms),
      speed(entry.prefill_tps), speed(entry.tg_tps), duration(entry.duration_ms),
    ];
    const error = entry.error && h("div", { class: "problem" }, entry.error);
    return h("tr", {}, cells.map((cell, i) => h("td", { class: i >= FIRST_NUMBER ? "number" : null }, cell, i === 2 && error)));
  }

  const [keys, models, backends, accounts] = await Promise.all(["keys", "models", "backends", "openrouter"].map((path) => api(path, { signal })));
  names = new Map(keys.items.map((key) => [key.id, key.name]));
  lists.key.update(keys.items.map((key) => [key.id, key.name || key.id]), filters.key);
  lists.model.update(models.items.map(({ name }) => [name, name]), filters.model);
  lists.target.update([...backends.items.map(({ id }) => [id, id]), ...accounts.items.map(({ id }) => [`openrouter:${id}`, `OpenRouter (${id})`])], filters.target);
  await load();
}
