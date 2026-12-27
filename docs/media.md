# Images and videos

llama-lb passes image and video requests to backends that make them, mainly [Radiance](https://codeberg.org/StillDeadcode/radiance). Any engine with OpenAI's image or video endpoints works. For WanGP, which has none, llama-lb translates the requests, see [wan2gp.md](wan2gp.md).

```yaml
models:
  - name: qwen-image
backends:
  - id: img-1
    model: qwen-image
    base_url: http://10.0.0.21:8000
    engine: radiance
    api: [images]
    slots: 1
  - id: vid-1
    model: minimax-h3
    base_url: http://10.0.0.22:8000
    engine: radiance
    api: [videos]
    slots: 1
```

A backend that takes videos, such as a video upscaler, needs `input: [text, image, video]`, see [routing.md](routing.md#input-and-output).

Set `api` to `[images]` or `[videos]`, or to both for a model that serves both, such as an upscaler. Without it, a backend counts as a text model and gets chats. `minimax-h3` needs an entry in `models` too.

| Endpoint | |
|---|---|
| `POST /v1/images/generations` | text to image |
| `POST /v1/images/edits` | edits, references and masks; also upscalers |
| `POST /v1/images/mask` | cuts out the subject, Radiance only |
| `POST /v1/videos` | starts a video |
| `GET /v1/videos`, `GET /v1/videos/{id}` | state of the videos |
| `GET /v1/videos/{id}/content` | the file, or with `?variant=thumbnail` its first frame |
| `DELETE /v1/videos/{id}` | cancels or deletes a video |
| `GET /v1/loras?model=` | adapters of a model, Radiance only |

Bodies are JSON or forms, and only `model` is changed. The other fields are described in OpenAI's documentation and in that of the engine. The Messages API of Anthropic has no image or video output, so Anthropic clients use the same endpoints, with their key as `x-api-key`, or the [MCP server](mcp.md).

With `engine: radiance` or `wan2gp`, `/v1/models` lists the `capabilities` of these models, such as sizes and steps. They are read with the health checks, and are missing while the engine does not know them itself.

## Videos

The answer to `POST /v1/videos` comes at once, and the backend renders for minutes. llama-lb asks it for the state every two seconds. The video keeps its slot until it is completed, has failed or is deleted, and the request log shows the whole time.

- Only the API key that started a video can see, download or delete it.
- After a restart, llama-lb goes on with the running videos.
- A video fails with the code `backend_lost` when its backend restarts or cannot be reached for five minutes.
- A video is not started twice: when the connection breaks after the request was sent, the client gets an error.
- llama-lb does not keep the files. Radiance deletes them after an hour, and keeps at most 32.

## Images from video models

A video model can make pictures too: llama-lb lets it make its shortest video and answers `POST /v1/images/generations` with frames of it. Radiance and WanGP backends with `api: [videos]` do this without any setting.

- A model that can make a video of one frame gives **one picture**. Any other gives **five**, spread evenly over the video, with the first and the last frame.
- `n` from 1 to 5 asks for another number. `n: 1` gives the first frame, and is the only one possible for a model with single frames.
- The model always makes the whole shortest video, which is what a picture costs:

  | Radiance | shortest video | pictures |
  |---|---|---|
  | Wan 2.2 | 1 frame | 1 |
  | LTX-2.5 | 17 frames | 5 |
  | MiniMax-H3 | 124 frames, about 5 seconds | 5 |

- The other fields are those of the engine's video API, such as `seed` and `loras`. `output_format` can be `png` (default), `jpeg` or `webp`. `seconds` and `response_format: url` are refused.
- The five pictures of Radiance come from the compressed video, a single one from the engine's own first frame.
- Edits and masks need a real image model.
- The video is deleted when the pictures are done or the client leaves, and does not appear in `GET /v1/videos`. On WanGP it stays in the gallery.
- `output: [video]` on the backend turns it off. For other engines there are no such pictures.

## Routing

An image request takes one slot until its answer is complete, however many pictures it asks for. Slots, retries and waiting work as for text, see [routing.md](routing.md), with two differences:

- Another model is used only if the model's `fallback_order` names it, because sizes, steps and adapters fit one model only.
- OpenRouter is not used.

## Limits

- `server.max_body_mb` is 32 by default. Raise it for edits with several large pictures.
- `server.request_timeout_secs` is 600 by default. An answer without streaming is silent until the picture is done, so raise it if loading the model and rendering can take longer.
- Slots are counted per backend. When one Radiance process swaps several models on the same GPU, llama-lb does not know that, and requests for them wait for each other in Radiance.

## ComfyUI as a client

Radiance comes with nodes for ComfyUI, in `integrations/comfyui/ComfyUI-Radiance`. Set their `server_url` to llama-lb, with an API key as the password; the username does not matter:

```
http://comfyui:llb_…@llama-lb.example:8080
```

ComfyUI saves this URL, with the key, in workflows and in the metadata of pictures. Everyone who gets such a file can read the key. So create a key only for this, with nothing but the needed models in `models` and with a `max_slots`, and use HTTPS outside of a trusted network.

## ComfyUI servers

llama-lb can also share ComfyUI servers between clients of ComfyUI's API, such as scripts and Krita AI Diffusion:

```yaml
models:
  - name: comfy
backends:
  - id: comfy-1
    model: comfy
    base_url: http://10.0.0.23:8188
    engine: comfyui
    slots: 4
comfyui:
  allowed_paths: [/api/etn/]   # for Krita AI Diffusion
```

Clients use `http://llama-lb.example:8080/comfyui/comfy` as the address of the server, with an API key as Bearer token or as password. `comfy` is the name in `models`; it does not appear in `/v1/models`.

- **Slots:** a prompt holds a slot from when it is queued until it was executed. ComfyUI executes one prompt at a time, so `slots` is the length of its queue.
- **One server per session:** uploads and results exist only on the server that got them, so all requests of an API key go to the same server, also after a restart of llama-lb. It changes only when that server is down. A client that wants to use several servers sends a different `x-session-affinity` header for each.
- **Own prompts only:** queue, history and jobs show only the prompts of the API key. Clearing them and interrupting do not affect others. `front` and `number` are ignored, so nobody can jump the queue.
- **Known paths only:** prompts, queue, history, jobs, uploads, `/view`, `/ws` (also as `/api/ws`), and reading `/object_info`, `/models`, `/embeddings`, `/view_metadata`, `/system_stats` and `/features`. Everything else is refused with 403, above all ComfyUI-Manager, which can install software. `comfyui.allowed_paths` in the YAML file adds the beginnings of other paths, for custom nodes. They are passed on for all methods and without a check of the owner.

For clients of ComfyUI, llama-lb can also pass the work to [WanGP](wan2gp.md#comfyui).

The browser interface of ComfyUI is not available through llama-lb.

`make test-e2e-comfyui` tests most of this with a real ComfyUI: [what it covers](building.md#comfyui).

**API keys that share a server are not fully separated.** ComfyUI has one folder for all files, so a client that guesses a name can read or overwrite the files of others. A workflow can also do whatever the installed nodes allow. Give access only to people you trust with the server, or use a server and a model name for each group, and limit the keys with `models`.
