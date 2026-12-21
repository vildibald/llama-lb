import { api } from "../api.js";
import { h, message } from "../dom.js";

/** `done` loads the user and leaves this page. */
export function login(done, note) {
  const username = h("input", { id: "username", autocomplete: "username", required: true, autofocus: true });
  const password = h("input", { id: "password", type: "password", autocomplete: "current-password", required: true });
  const button = h("button", { class: "primary" }, "Log in");
  const result = h("div", {}, note ? message("info", note) : null);

  async function submit(event) {
    event.preventDefault();
    button.disabled = true;
    result.replaceChildren();
    try {
      await api("login", { method: "POST", body: { username: username.value, password: password.value } });
      await done();
    } catch (error) {
      // The login worked, but the browser did not keep the cookie.
      const lost = error.status === 401 && error.message === "not logged in";
      result.replaceChildren(message("error", lost
        ? "The browser refused the session cookie. Open this page over HTTPS or on localhost."
        : error.message));
      password.value = "";
      password.focus();
    } finally {
      button.disabled = false;
    }
  }

  return h("main", { class: "login" },
    h("h1", {}, "llama-lb"),
    h("form", { class: "card", onsubmit: submit },
      h("label", { for: "username" }, "Username"), username,
      h("label", { for: "password" }, "Password"), password,
      result, button));
}
