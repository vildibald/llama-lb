import { api } from "../api.js";
import { duration, h, status } from "../dom.js";
import { entries } from "../entries.js";

export function mcpServers(main, context) {
  main.append(h("p", { class: "muted" }, "Models may call the tools of these servers through the mcp tool of Responses. Every API key has to be allowed to use a server."));
  return entries(main, context, {
    path: "mcp-servers",
    kind: "mcp_server",
    id: "id",
    noun: "MCP server",
    columns: [
      { title: "Server", cell: (s) => s.id },
      { title: "Address", cell: (s) => s.url },
      { title: "Token", cell: (s) => s.api_key ?? "none" },
      { title: "Tools", cell: (s) => (s.allowed_tools.includes("*") ? "all" : s.allowed_tools.join(", ") || "none") },
      { title: "State", cell: (s) => (s.enabled ? status("good", "Enabled") : status("neutral", "Disabled")) },
    ],
    fields: () => [
      { name: "id", label: "Id", type: "text", required: true, createOnly: true, hint: "A short name, which clients can use as server_label. It cannot be changed later." },
      { name: "url", label: "Address", type: "text", required: true, placeholder: "http://10.0.0.5:8000/mcp", hint: "Of the Streamable HTTP endpoint. Clients can also name the server by this address." },
      { name: "api_key", label: "Token", type: "secret", hint: "Sent as bearer token, unless a client brings credentials of its own." },
      { name: "allowed_tools", label: "Allowed tools", type: "list", initial: ["*"], hint: "Names separated by commas; * allows all. The test shows the names." },
      { name: "timeout_secs", label: "Timeout in seconds", type: "number", min: 1, initial: 60, hint: "For connecting, listing the tools and every call." },
      { name: "enabled", label: "Enabled", type: "check", text: "May be used", initial: true },
    ],
    actions: ({ id }, { say }) => [["Test", async () => {
      say("info", `Connecting to ${id}…`);
      try {
        const result = await api(`mcp-servers/${encodeURIComponent(id)}/test`, { method: "POST" });
        if (result.ok) say("info", `${id} answered in ${duration(result.duration_ms)}. Its tools: ${result.tools.join(", ") || "none"}.`);
        else say("error", `${id} does not work: ${result.message}`);
      } catch (error) {
        say("error", error.message);
      }
    }]],
  });
}
