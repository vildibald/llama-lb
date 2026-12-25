# Images and videos

llama-lb passes image and video requests to backends that make them, mainly [Radiance](https://codeberg.org/StillDeadcode/radiance). Any engine with OpenAI's image or video endpoints works.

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

Bodies are JSON or forms, and only `model` is changed. The other fields are described in OpenAI's documentation and in that of the engine. The Messages API of Anthropic has no image or video output, so Anthropic clients use the same endpoints. They can send their key as `x-api-key`.

With `engine: radiance`, `/v1/models` lists the `capabilities` of these models, such as sizes and steps. They are read with the health checks, and are missing while Radiance does not know them itself.

## Videos

The answer to `POST /v1/videos` comes at once, and the backend renders for minutes. llama-lb asks it for the state every two seconds. The video keeps its slot until it is completed, has failed or is deleted, and the request log shows the whole time.

- Only the API key that started a video can see, download or delete it.
- After a restart, llama-lb goes on with the running videos.
- A video fails with the code `backend_lost` when its backend restarts or cannot be reached for five minutes.
- A video is not started twice: when the connection breaks after the request was sent, the client gets an error.
- llama-lb does not keep the files. Radiance deletes them after an hour, and keeps at most 32.

## Routing

An image request takes one slot until its answer is complete, however many pictures it asks for. Slots, retries and waiting work as for text, see [routing.md](routing.md), with two differences:

- Another model is used only if the model's `fallback_order` names it, because sizes, steps and adapters fit one model only.
- OpenRouter is not used.

## Limits

- `server.max_body_mb` is 32 by default. Raise it for edits with several large pictures.
- `server.request_timeout_secs` is 600 by default. An answer without streaming is silent until the picture is done, so raise it if loading the model and rendering can take longer.
- Slots are counted per backend. When one Radiance process swaps several models on the same GPU, llama-lb does not know that, and requests for them wait for each other in Radiance.

## ComfyUI

Radiance comes with nodes for ComfyUI, in `integrations/comfyui/ComfyUI-Radiance`. Set their `server_url` to llama-lb, with an API key as the password; the username does not matter:

```
http://comfyui:llb_…@llama-lb.example:8080
```

ComfyUI saves this URL, with the key, in workflows and in the metadata of pictures. Everyone who gets such a file can read the key. So create a key only for this, with nothing but the needed models in `models` and with a `max_slots`, and use HTTPS outside of a trusted network.
