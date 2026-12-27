# WanGP

[WanGP](https://github.com/deepbeepmeep/Wan2GP) makes images and videos, but has no HTTP API that another machine could use. A [plugin](../integrations/wan2gp/README.md) adds one. llama-lb translates OpenAI's image and video endpoints, its [MCP tools](mcp.md) and workflows of ComfyUI for it.

**Tested with the real WanGP, but not on a GPU.** `make test-e2e-wan2gp` runs it on a CPU, with small models: [what it covers](building.md#wangp). Speed, memory and the larger models on a GPU are not tested, so go through the [first test](#first-test) before you rely on it.

## Setup

On the machine with WanGP, install the plugin as described in its [README](../integrations/wan2gp/README.md), with `LLAMA_LB_WAN2GP_HOST=0.0.0.0` and a key. Then add a backend. This block is also in [config.example.yaml](../config.example.yaml), commented out:

```yaml
models:
  - name: wan-video
backends:
  - id: wan-1
    model: wan-video
    base_url: http://10.0.0.24:7990
    engine: wan2gp
    upstream_model: ltx2_22B_distilled   # WanGP's model_type
    api: [videos]
    api_key: ${WAN_KEY}                  # LLAMA_LB_WAN2GP_KEY
    slots: 1
```

- `upstream_model` is the `model_type` in WanGP's settings files. `/v1/models` shows what the model can do.
- `api` can have `images` and `videos`, whichever the model makes. A model that only makes videos has `[videos]`, and still answers image requests with [frames of a short video](media.md#images-from-video-models), unless it needs a picture to start with (`text_to_video` is false). WanGP does not answer chats.
- WanGP does one job at a time, so `slots` is the length of its queue. Several models of one WanGP are several backends, which wait for each other there. Jobs from WanGP's own interface make them wait too.
- `server.request_timeout_secs` does not limit the wait for a picture, but clients and reverse proxies may have limits of their own.

## Images and videos

Endpoints and rules are those in [media.md](media.md). Fields that are not set keep the defaults of the model. A field that is not listed here is refused with 400, so nothing is silently left out.

| Field | WanGP |
|---|---|
| `prompt`, `negative_prompt`, `seed`, `num_inference_steps`, `guidance_scale` | the same. Seeds above 2³² − 1 are reduced |
| `size` | `resolution`, such as `1280x720` |
| `loras` | `[{"name": "style.safetensors", "scale": 0.8}]`, only LoRAs that WanGP has for the model |
| `n` | images per job; for a video model, 1 to 5 frames |
| `output_format` | `png` (default), `jpeg` or `webp` |
| `stream` | one event per picture when it is complete, without previews |
| `image`, `image[]` | reference pictures of `/v1/images/edits`, with their background |
| `seconds` | `video_length` |
| `first_frame` or `input_reference`, `last_frame` | the first and the last picture of a video |

Pictures must be sent as files in a form: PNG, JPEG or WebP, up to 64 MB each. Pictures in answers come as `b64_json`, not as URLs. Masks, `/v1/images/mask` and `/v1/loras` are not available.

A picture job is cancelled when its client leaves. The files stay in WanGP's output folder and gallery; llama-lb can fetch videos for an hour.

## ComfyUI

Clients of ComfyUI's API use `http://llama-lb.example:8080/comfyui/wan-video` as their server, with an API key as Bearer token or as password. There is no ComfyUI behind it: llama-lb reads the workflow, and WanGP does the work. That is possible for the usual workflows with one sampler and one output, made of these nodes:

| | |
|---|---|
| Loaders | `CheckpointLoaderSimple`, `UNETLoader`, `CLIPLoader`, `DualCLIPLoader`, `VAELoader`, `LoraLoaderModelOnly` |
| Inputs | `CLIPTextEncode`, `LoadImage`, `EmptyLatentImage`, `EmptySD3LatentImage`, `EmptyHunyuanLatentVideo`, `WanImageToVideo`, `VAEEncode` |
| Sampling | `KSampler`, `ModelSamplingSD3`, `VAEDecode` |
| Outputs | `SaveImage`, `PreviewImage`, `CreateVideo`, `SaveVideo` |

Other nodes, and values WanGP cannot follow, are refused with ComfyUI's own errors, which name the node.

- **Model names:** every loader offers only `upstream_model`, so select it in all loaders of an existing workflow.
- **Ignored:** `sampler_name`, `scheduler`, `weight_dtype`, the `type` and `device` of text encoders and `filename_prefix`. WanGP uses the sampler of its model. The same seed does not give the same picture as in ComfyUI.
- **Frame rate:** `fps` in `CreateVideo` must be that of the model.
- **Image to image:** `VAEEncode` with a `denoise` below 1 works if the model has `image_to_image` in its capabilities. Of WanGP's own models, these are Wan's larger text to video models and MiniMax H3. LTX-2 and Krea 2 are not among them, because the strength means something else there or is ignored.
- **Uploads** are kept in the memory of llama-lb for an hour, 256 MB for all together. Each API key sees only its own.
- **History:** the newest 200 prompts of the API key. Their files can be fetched for an hour.
- **`/ws`** reports the queue, the progress and the results, without previews.
- A model name cannot have both WanGP and real ComfyUI servers, because their workflows differ. `comfyui.allowed_paths` does not apply.

Krita AI Diffusion does not work with it, because it needs its own nodes.

## Licence

Read WanGP's licence before you offer it to others. At the time of writing, it does not allow charging for access without a commercial licence, and wants the use of WanGP to be disclosed.

## First test

Set `KEY` to an API key of llama-lb and `URL` to its address.

1. On the WanGP machine: `curl -H "Authorization: Bearer $LLAMA_LB_WAN2GP_KEY" http://127.0.0.1:7990/health` answers `{"status": "ok"}`.
2. The admin UI shows the backend as up, and `curl -H "Authorization: Bearer $KEY" $URL/v1/models` lists `capabilities`.
3. An image, with an image model, and then with a video model: `curl -H "Authorization: Bearer $KEY" -F model=wan-image -F prompt="a lighthouse" $URL/v1/images/generations`
4. A video from a picture: `curl -H "Authorization: Bearer $KEY" -F model=wan-video -F prompt="waves" -F first_frame=@start.png $URL/v1/videos`, then `/v1/videos/{id}` until it is `completed`, and `/v1/videos/{id}/content`.
5. Start another video and cancel it with `curl -X DELETE`. WanGP stops, and takes the next job.
6. One of the workflows above, with a ComfyUI client.
