# Images

llama-lb passes image requests to backends that make pictures, mainly [Radiance](https://codeberg.org/StillDeadcode/radiance). Any engine with OpenAI's image endpoints works.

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
```

Set `api` to `[images]`. Without it, a backend counts as a text model and gets chats.

| Endpoint | |
|---|---|
| `POST /v1/images/generations` | text to image |
| `POST /v1/images/edits` | edits, references and masks; also upscalers |
| `POST /v1/images/mask` | cuts out the subject, Radiance only |
| `GET /v1/loras?model=` | adapters of a model, Radiance only |

Bodies are JSON or forms, and only `model` is changed. The other fields are described in OpenAI's documentation and in that of the engine. The Messages API of Anthropic has no image output, so Anthropic clients use the same endpoints. They can send their key as `x-api-key`.

With `engine: radiance`, `/v1/models` lists the `capabilities` of image models, such as sizes and steps. They are read with the health checks, and are missing while Radiance does not know them itself.

## Routing

A request takes one slot until its answer is complete, however many pictures it asks for. Slots, retries and waiting work as for text, see [routing.md](routing.md), with two differences:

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
