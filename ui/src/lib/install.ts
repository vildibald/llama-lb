/** Where the server is, without the `/admin/` part the page is under. */
export function serverOrigin(origin: string, pathname: string): string {
  let path = pathname.replace(/\/$/, "");
  if (path.endsWith("/index.html")) path = path.slice(0, -"/index.html".length);
  if (path.endsWith("/admin")) path = path.slice(0, -"/admin".length);
  return origin + path;
}

/**
 * The one-command setups for opencode and omp. With a key, the command carries it and the server
 * writes it into the tool's configuration. Without one, the downloaded script finds the key in the
 * local opencode or omp configuration instead.
 */
export function installCommands(origin: string, key?: string) {
  // Inside single quotes in the copied command: a quote in the key would break out of the header,
  // so escape it the shell way.
  const auth = key
    ? ` -H 'Authorization: Bearer ${key.replaceAll("'", "'\\''")}'`
    : "";
  return [
    {
      tool: "opencode",
      command: `curl -fsSL${auth} ${origin}/install/opencode | bash`,
    },
    { tool: "omp", command: `curl -fsSL${auth} ${origin}/install/omp | sh` },
  ];
}

/**
 * Whether a page is served over plain HTTP from another machine: the server refuses install
 * scripts there, and a keyed command would already have crossed the network.
 */
export function isPlainHttp(protocol: string, host: string): boolean {
  if (protocol !== "http:") return false;
  return !(
    host === "localhost" ||
    host === "127.0.0.1" ||
    host === "::1" ||
    host.endsWith(".localhost")
  );
}
