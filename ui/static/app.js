import { api, SIGNED_OUT } from "./api.js";
import { apiDocs, h, message } from "./dom.js";
import { account } from "./pages/account.js";
import { backends } from "./pages/backends.js";
import { dashboard } from "./pages/dashboard.js";
import { keys } from "./pages/keys.js";
import { login } from "./pages/login.js";
import { logs } from "./pages/logs.js";
import { models } from "./pages/models.js";
import { openrouter } from "./pages/openrouter.js";
import { mcpServers } from "./pages/mcp-servers.js";
import { myKeys } from "./pages/my-keys.js";
import { performance } from "./pages/performance.js";
import { settings } from "./pages/settings.js";
import { slotUsage } from "./pages/slots.js";
import { usage } from "./pages/usage.js";
import { users } from "./pages/users.js";
import { ssoError } from "./sso-error.js";

/** Pages by the first part of the URL's hash. The rest of it are their parameters.
 * They are for admins, unless `roles` says otherwise. */
const PAGES = {
  dashboard: { title: "Dashboard", render: dashboard },
  performance: { title: "Performance", render: performance },
  slots: { title: "Slot usage", render: slotUsage },
  backends: { title: "Backends", render: backends },
  models: { title: "Models", render: models },
  keys: { title: "API keys", render: keys },
  users: { title: "Users", render: users },
  "my-keys": { title: "My keys", render: myKeys, roles: ["admin", "standard"] },
  usage: { title: "Usage", render: usage, roles: ["standard"] },
  openrouter: { title: "OpenRouter", render: openrouter },
  "mcp-servers": { title: "MCP servers", render: mcpServers },
  logs: { title: "Request log", render: logs },
  settings: { title: "Settings", render: settings },
  account: { title: "Account", render: account, roles: ["admin", "standard"] },
};

const root = document.getElementById("app");
let user = null;
let leave = new AbortController();

/** The pages of the user's role. The first one is where they start. */
const pages = () => Object.entries(PAGES).filter(([, { roles = ["admin"] }]) => roles.includes(user.role));

/** The page and its parameters, from a hash such as `#logs?status=error`. */
function location_() {
  const [name, params] = location.hash.slice(1).split("?");
  const allowed = pages().map(([id]) => id);
  return { name: allowed.includes(name) ? name : allowed[0], params: new URLSearchParams(params) };
}

/** Everything a page started ends through its signal when another page opens. */
function nextPage() {
  leave.abort();
  leave = new AbortController();
  return leave.signal;
}

function show() {
  if (!user) return;
  const { name, params } = location_();
  const page = PAGES[name];
  const signal = nextPage();
  document.title = `${page.title} · llama-lb`;
  const main = h("main", { id: "main", tabindex: "-1" }, h("h1", {}, page.title), ssoError());
  const links = pages().map(([id, { title }]) =>
    h("a", { href: `#${id}`, "aria-current": id === name ? "page" : null }, title));
  root.replaceChildren(
    h("header", {},
      h("a", { class: "brand", href: `#${pages()[0][0]}` }, "llama-lb"),
      h("nav", { "aria-label": "Pages" }, links),
      apiDocs(),
      h("span", { class: "user" }, user.username)),
    main,
  );
  const context = {
    params,
    signal,
    user,
    /** Keeps filters in the URL without opening the page again. */
    remember(values) {
      const set = Object.entries(values).filter(([, value]) => value);
      const search = new URLSearchParams(set).toString();
      history.replaceState(null, "", `#${name}${search ? `?${search}` : ""}`);
    },
  };
  Promise.resolve(page.render(main, context)).catch((error) => {
    if (!signal.aborted) main.append(message("error", error.message));
  });
}

function showLogin(note) {
  user = null;
  nextPage();
  document.title = "Log in · llama-lb";
  root.replaceChildren(login(start, note));
}

async function start() {
  try {
    user = await api("me");
    show();
  } catch (error) {
    if (error.status !== 401) showLogin(error.message);
    else if (!root.childElementCount) showLogin();
    throw error;
  }
}

window.addEventListener("hashchange", show);
window.addEventListener(SIGNED_OUT, () => {
  if (user) showLogin("Your session has ended.");
});
start().catch(() => {});
