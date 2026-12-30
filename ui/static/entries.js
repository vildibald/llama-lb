// A page that lists config entries of one kind and changes them in place.

import { api } from "./api.js";
import { showDiff } from "./diff.js";
import { h, message } from "./dom.js";
import { form, source } from "./forms.js";

/**
 * - `path`: of the API, `id`: the field with the id, `noun`: what one entry is called
 * - `kind`: of the entries in the comparison with the YAML file
 * - `load(signal)`: whatever else the page needs, passed to the functions below as `data`
 * - `columns`: `{title, cell(item, data)}`
 * - `fields(data, item)`: for the form; `item` is unset for a new entry
 * - `actions(item, tools, data)`: more buttons, as `[text, action]`
 * - `ownOnly`: the entries are never in the YAML file, so leave out everything about it
 * - `removal(name)`: the question before an entry is deleted
 * - `label(item)`: what to call an entry, if not by its id
 * - `created(answer)`: what to show after an entry was created
 * - `more(data, tools)`: what to show below the list
 */
export async function entries(main, { signal }, spec) {
  const { path, id: idField, noun, kind, columns, ownOnly } = spec;
  const label = spec.label ?? ((item) => item[idField]);
  const note = h("div", { "aria-live": "polite" });
  const content = h("div", { class: "stack" }, h("p", { class: "muted" }, "Loading…"));
  main.append(note, content);
  /** The id of the entry whose form is open; empty for a new one. */
  let open = null;
  let list = null;
  let data = null;

  const say = (kind, text) => note.replaceChildren(typeof text === "string" ? message(kind, text) : text);
  const url = (id, rest = "") => `${path}/${encodeURIComponent(id)}${rest}`;
  const tools = { reload, say };

  async function reload() {
    [list, data] = await Promise.all([api(path, { signal }), spec.load?.(signal)]);
    show();
  }

  /** For buttons outside of a form. */
  async function act(action, done) {
    try {
      await action();
      await reload();
      if (done) say("info", done);
    } catch (error) {
      if (!signal.aborted) say("error", [error.message, ...(error.problems ?? [])].join(" · "));
    }
  }

  function edit(id) {
    open = open === id ? null : id;
    show();
    content.querySelector("form input:not([type=checkbox]), form select")?.focus();
  }

  const close = () => {
    open = null;
    show();
  };

  function newForm() {
    return h("section", { class: "card" }, h("h2", {}, `New ${noun}`), form({
      fields: spec.fields(data).filter((field) => !field.editOnly),
      submit: "Create",
      cancel: close,
      save: async (values) => {
        const answer = await api(path, { method: "POST", body: values });
        open = null;
        await reload();
        say("info", spec.created?.(answer) ?? `${answer.id} was created.`);
      },
    }));
  }

  function editForm(item, id) {
    return form({
      item,
      fields: spec.fields(data, item).filter((field) => !field.createOnly),
      cancel: close,
      save: async (values) => {
        if (Object.keys(values).length) await api(url(id), { method: "PATCH", body: values });
        open = null;
        await reload();
        say("info", `${label(item)} was saved.`);
      },
      reset: async (field) => {
        await api(url(id, `/reset?field=${field}`), { method: "POST" });
        await reload();
      },
    });
  }

  function remove(id, name, isInYaml) {
    const question = isInYaml ? `Delete ${name}? You can bring it back later, because it is in the YAML file.` : spec.removal?.(name) ?? `Delete ${name} for good?`;
    if (confirm(question)) act(() => api(url(id), { method: "DELETE" }), `${name} was deleted.`);
  }

  const reset = (id) => act(() => api(url(id, "/reset"), { method: "POST" }), `${id} is as in the YAML file again.`);

  function row(item) {
    const id = item[idField];
    const { origin } = item;
    const button = (text, onclick, props) => h("button", { type: "button", onclick, "aria-label": `${text} ${label(item)}`, ...props }, text);
    const isOpen = open === id;
    const toggle = item.enabled === undefined ? null : button(item.enabled ? "Disable" : "Enable",
      () => act(() => api(url(id), { method: "PATCH", body: { enabled: !item.enabled } })));
    return [
      h("tr", { "data-id": id },
        columns.map(({ cell }, i) => h(i ? "td" : "th", { scope: i ? null : "row" }, cell(item, data))),
        !ownOnly && h("td", {}, source(origin)),
        h("td", { class: "actions" },
          button("Edit", () => edit(id), { "aria-expanded": String(isOpen) }),
          (spec.actions?.(item, tools, data) ?? []).map(([text, action]) => button(text, action)),
          toggle,
          !ownOnly && (!origin?.in_yaml || origin.overridden.length > 0) && button("Diff", () => showDiff({ kind, id })),
          origin?.in_yaml && origin.overridden.length > 0 && button("Reset to YAML", () => reset(id)),
          button("Delete", () => remove(id, label(item), origin?.in_yaml)))),
      isOpen && h("tr", { class: "editing" }, h("td", { colspan: columns.length + (ownOnly ? 1 : 2) }, editForm(item, id))),
    ];
  }

  function show() {
    content.replaceChildren(
      open === "" ? newForm() : h("div", {}, h("button", { type: "button", class: "primary", onclick: () => edit("") }, `New ${noun}`)),
      h("section", { class: "card" }, list.items.length
        ? h("div", { class: "scroll tall" }, h("table", {},
          h("thead", {}, h("tr", {}, [...columns.map((c) => c.title), ...(ownOnly ? [] : ["Source"]), ""].map((title) => h("th", { scope: "col" }, title)))),
          h("tbody", {}, list.items.map(row))))
        : h("p", { class: "empty" }, `There is no ${noun} yet.`)),
      list.deleted?.length ? h("section", { class: "card" }, h("h2", {}, "Deleted, but still in the YAML file"),
        h("ul", { class: "plain" }, list.deleted.map((id) => h("li", {}, id, " ",
          h("button", { type: "button", "aria-label": `Bring back ${id}`, onclick: () => reset(id) }, "Bring back"), " ",
          h("button", { type: "button", "aria-label": `Diff ${id}`, onclick: () => showDiff({ kind, id }) }, "Diff"))))) : "",
      spec.more?.(data, tools) ?? "");
    spec.shown?.(content);
  }

  await reload();
}
