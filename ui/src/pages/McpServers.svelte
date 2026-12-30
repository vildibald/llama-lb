<script lang="ts">
  import Entries, { type Tools } from "../components/Entries.svelte";
  import Status from "../components/Status.svelte";
  import { api, explain } from "../lib/api.ts";
  import type { Field } from "../lib/fields.ts";
  import { duration } from "../lib/format.ts";
  import type { McpServer } from "../lib/types.ts";

  function actions(
    { id }: McpServer,
    _: unknown,
    { say }: Tools,
  ): [string, () => void][] {
    const run = async () => {
      say("info", `Connecting to ${id}…`);
      try {
        const result = await api<{
          ok: boolean;
          tools: string[];
          duration_ms: number;
          message: string;
        }>(`mcp-servers/${encodeURIComponent(id)}/test`, { method: "POST" });
        if (result.ok) {
          say(
            "info",
            `${id} answered in ${duration(result.duration_ms)}. Its tools: ${result.tools.join(", ") || "none"}.`,
          );
        } else say("error", `${id} does not work: ${result.message}`);
      } catch (error) {
        say("error", explain(error));
      }
    };
    return [["Test", () => void run()]];
  }

  const fields = (): Field[] => [
    {
      name: "id",
      label: "Id",
      type: "text",
      required: true,
      createOnly: true,
      hint: "A short name, which clients can use as server_label. It cannot be changed later.",
    },
    {
      name: "url",
      label: "Address",
      type: "text",
      required: true,
      placeholder: "http://10.0.0.5:8000/mcp",
      hint: "Of the Streamable HTTP endpoint. Clients can also name the server by this address.",
    },
    {
      name: "api_key",
      label: "Token",
      type: "secret",
      hint: "Sent as bearer token, unless a client brings credentials of its own.",
    },
    {
      name: "allowed_tools",
      label: "Allowed tools",
      type: "list",
      initial: ["*"],
      hint: "Names separated by commas; * allows all. The test shows the names.",
    },
    {
      name: "timeout_secs",
      label: "Timeout in seconds",
      type: "number",
      min: 1,
      initial: 60,
      hint: "For connecting, listing the tools and every call.",
    },
    {
      name: "enabled",
      label: "Enabled",
      type: "check",
      text: "May be used",
      initial: true,
    },
  ];
</script>

<p class="muted">
  Models may call the tools of these servers through the mcp tool of Responses.
  Every API key has to be allowed to use a server.
</p>
<Entries
  path="mcp-servers"
  kind="mcp_server"
  noun="MCP server"
  titles={["Server", "Address", "Token", "Tools", "State"]}
  {actions}
  {fields}
>
  {#snippet cells(server: McpServer)}
    <th scope="row">{server.id}</th>
    <td>{server.url}</td>
    <td>{server.api_key ?? "none"}</td>
    <td>
      {server.allowed_tools.includes("*")
        ? "all"
        : server.allowed_tools.join(", ") || "none"}
    </td>
    <td>
      <Status
        kind={server.enabled ? "good" : "neutral"}
        text={server.enabled ? "Enabled" : "Disabled"}
      />
    </td>
  {/snippet}
</Entries>
