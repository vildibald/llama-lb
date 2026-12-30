import { api, SIGNED_OUT } from "../api.js";
import { h, message, time } from "../dom.js";
import { moveCard } from "./move.js";

export function account(main, { user }) {
  const current = h("input", { id: "current", type: "password", autocomplete: "current-password", required: true });
  const fresh = h("input", { id: "new", type: "password", autocomplete: "new-password", required: true, minlength: 12 });
  const again = h("input", { id: "again", type: "password", autocomplete: "new-password", required: true });
  const result = h("div", {});

  async function change(event) {
    event.preventDefault();
    if (fresh.value !== again.value) {
      result.replaceChildren(message("error", "The new passwords differ."));
      return;
    }
    try {
      await api("password", { method: "POST", body: { current: current.value, new: fresh.value } });
      event.target.reset();
      result.replaceChildren(message("info", "Password changed. Your other sessions have ended."));
    } catch (error) {
      result.replaceChildren(message("error", error.message));
    }
  }

  async function logout() {
    await api("logout", { method: "POST" });
    window.dispatchEvent(new Event(SIGNED_OUT));
  }

  main.append(
    h("p", {}, `Logged in as ${user.username}. Last login: ${time(user.last_login_at)}. `,
      h("button", { type: "button", onclick: logout }, "Log out")),
    user.sso ? h("p", { class: "muted" }, "Your password and your role are set at the single sign-on.") : h("form", { class: "card narrow", onsubmit: change },
      h("h2", {}, "Change password"),
      h("label", { for: "current" }, "Current password"), current,
      h("label", { for: "new" }, "New password, at least 12 characters"), fresh,
      h("label", { for: "again" }, "New password again"), again,
      result, h("button", { class: "primary" }, "Change password")),
    user.can_connect ? moveCard(user, { done: () => location.reload() }) : "",
  );
}
