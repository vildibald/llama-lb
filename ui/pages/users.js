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
      { name: "password", label: "Password, at least 12 characters", type: "secret", required: true, minlength: 12, createOnly: true, hint: "The user can change it on the account page." },
      // The single sign-on would set it again at the next login.
      ...(user?.sso ? [] : [{ name: "role", label: "Role", type: "select", options: ROLES, initial: "standard" }]),
      ...limitFields(data, { slots: "How many local slots all keys of the user may hold together." }),
    ],
    actions: (user, tools) => (isMe(user) || user.sso ? [] : [["Set password", () => password(user, tools)]]),
    created: ({ username }) => h("p", { class: "message info", role: "status" }, `${username} was created and can log in on this page.`),
  });
}
