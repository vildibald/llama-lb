/** Why the login at the provider failed, by the code in the URL. */
const SSO_ERRORS: Record<string, string> = {
  unavailable: "The single sign-on cannot be reached right now.",
  failed:
    "The single sign-on failed. Try again; if that does not help, an admin finds the reason in the server log.",
  expired:
    "The login took too long, or it began in another browser. Try again.",
  "no-role":
    "Your account has no access to llama-lb. An admin has to give it a role at the single sign-on.",
  "name-taken":
    "There is a user with your name here already. If that is you, log in with your password below once, and then connect your account.",
  "bad-name": "Your account needs a username without spaces.",
  disabled: "Your user is disabled.",
  "account-taken": "This account belongs to another user already.",
  "not-logged-in": "Your session has ended. Log in with your password first.",
};

/** The error that the browser came back from the provider with, once: a reload does not show it again. */
export function takeSsoError(): string | null {
  const code = new URLSearchParams(location.search).get("sso_error");
  if (code === null) return null;
  history.replaceState(null, "", location.pathname + location.hash);
  return SSO_ERRORS[code] ?? SSO_ERRORS["failed"]!;
}
