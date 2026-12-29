# MCP server

At `/mcp`, llama-lb offers its [image and video models](media.md) as tools to Claude Code and other clients of the Model Context Protocol. It uses streamable HTTP without sessions, and the same API keys as everything else.:

```sh
claude mcp add --transport http llama-lb https://llama-lb.example/mcp --header "x-api-key: llb_…"
```

For the opposite, models that call the tools of other servers, see [mcp-servers.md](mcp-servers.md).

| Tool | |
|---|---|
| `list_media_models` | the image and video models of the API key, with their limits |
| `generate_image` | makes up to four pictures, or [five from a video model](media.md#images-from-video-models) if no number is given; shows them and returns an id and a link for each |
| `edit_image` | the same from pictures, given by their ids |
| `create_upload` | an id and a `curl` command, with which the agent uploads a local file |
| `generate_video` | starts a video and returns its id |
| `get_video` | waits up to 50 seconds, then returns the progress or a link |
| `cancel_video` | cancels or deletes a video |

The tools take slots, follow the limits of the API key and appear in the request log like other requests. A key with restricted [scopes](configuration.md) needs `mcp`, which is enough for all tools.

- Pictures are kept in memory for an hour, 256 MB in total; then the oldest go first. A restart deletes them. Only the API key that made or uploaded a picture can use its id.
- Links work without the API key, so whoever has one can open it. They end after an hour, or when the key is disabled or expires. A link to a video also ends when Radiance deletes the video.
- Links start with the address the client used. Set `server.public_url` if that is wrong, for example `https://example.com/llm` when a reverse proxy removes a path. The proxy should send `Host` and `X-Forwarded-Proto`.
- A picture that takes longer than the client's timeout is lost. In Claude Code, raise `MCP_TOOL_TIMEOUT` (in milliseconds) for slow models.
