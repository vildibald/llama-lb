# MCP servers as tools

With the `mcp` tool of the [Responses API](responses.md), a client names an MCP server, and the provider calls its tools. Local engines cannot do that, so llama-lb does it for them, with servers that you have set up. Without any, nothing changes. This is not [llama-lb's own MCP server](mcp.md), which offers pictures and videos to agents.

**Models act on what tools return, and that can be text of strangers** (prompt injection). Clients decide with `require_approval` which calls a person has to approve, and with `never`, there is nobody who checks. So only allow keys the servers they need, and limit servers to harmless tools with `allowed_tools` if you do not trust the clients to ask.

## Setting up a server

1. Add it on the MCP servers page of the admin UI, where a test shows its tools, or in the config:

   ```yaml
   mcp_servers:
     - id: wiki
       url: http://10.0.0.5:8000/mcp
       api_key: ${WIKI_TOKEN}
   ```

   | Setting | Default | |
   |---|---|---|
   | `id` | required | short name; clients can use it as `server_label` |
   | `url` | required | address of the Streamable HTTP endpoint; the older SSE transport is not supported |
   | `api_key` | none | sent as `Authorization: Bearer …` |
   | `allowed_tools` | `["*"]` | names of the tools that may be called |
   | `timeout_secs` | 60 | for connecting, for listing the tools, and for every call |
   | `enabled` | `true` | |

2. Allow the API key to use it: `mcp_servers: [wiki]`, or `["*"]` for all, on the API keys page or in the config. By default, a key may use none. For a key of a standard user, the limits of the user need it too.

Try it with the key:

```sh
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"model": "default", "input": "What does the wiki say about llamas?", "tools": [{"type": "mcp", "server_label": "wiki", "require_approval": "never"}]}'
```

The output has an `mcp_list_tools` item, and an `mcp_call` for every call.

## Which server is used

With `server_url`, the one with exactly this address; `server_label` is then any name. Without it, the one whose id is the `server_label`. llama-lb never connects to other addresses, and there are no connectors (`connector_id`).

If there is no such server or the key may not use it, backends with an own Responses API get the request unchanged, and others answer 400. A backend with `responses` but not `openai`, and OpenRouter, always get it unchanged. So a key with `openrouter_fallback` can still use other servers there, and **credentials in the request are then sent to OpenRouter**.

## Approvals

As with OpenAI, every call needs an approval unless the client says otherwise. The response then ends with an `mcp_approval_request`, and the client answers in the next one:

```json
{
  "model": "default",
  "previous_response_id": "resp_…",
  "input": [{"type": "mcp_approval_response", "approval_request_id": "mcpr_…", "approve": true}],
  "tools": [{"type": "mcp", "server_label": "wiki"}]
}
```

The call is run before the model goes on. If `approve` is `false`, the model is told so, with the `reason` if there is one. Without stored responses, send all items of the output back in `input`, before the approval.

`require_approval` can be `always`, `never`, or an object with the filters `always` and `never`, which have `tool_names`, `read_only` or both. A tool in neither of them needs an approval. `read_only` believes what the server says about its tools.

An approval counts for one call. But if the request fails after that call, there is no response that says it was run, so **sending the same request again runs it again**.

## Credentials of clients

If people have accounts of their own at a server, the client sends `authorization` (a token) or `headers` in the tool. They replace the `api_key` of the config. llama-lb does not store, return or log them, so they have to be sent with every request.

## How it works

- **Listing:** the tools are listed before the model is asked. The next requests use the `mcp_list_tools` of the history, so a server that has got new tools is only noticed in a new conversation. The `allowed_tools` of the config and of the client are checked again for every call.
- **Names:** the model sees functions named `server_label__tool`.
- **Calls** run one after the other, while the text model keeps its slot. One response can have as many as the smaller of `max_tool_calls` and 32. After that, the model is told to answer with what it knows.
- **Results:** the model gets their text, up to 64 KiB for each call. Pictures and other content are only mentioned.
- **Not twice:** once a tool was called, an error of the text backend ends the request, and no other backend or OpenRouter is tried.
- **Backends:** all with `openai` in their `api` list, also those with an own Responses API.

## When something fails

If the tools cannot be listed, the request gets a 502 that names the `server_label`. If a call fails, its item has the status `failed` and an `error`, the model is told, and the response goes on. Clients do not see internal addresses; the log of llama-lb and the test in the admin UI have the details.
