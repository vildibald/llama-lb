import { api } from "../api.js";
import { h, time } from "../dom.js";
import { entries } from "../entries.js";
import { choices, limitFields, modelsCell, stateCell } from "./keys.js";

const ROLES = [["standard", "Standard: issues own API keys"], ["admin", "Admin: manages everything"]];

export function users(main, context) {
  main.append(h("p", { class: "muted" }, "Standard users issue their own API keys, within the limits set here. The limits do not apply to admins."));
  const isMe = (user) => user.id === context.user.id;

  async function password(user, { say }) {
    const fresh = prompt(`New password for ${user.username}, at least 12 characters:`);
    if (!fresh) return;
    try {
      await api(`users/${user.id}/password`, { method: "POST", body: { password: fresh } });
      say("info", `The password of ${user.username} was changed, and their sessions have ended.`);
    } catch (error) {
      say("error", error.message);
    }
  }

  /** Kept, so that the list of accounts stays while the users above are reloaded. */
  let sync = null;

  return entries(main, context, {
    path: "users",
    id: "id",
    label: (user) => user.username,
    noun: "user",
    ownOnly: true,
    removal: (name) => `Delete ${name} and all their API keys for good?`,
    load: choices,
    columns: [
      { title: "Username", cell: (u) => u.username },
      { title: "Role", cell: (u) => (u.role === "admin" ? "Admin" : "Standard") },
      { title: "Login", cell: (u) => (u.sso ? "Single sign-on" : "Password") },
      { title: "API keys", cell: (u) => String(u.keys) },
      { title: "Models", cell: (u) => (u.role === "admin" ? "all" : modelsCell(u)) },
      { title: "Last login", cell: (u) => time(u.last_login_at) },
      { title: "State", cell: stateCell },
    ],
    fields: (data, user) => [
      { name: "username", label: "Username", type: "text", required: true, createOnly: true },
      { name: "password", label: "Password, at least 12 characters", type: "secret", required: true, minlength: 12, createOnly: true, hint: context.user.rauthy ? "Rauthy asks for 14 characters with upper case, lower case and a digit." : "The user can change it on the account page." },
      ...(context.user.rauthy ? [{ name: "email", label: "Email for single sign-on", type: "text", createOnly: true, hint: "Filled in: the account is created in Rauthy too, and the user logs in there. Empty: a password user." }] : []),
      // The single sign-on would set it again at the next login.
      ...(user?.sso ? [] : [{ name: "role", label: "Role", type: "select", options: ROLES, initial: "standard" }]),
      ...limitFields(data, { slots: "How many local slots all keys of the user may hold together.", space: "For the files of all keys of the user together." }),
    ],
    actions: (user, tools) => (isMe(user) || user.sso ? [] : [["Set password", () => password(user, tools)]]),
    created: ({ username }) => h("p", { class: "message info", role: "status" }, `${username} was created and can log in on this page.`),
    more: (data, tools) => (context.user.rauthy ? (sync ??= syncCard(tools)) : null),
  });
}

/** Accounts at Rauthy that have no user here, to add them. */
function syncCard({ reload, say }) {
  const result = h("div", { class: "stack" });
  const button = h("button", { type: "button", onclick: run }, "Sync with Rauthy");

  async function run() {
    button.disabled = true;
    try {
      const { accounts, updated, problems } = await api("users/sync", { method: "POST" });
      result.replaceChildren(
        updated.length ? h("p", {}, `New role from Rauthy: ${updated.join(", ")}`) : "",
        ...problems.map((text) => h("p", { class: "message warning" }, text)),
        accounts.length
          ? h("div", { class: "scroll" }, h("table", {},
            h("thead", {}, h("tr", {}, ["Username", "Email", "Role", ""].map((title) => h("th", { scope: "col" }, title)))),
            h("tbody", {}, accounts.map(row))))
          : h("p", { class: "muted" }, "Every account in Rauthy has a user here."));
      await reload();
    } catch (error) {
      say("error", error.message);
    }
    button.disabled = false;
  }

  function row(account) {
    const role = h("select", { "aria-label": `Role of ${account.username}` }, ROLES.map(([value, text]) => h("option", { value }, text)));
    role.value = account.role ?? "standard";
    const add = h("button", { type: "button", "aria-label": `Add ${account.username}`, onclick: async () => {
      add.disabled = true;
      try {
        await api("users/import", { method: "POST", body: { id: account.id, role: role.value } });
        line.remove();
        await reload();
        say("info", `${account.username} was added. Give them API keys on the API keys page.`);
      } catch (error) {
        add.disabled = false;
        say("error", error.message);
      }
    } }, "Add");
    const line = h("tr", {},
      h("th", { scope: "row" }, account.username),
      h("td", {}, account.enabled ? account.email : `${account.email} (disabled)`),
      h("td", {}, role),
      h("td", { class: "actions" }, add));
    return line;
  }

  return h("section", { class: "card" }, h("h2", {}, "Single sign-on"),
    h("p", { class: "muted" }, "Takes over roles from Rauthy and lists the accounts that have no user here."),
    h("div", {}, button), result);
}
