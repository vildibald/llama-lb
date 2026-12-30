import { h } from "../dom.js";

/** Where this server is, without the `/admin/` part the page is under. */
export function serverOrigin() {
  let path = location.pathname.replace(/\/$/, "");
  if (path.endsWith("/index.html")) path = path.slice(0, -"/index.html".length);
  if (path.endsWith("/admin")) path = path.slice(0, -"/admin".length);
  return location.origin + path;
}

/**
 * A warning for pages served over plain HTTP from a non-loopback host: the
 * server refuses install scripts there (it would send the key in cleartext),
 * and a keyed command would already have crossed the network. Returns null
 * when the page is on HTTPS or on this machine.
 */
export function plainHttpWarning() {
  if (location.protocol !== "http:") return null;
  const host = location.hostname;
  if (host === "localhost" || host === "127.0.0.1" || host === "::1" || host.endsWith(".localhost")) return null;
  return h("p", { class: "warning" }, "This page is on plain HTTP. Install commands are refused over plain HTTP from other machines; set server.public_url to an https:// URL (or put the proxy in server.trusted_proxies and send X-Forwarded-Proto) before copying them.");
}

/** A command the user can copy, with a button that does it. */
export function commandRow(command, label) {
  const input = h("input", { value: command, readonly: true, "aria-label": label, onfocus: () => input.select() });
  const copy = h("button", { type: "button", onclick: async () => {
    input.select();
    try {
      await navigator.clipboard.writeText(command);
      copy.textContent = "Copied";
    } catch {
      copy.textContent = "Press Ctrl+C";
    }
  } }, "Copy");
  return h("div", { class: "row" }, input, copy);
}

/**
 * The one-command setups for opencode and omp. With a key, the command
 * carries it and the server writes it into the tool's configuration. Without
 * one, the downloaded script finds the key in the local opencode or omp
 * configuration instead.
 */
export function installCommands(key) {
  const origin = serverOrigin();
  // Inside single quotes in the copied command: a quote in the key would
  // break out of the header, so escape it the shell way.
  const auth = key ? ` -H 'Authorization: Bearer ${key.replaceAll("'", "'\\''")}'` : "";
  return [
    { tool: "opencode", command: `curl -fsSL${auth} ${origin}/install/opencode | bash` },
    { tool: "omp", command: `curl -fsSL${auth} ${origin}/install/omp | sh` },
  ];
}

/**
 * One panel below the key list with the keyless commands. They are not
 * tied to any one key: the downloaded script uses the first working key
 * it finds in the local configuration, which may be a different one. To
 * set up with a specific key, create a new key and use its command.
 */
export function installPanel() {
  const warning = plainHttpWarning();
  return h("section", { class: "card" },
    h("h2", {}, "Set up opencode or omp on another machine"),
    ...(warning ? [warning] : []),
    h("p", {}, "Run one of these on a machine that already has a llama-lb key in its opencode or omp configuration. It uses the first working key it finds there and writes the llama-lb provider into the tool's configuration."),
    h("div", { class: "stack" },
      ...installCommands().map(({ tool, command }) => commandRow(command, `Install ${tool} with a local key`))));
}
