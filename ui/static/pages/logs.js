import { api, query } from "../api.js";
import { duration, h, message, NONE, number, speed, status, time } from "../dom.js";
import { select } from "../filters.js";

const ROUTES = [["primary", "Requested model"], ["model_fallback", "Another model"], ["openrouter", "OpenRouter"]];
const STATUSES = [["ok", "Successful"], ["error", "All errors"], ["429", "429, all busy"], ["499", "499, client left or cancelled"], ["502", "502"], ["503", "503"], ["504", "504"]];
const COLUMNS = ["Time", "API key", "Model", "Target", "Route", "Status", "Prompt", "Generated", "First token", "Prefill", "Generation", "Duration"];
const FIRST_NUMBER = 6;

export async function logs(main, { params, signal, remember }) {
  const filters = Object.fromEntries(["key", "model", "target", "route", "status"].map((name) => [name, params.get(name) ?? ""]));
  let names = new Map();
  let next = null;
  let request = 0;
  let stream = null;
  let retry = null;
  // True once older requests have been paged in: live entries must not
  // then trim the table, which would drop rows the user just loaded.
  let paged = false;
  // Bumped whenever live entries trim the table, so a paged load that
  // was in flight while trimming can discard its now-gapped result.
  let generation = 0;
  signal.addEventListener("abort", () => {
    stream?.close();
    clearTimeout(retry);
  }, { once: true });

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
    // Only a reload from the top closes the stream, so paging older
    // requests leaves live updates running. Closing at once also keeps
    // a failed reload from adding rows for the previous filters.
    if (!before) {
      stream?.close();
      clearTimeout(retry);
      stream = null;
      paged = false;
    }
    const mine = ++request;
    const generationAtStart = generation;
    try {
      const page = await api(`logs${query({ ...filters, before })}`, { signal });
      // The filters have changed in the meantime.
      if (mine !== request) return;
      // Live entries trimmed the table while paging: the page was
      // fetched from a `next` that is no longer shown, so appending it
      // would leave a gap. Keep the trim-updated `next` and refetch.
      if (before && generation !== generationAtStart) return;
      const added = page.items.map(row);
      if (before) {
        rows.append(...added);
        paged = true;
      } else {
        rows.replaceChildren(...added);
        // 0 when empty: entries logged before the stream opens are not lost.
        // A successful load always sets the stream from its first row,
        // so a table cleared by a failed reload is not streamed from 0.
        openStream(page.items[0]?.id ?? 0);
      }
      next = page.next;
      more.hidden = next === null;
      note.replaceChildren(rows.childElementCount ? "" : h("p", { class: "empty" }, "No request matches the filters."));
    } catch (error) {
      if (signal.aborted) return;
      if (!before) {
        // Drop rows for the previous filters and do not open the
        // stream with the new filters: it only reopens after a
        // successful load, which sets it from that load's first row.
        rows.replaceChildren();
        next = null;
        more.hidden = true;
      }
      note.replaceChildren(message("error", error.message));
    }
  }

  /** Prepends new entries as they are logged, without replaying what is shown. */
  function openStream(after) {
    stream?.close();
    clearTimeout(retry);
    if (signal.aborted) return;
    const source = new EventSource(`api/logs/stream${query({ ...filters, after })}`);
    stream = source;
    source.onmessage = (event) => {
      if (signal.aborted) return;
      let items;
      try {
        items = JSON.parse(event.data).items;
      } catch {
        return;
      }
      if (!items?.length) return;
      const seen = new Set([...rows.children].map((tr) => tr.dataset.id));
      const fresh = items.filter((entry) => !seen.has(String(entry.id)));
      if (fresh.length) {
        rows.prepend(...fresh.slice().reverse().map(row));
        // Keep the table bounded, but only on the first page: trimming
        // after paging would drop rows just loaded. Trimming drops the
        // oldest shown rows, so page from the oldest row that remains:
        // the trimmed rows are fetched again instead of being skipped.
        let trimmed = false;
        if (!paged) {
          while (rows.children.length > 500) {
            rows.lastElementChild.remove();
            trimmed = true;
          }
        }
        if (trimmed) {
          generation++;
          next = rows.lastElementChild?.dataset.id ?? null;
          more.hidden = next === null;
        }
        note.replaceChildren("");
      }
    };
    source.onerror = () => {
      // The browser reconnects by itself after a lost connection, but not
      // after an error answer. Resume from the newest row shown.
      if (stream !== source || source.readyState !== EventSource.CLOSED) return;
      stream = null;
      // Only retry while the session is still valid. A 401 means it
      // has ended (api() shows the login page); other probe failures
      // do not prove that, so retry those as a lost connection.
      api("me").then(() => {
        if (signal.aborted) return;
        retry = setTimeout(() => openStream(rows.firstElementChild?.dataset.id ?? 0), 3000);
      }).catch((error) => {
        if (signal.aborted || error?.status === 401) return;
        retry = setTimeout(() => openStream(rows.firstElementChild?.dataset.id ?? 0), 3000);
      });
    };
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
    const tr = h("tr", { "data-id": entry.id }, cells.map((cell, i) => h("td", { class: i >= FIRST_NUMBER ? "number" : null }, cell, i === 2 && error)));
    return tr;
  }

  const [keys, models, backends, accounts] = await Promise.all(["keys", "models", "backends", "openrouter"].map((path) => api(path, { signal })));
  names = new Map(keys.items.map((key) => [key.id, key.name]));
  lists.key.update(keys.items.map((key) => [key.id, key.name || key.id]), filters.key);
  lists.model.update(models.items.map(({ name }) => [name, name]), filters.model);
  lists.target.update([...backends.items.map(({ id }) => [id, id]), ...accounts.items.map(({ id }) => [`openrouter:${id}`, `OpenRouter (${id})`])], filters.target);
  await load();
}
