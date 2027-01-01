# Images and videos

llama-lb passes image and video requests to backends that make them, mainly [Radiance](https://codeberg.org/StillDeadcode/radiance). Any engine with OpenAI's image or video endpoints works. For WanGP, which has none, llama-lb translates the requests, see [wan2gp.md](wan2gp.md). ComfyUI executes [workflows of yours](#openai-requests-on-comfyui) for them.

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

Bodies are JSON or forms, and only `model` is changed. The other fields are described in OpenAI's documentation and in that of the engine. The Messages API of Anthropic has no image or video output, so Anthropic clients use the same endpoints, with their key as `x-api-key`, or the [MCP server](mcp.md). Text models can make pictures with the [`image_generation` tool](responses.md#image-generation) of the Responses API.

With `engine: radiance` or `wan2gp`, `/v1/models` lists the `capabilities` of these models, such as sizes and steps. They are read with the health checks, and are missing while the engine does not know them itself. For ComfyUI, they follow from the workflows.

A **mask** is a picture of the same size as the one to edit. What is transparent in it may change, and the rest stays, as with OpenAI. `"mask": true` in the `capabilities` says that a model takes one.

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

### OpenAI requests on ComfyUI

With `workflows`, a ComfyUI server also answers `POST /v1/images/generations`, `POST /v1/images/edits` and `POST /v1/videos`. Give it the same `model` as other backends, and it stands in for them: a request goes to ComfyUI only when none of the others has a free slot or can be reached. Without other backends, it gets all requests.

```yaml
backends:
  - id: comfy-1
    model: qwen-image
    base_url: http://10.0.0.23:8188
    engine: comfyui
    slots: 1
    upstream_model: sd15.safetensors
    workflows:                     # generations, edits and videos, each optional
      generations: {
        "3": {"class_type": "KSampler", "inputs": {
          "model": ["4", 0], "positive": ["6", 0], "negative": ["7", 0], "latent_image": ["5", 0],
          "seed": "{{seed}}", "steps": "{{num_inference_steps=20}}", "cfg": "{{guidance_scale=7}}",
          "sampler_name": "euler", "scheduler": "normal", "denoise": 1}},
        "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "{{model}}"}},
        "5": {"class_type": "EmptyLatentImage", "inputs": {
          "width": "{{width=512}}", "height": "{{height=512}}", "batch_size": "{{n}}"}},
        "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "{{prompt}}", "clip": ["4", 1]}},
        "7": {"class_type": "CLIPTextEncode", "inputs": {"text": "{{negative_prompt}}", "clip": ["4", 1]}},
        "8": {"class_type": "VAEDecode", "inputs": {"samples": ["3", 0], "vae": ["4", 2]}},
        "9": {"class_type": "SaveImage", "inputs": {"images": ["8", 0], "filename_prefix": "llama-lb"}}
      }
```

Make the workflow in ComfyUI, save it with **Export (API)**, and replace the values that requests may set with placeholders in quotes: `"{{name}}"`, or `"{{name=20}}"` with a default. They also work inside of a longer text. The admin UI has a field for each workflow. `api` is not needed: the workflows say what the server can do.

| Placeholder | Value |
|---|---|
| `prompt` | required, unless it has a default |
| `negative_prompt`, `seed`, `n` | without a value: empty, random, and 1 |
| `width`, `height` | from `size` |
| `model` | `upstream_model`, or else the name of the model |
| `image`, `image_2`, `image_3`, …, `mask` | the files of an edit; `image` is required there |
| `first_frame`, `last_frame` | the files of a video; `input_reference` is another name of the first |
| `seconds` | the length of a video |
| `frames` | `seconds` × `fps` + 1; needs a placeholder `{{fps=16}}`, usually in the node that creates the video |
| any other | the field of the same name, such as `num_inference_steps`, `guidance_scale` or `strength` |

- All but the first three rows and `model` need a default, except for files. A file without a default is required. The default of a file is a name in ComfyUI's `input` folder, or empty for an [optional file](#reference-pictures).
- A field without a placeholder is refused with 400, if no other backend can take the request. While another one is only full, the client gets 429 as usual.
- The answer has the pictures of all nodes that save some, or else those of the preview nodes. A video is the first video file.
- `output_format` can be `png` (default), `jpeg` or `webp`. `response_format: url` and `/v1/images/mask` are not possible.
- The thumbnail of a video needs MP4 with H.264. ComfyUI reports no progress of videos.
- Clients of ComfyUI's API do not see these prompts in queue and history, but they wait for each other.
- **Edits with a mask** need a workflow with the placeholder `mask`, see below.
- **Files stay on the server.** ComfyUI cannot delete uploads and results over its API, so empty its `input` and `output` folders from time to time. After a restart of ComfyUI, older videos cannot be downloaded any more.
- **Videos contain the workflow** with the prompt, unless ComfyUI runs with `--disable-metadata`. llama-lb removes it from pictures.

`make test-e2e-comfyui` tests most of this with a real ComfyUI: [what it covers](building.md#comfyui).

**API keys that share a server are not fully separated.** ComfyUI has one folder for all files, so a client that guesses a name can read or overwrite the files of others. A workflow can also do whatever the installed nodes allow. Give access only to people you trust with the server, or use a server and a model name for each group, and limit the keys with `models`.

#### Reference pictures

`POST /v1/images/edits` takes several pictures, as repeated `image[]` fields. The first one fills `{{image}}`, the second `{{image_2}}`, and so on. `max_reference_images` in the `capabilities` says how many a model takes.

Give all but the first an **empty default**, `"{{image_2=}}"`, so that requests may have fewer. Without the file, llama-lb removes the node with the placeholder and the links to it. A node that then has no link left, such as one that only scales the picture, disappears too. The input that remains without a link must be optional in ComfyUI. This works for `mask`, `first_frame` and `last_frame` too.

Qwen-Image-2.1 takes up to 16 pictures. For three, the edit workflow has these nodes:

```json
"21": {"class_type": "LoadImage", "inputs": {"image": "{{image}}"}},
"22": {"class_type": "LoadImage", "inputs": {"image": "{{image_2=}}"}},
"23": {"class_type": "LoadImage", "inputs": {"image": "{{image_3=}}"}},
"4": {"class_type": "TextEncodeQwenImage21", "inputs": {
  "clip": ["2", 0], "vae": ["3", 0], "prompt": "{{prompt}}", "negative_prompt": "{{negative_prompt}}", "resolution": 1024,
  "images.image_1": ["21", 0], "images.image_2": ["22", 0], "images.image_3": ["23", 0]}}
```

`latent_image` of the sampler is `["4", 2]`, so the result has the shape of the first picture. Prompts name the pictures `<image1>`, `<image2>` and so on.

#### Masks

Load the mask with its alpha channel, and put `SetLatentNoiseMask` between `VAEEncode` and the sampler. `/v1/models` then lists `"mask": true` for the model.

```json
"20": {"class_type": "LoadImageMask", "inputs": {"image": "{{mask=}}", "channel": "alpha"}},
"21": {"class_type": "SetLatentNoiseMask", "inputs": {"samples": ["10", 0], "mask": ["20", 0]}}
```

Here, `10` is `VAEEncode`, and `latent_image` of the sampler becomes `["21", 0]`. The empty default makes the mask optional: without one, llama-lb removes `LoadImageMask` and `SetLatentNoiseMask`, and the sampler gets the samples directly. With `{{mask}}`, every edit needs a mask.

**If the sampler begins with an empty latent**, as in many workflows for Qwen-Image-Edit, where the picture is only an input of the text encoder, a mask is not enough: outside of it, the result would be empty instead of the picture. Encode the picture for the sampler too:

```json
"11": {"class_type": "ImageScale", "inputs": {"image": ["1", 0], "upscale_method": "lanczos", "crop": "disabled", "width": "{{width=0}}", "height": "{{height=0}}"}},
"10": {"class_type": "VAEEncode", "inputs": {"pixels": ["11", 0], "vae": ["4", 0]}},
"12": {"class_type": "RepeatLatentBatch", "inputs": {"samples": ["10", 0], "amount": "{{n}}"}},
"21": {"class_type": "SetLatentNoiseMask", "inputs": {"samples": ["12", 0], "mask": ["20", 0]}}
```

`1` is `LoadImage` with `{{image}}`, and `4` loads the VAE. This keeps `size` and `n` working, which the empty latent had before. With the default `0`, the picture keeps its size. Leave the inputs of the text encoder as they are and `denoise` at 1. If the workflow crops the picture before this, crop the mask in the same way. Scaling needs nothing, because ComfyUI fits the mask to the latent.

**Qwen-Image-2.1** makes an empty latent in `TextEncodeQwenImage21`. For a mask, the picture itself takes its place, in exactly the same size. So scale each picture before that node, and set its `resolution` to 0, which keeps the size:

```json
"21": {"class_type": "LoadImage", "inputs": {"image": "{{image}}"}},
"22": {"class_type": "LoadImage", "inputs": {"image": "{{image_2=}}"}},
"23": {"class_type": "LoadImage", "inputs": {"image": "{{image_3=}}"}},
"31": {"class_type": "ImageScaleToTotalPixels", "inputs": {"image": ["21", 0], "upscale_method": "lanczos", "megapixels": 1, "resolution_steps": 32}},
"32": {"class_type": "ImageScaleToTotalPixels", "inputs": {"image": ["22", 0], "upscale_method": "lanczos", "megapixels": 1, "resolution_steps": 32}},
"33": {"class_type": "ImageScaleToTotalPixels", "inputs": {"image": ["23", 0], "upscale_method": "lanczos", "megapixels": 1, "resolution_steps": 32}},
"4": {"class_type": "TextEncodeQwenImage21", "inputs": {
  "clip": ["2", 0], "vae": ["3", 0], "prompt": "{{prompt}}", "negative_prompt": "{{negative_prompt}}", "resolution": 0,
  "images.image_1": ["31", 0], "images.image_2": ["32", 0], "images.image_3": ["33", 0]}},
"10": {"class_type": "VAEEncode", "inputs": {"pixels": ["31", 0], "vae": ["3", 0]}},
"20": {"class_type": "LoadImageMask", "inputs": {"image": "{{mask=}}", "channel": "alpha"}},
"24": {"class_type": "SetLatentNoiseMask", "inputs": {"samples": ["10", 0], "mask": ["20", 0]}}
```

`latent_image` of the sampler becomes `["24", 0]`, and `denoise` stays at 1. `make test-e2e-comfyui` tests masks with Stable Diffusion, not this workflow, so try it with and without a mask. Outside of the mask, small differences remain, because the VAE encodes the whole picture.
