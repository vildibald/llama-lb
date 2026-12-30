// Forms for config entries. Every field knows where its value comes from.

import { h, message } from "./dom.js";

/** What requests and answers may contain. */
export const MODALITIES = ["text", "image", "audio", "video"];

let ids = 0;

/** The controls by field type. `get` returns the value to send, or undefined to leave it alone. */
const CONTROLS = {
  /** With `exact`, spaces at the ends count, and an empty text is one too. */
  text(value, { required, placeholder, exact }, id) {
    const input = h("input", { id, value: value ?? "", required, placeholder, autocomplete: "off", spellcheck: "false" });
    return { element: input, get: () => (exact ? input.value : input.value.trim() || null) };
  },
  number(value, { min = 0, required = true }, id) {
    const input = h("input", { id, type: "number", min, step: 1, required, value: value ?? "" });
    return { element: input, get: () => (input.value === "" ? null : Number(input.value)) };
  },
  /** A time in the zone of the browser; the server has Unix milliseconds. */
  datetime(value, { required }, id) {
    const local = value ? new Date(value - new Date(value).getTimezoneOffset() * 60_000).toISOString().slice(0, 16) : "";
    const input = h("input", { id, type: "datetime-local", required, value: local });
    return { element: input, get: () => (input.value ? new Date(input.value).getTime() : null) };
  },
  /** The server never sends the secret, so an empty field means no change. */
  secret(value, { required, minlength }, id) {
    const input = h("input", { id, type: "password", autocomplete: "new-password", required, minlength, placeholder: value ? `${value}, leave empty to keep it` : "" });
    const remove = h("input", { type: "checkbox" });
    return {
      element: h("div", {}, input, value && h("label", { class: "check" }, remove, "Remove the stored key")),
      get: () => (remove.checked ? null : input.value.trim() || undefined),
    };
  },
  check(value, { text }, id) {
    const input = h("input", { id, type: "checkbox", checked: Boolean(value) });
    return { element: h("label", { class: "check" }, input, text), get: () => input.checked, hasLabel: true };
  },
  /** Words separated by commas. */
  list(value, { placeholder }, id) {
    const input = h("input", { id, value: (value ?? []).join(", "), placeholder, autocomplete: "off", spellcheck: "false" });
    return { element: input, get: () => input.value.split(",").map((s) => s.trim()).filter(Boolean) };
  },
  select(value, { options, dependsOn }, id) {
    const input = h("select", { id });
    const show = (list) => input.replaceChildren(...list.map(([option, text]) => h("option", { value: option }, text)));
    if (dependsOn) {
      // Only the values of the control named by `dependsOn`, which must return an array;
      // `form` calls `refresh` on each change.
      show([["", "Least-effort checked"], ...(value ? [[value, value]] : [])]);
      input.value = value ?? "";
      return {
        element: input,
        get: () => input.value || null,
        refresh(values) {
          const current = input.value;
          show([["", "Least-effort checked"], ...values.map((option) => [option, option])]);
          input.value = values.includes(current) ? current : "";
        },
      };
    }
    const known = options.some(([option]) => option === (value ?? ""));
    show(known ? options : [...options, [value, value]]);
    input.value = value ?? "";
    return { element: input, get: () => input.value || null };
  },
  /** Any number of the options. With `any`, a first option that stands for all of them. */
  several(value, { options, any }, id) {
    const boxes = options.map((option) => [option, h("input", { type: "checkbox", checked: (value ?? []).includes(option) })]);
    const all = any && h("input", { type: "checkbox", checked: (value ?? []).includes("*"), onchange: update });
    function update() {
      for (const [, box] of boxes) box.disabled = Boolean(all?.checked);
    }
    update();
    return {
      element: h("div", { id, role: "group", class: "checks" },
        all && h("label", { class: "check" }, all, any),
        boxes.map(([option, box]) => h("label", { class: "check" }, box, option))),
      get: () => (all?.checked ? ["*"] : boxes.filter(([, box]) => box.checked).map(([option]) => option)),
      isGroup: true,
    };
  },
  /** Several JSON objects in one value, by name. An empty text leaves its name out. */
  objects(value, { options, placeholder }, id) {
    const parse = (input) => {
      if (!input.value.trim()) return undefined;
      const parsed = JSON.parse(input.value);
      if (parsed === null || typeof parsed !== "object" || Array.isArray(parsed)) throw new SyntaxError("not a JSON object");
      return parsed;
    };
    const check = ({ target }) => {
      try {
        parse(target);
        target.setCustomValidity("");
      } catch (error) {
        target.setCustomValidity(error.message);
      }
    };
    const texts = options.map(([option, label]) => {
      const start = value?.[option];
      return [option, label, h("textarea", { rows: 4, spellcheck: "false", placeholder, value: start ? JSON.stringify(start, null, 2) : "", oninput: check })];
    });
    return {
      element: h("div", { id, role: "group", class: "objects" }, texts.map(([, label, input]) => h("label", {}, label, input))),
      get: () => Object.fromEntries(texts.map(([option, , input]) => [option, parse(input)]).filter(([, object]) => object !== undefined)),
      isGroup: true,
    };
  },
  order,
};

/** A list that is sorted by dragging, or with buttons. */
function order(value, { options, empty }, id) {
  let chosen = [...(value ?? [])];
  let dragged = null;
  const list = h("ol", { class: "order" });
  const element = h("div", { id, role: "group" }, list);

  function move(from, to) {
    if (to < 0 || to >= chosen.length || from === to) return;
    chosen.splice(to, 0, ...chosen.splice(from, 1));
    show();
  }

  function show() {
    const button = (text, label, action, disabled) =>
      h("button", { type: "button", "aria-label": label, disabled, onclick: action }, text);
    const again = (name, which) => list.querySelector(`[data-name="${CSS.escape(name)}"]`)?.querySelectorAll("button")[which]?.focus();
    list.replaceChildren(...chosen.map((name, i) => h("li", {
      draggable: "true",
      "data-name": name,
      ondragstart: (event) => {
        dragged = i;
        event.dataTransfer.effectAllowed = "move";
        event.dataTransfer.setData("text/plain", name);
      },
      ondragover: (event) => dragged !== null && event.preventDefault(),
      ondrop: (event) => {
        event.preventDefault();
        if (dragged !== null) move(dragged, i);
        dragged = null;
      },
      ondragend: () => { dragged = null; },
    }, h("span", { class: "grip", "aria-hidden": "true" }, "⠿"), h("span", { class: "grow" }, name),
      button("↑", `Move ${name} up`, () => { move(i, i - 1); again(name, 0); }, i === 0),
      button("↓", `Move ${name} down`, () => { move(i, i + 1); again(name, 1); }, i === chosen.length - 1),
      button("✕", `Remove ${name}`, () => { chosen = chosen.filter((other) => other !== name); show(); }))));
    const rest = options.filter((name) => !chosen.includes(name));
    const add = h("select", { "aria-label": "Add to the list", onchange: () => { chosen.push(add.value); show(); } },
      h("option", { value: "" }, "Add…"), rest.map((name) => h("option", { value: name }, name)));
    element.replaceChildren(list, chosen.length ? "" : h("p", { class: "muted" }, empty), rest.length ? add : "");
  }

  show();
  return { element, get: () => [...chosen], isGroup: true };
}

/**
 * A form for `item`, or for a new one without it. `fields` have `name`, `label`, `type`, an
 * optional `hint` and the options of their type. `reset(field)` brings back the value of the file.
 * With `shownIf: {name, value, otherwise}`, a field is only there while the field `name` has this
 * value, and else counts as `otherwise`.
 */
export function form({ fields, item, submit, save, cancel, reset }) {
  const general = h("div", {});
  const rows = fields.map((field) => {
    const id = `field-${++ids}`;
    const start = item ? item[field.name] : field.initial;
    const control = CONTROLS[field.type](start, field, id);
    const problem = h("div", { class: "problem", id: `${id}-problem`, role: "alert" });
    control.element.setAttribute("aria-describedby", `${id}-problem`);
    const isChanged = item?.origin?.in_yaml && item.origin.overridden.includes(field.name);
    const label = control.isGroup
      ? h("span", { class: "label", id: `${id}-label` }, field.label)
      : h("label", { for: id }, field.label);
    if (control.isGroup) control.element.setAttribute("aria-labelledby", `${id}-label`);
    const element = h("div", { class: "field" },
      h("div", { class: "row" }, control.hasLabel ? h("span", { class: "label" }, field.label) : label,
        isChanged && h("span", {}, h("span", { class: "badge changed" }, "changed"),
          h("button", { type: "button", class: "link", onclick: () => run(() => reset(field.name)) }, "Reset to YAML"))),
      control.element,
      field.hint && h("div", { class: "hint" }, field.hint), problem);
    return { field, control, problem, element };
  });

  for (const row of rows.filter(({ field }) => field.shownIf)) {
    const { name, value, otherwise } = row.field.shownIf;
    const source = rows.find((other) => other.field.name === name).control;
    const { get } = row.control;
    row.control.get = () => (source.get() === value ? get() : otherwise);
    const sync = () => {
      row.element.hidden = source.get() !== value;
      // What nobody sees must not stop the form either.
      for (const input of row.element.querySelectorAll("input, select, textarea")) input.disabled = row.element.hidden;
    };
    source.element.addEventListener("change", sync);
    sync();
  }

  // A control with `dependsOn` only offers the values of the named control.
  for (const row of rows) {
    const source = row.field.dependsOn && rows.find((other) => other.field.name === row.field.dependsOn);
    if (source && row.control.refresh) {
      const sync = () => row.control.refresh(source.control.get());
      source.control.element.addEventListener("change", sync);
      sync();
    }
  }
  for (const row of rows) row.before = JSON.stringify(row.control.get());

  /** The values that were changed; for a new item, all that were filled in. */
  function values() {
    const sent = {};
    for (const { field, control, before } of rows) {
      const value = control.get();
      if (value === undefined) continue;
      if (item ? JSON.stringify(value) !== before : value !== null) sent[field.name] = value;
    }
    return sent;
  }

  /** Problems look like `backends.gpu-1.slots: must be at least 1`. */
  function showProblems(error) {
    const id = item?.id ?? item?.name ?? values().id;
    const rest = [];
    for (const problem of error.problems?.length ? error.problems : [error.message]) {
      const [, field, text] = problem.match(/^\S*?([a-z0-9_]+)(?:\[\d+\])?: (.*)$/s) ?? [];
      const row = rows.find((r) => r.field.name === field);
      // A change can also break another entry, which then has to be named.
      const isOwn = !id || problem.split(": ")[0].includes(`.${id}.`) || !problem.includes(".");
      if (row && isOwn) row.problem.textContent = text;
      else rest.push(problem);
    }
    general.replaceChildren(...rest.map((text) => message("error", text)));
    element.querySelector(".problem:not(:empty)")?.scrollIntoView({ block: "nearest" });
  }

  async function run(action) {
    for (const { problem } of rows) problem.textContent = "";
    general.replaceChildren();
    const buttons = element.querySelectorAll("button");
    for (const button of buttons) button.disabled = true;
    try {
      await action();
    } catch (error) {
      showProblems(error);
    }
    for (const button of buttons) button.disabled = false;
  }

  const element = h("form", { class: "fields", onsubmit: (event) => {
    event.preventDefault();
    run(() => save(values()));
  } },
    rows.map((row) => row.element), general,
    h("div", { class: "buttons" }, h("button", { class: "primary" }, submit ?? "Save"),
      cancel && h("button", { type: "button", onclick: cancel }, "Cancel")));
  return element;
}

/** Where an entry comes from. */
export function source(origin) {
  if (!origin?.in_yaml) return h("span", { class: "badge" }, "added here");
  if (!origin.overridden.length) return h("span", { class: "badge" }, "YAML");
  return h("span", { class: "badge changed", title: `Changed: ${origin.overridden.join(", ")}` }, "YAML, changed");
}
