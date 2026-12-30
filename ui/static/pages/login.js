import { api } from "../api.js";
import { h, message } from "../dom.js";
import { ssoError } from "../sso-error.js";
import { moveCard } from "./move.js";

/**
 * Makes the browser remember the key for the usage page, as if it had asked for it. If it does not,
 * it asks on that page. Unlike in a link, the key does not get into the history.
 */
function rememberKey(url, name, key) {
  return new Promise((resolve) => {
    const request = new XMLHttpRequest();
    // A colon would end the username, which does not matter there.
    request.open("GET", url, true, name.replaceAll(":", " "), key);
    request.onloadend = resolve;
    request.send();
  });
}

/** `done` loads the user and leaves this page. */
export function login(done, note) {
  const username = h("input", { id: "username", autocomplete: "username", required: true, autofocus: true });
  const password = h("input", { id: "password", type: "password", autocomplete: "current-password", required: true });
  const button = h("button", { class: "primary" }, "Log in");
  const result = h("div", {}, ssoError() ?? (note ? message("info", note) : null));
  const sso = h("div", {});
  const page = h("main", { class: "login" });

  async function submit(event) {
    event.preventDefault();
    button.disabled = true;
    result.replaceChildren();
    try {
      const answer = await api("login", { method: "POST", body: { username: username.value, password: password.value } });
      if (answer.redirect) {
        await rememberKey(answer.redirect, username.value, password.value);
        location.assign(answer.redirect);
        return;
      }
      const user = await api("me");
      if (user.can_move) {
        page.replaceChildren(h("h1", {}, "llama-lb"), moveCard(user, { known: password.value, done, later: done }));
        page.querySelector("input").focus();
        return;
      }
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

  // Without an answer there is only the form, which then shows what is wrong.
  api("login-options").then(({ sso: name }) => {
    if (!name) return;
    sso.replaceChildren(h("section", { class: "card" },
      h("button", { type: "button", class: "primary", onclick: () => location.assign("api/oidc-login") }, name)));
    button.classList.remove("primary");
  }).catch(() => {});

  page.append(
    h("h1", {}, "llama-lb"), sso,
    h("form", { class: "card", onsubmit: submit },
      h("label", { for: "username" }, "Username"), username,
      h("label", { for: "password" }, "Password"), password,
      result, button,
      h("p", { class: "hint" }, "With an API key: its name as the username, and the key as the password.")));
  return page;
}
