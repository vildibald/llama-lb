import { api } from "../api.js";
import { h, message } from "../dom.js";

/** Sends the browser to the provider, to use an account there from now on. */
const connect = () => location.assign("api/oidc-login?connect=1");

/**
 * Moves a user with a password to the single sign-on.
 * - `known`: the password, right after a login with it
 * - `done`: called after the move
 * - `later`: called when the user does not want to move now; without it, there is no such button
 */
export function moveCard(user, { known, done, later }) {
  const title = h("h2", {}, "Move to single sign-on");
  const note = h("p", {}, "From then on, you log in there and your password here stops working. Your API keys stay as they are.");
  const existing = h("p", { class: "hint" }, "Have an account there already? ",
    h("button", { type: "button", onclick: connect }, "Connect it"));
  const skip = later && h("button", { type: "button", onclick: later }, "Later");
  if (!user.can_move) return h("section", { class: "card narrow" }, title, note, existing, skip);

  const email = h("input", { id: "move-email", type: "email", autocomplete: "email", required: true });
  const current = h("input", { id: "move-current", type: "password", autocomplete: "current-password", required: true, value: known ?? "" });
  const fresh = h("input", { id: "move-new", type: "password", autocomplete: "new-password" });
  const button = h("button", { class: "primary" }, "Move");
  const result = h("div", { "aria-live": "polite" });

  async function submit(event) {
    event.preventDefault();
    button.disabled = true;
    result.replaceChildren();
    try {
      await api("move", { method: "POST", body: { email: email.value, current: current.value, new: fresh.value || undefined } });
      await done();
    } catch (error) {
      result.replaceChildren(message("error", error.message));
    } finally {
      button.disabled = false;
    }
  }

  return h("form", { class: "card narrow", onsubmit: submit },
    title, note,
    h("label", { for: "move-email" }, "Email, which is your username there"), email,
    known ? null : [h("label", { for: "move-current" }, "Current password"), current],
    h("label", { for: "move-new" }, "New password, if you want another one"), fresh,
    result, button, " ", skip, existing);
}
