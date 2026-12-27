# WanGP plugin for llama-lb

Lets [llama-lb](../../README.md) on another machine use the image and video models of [WanGP](https://github.com/deepbeepmeep/Wan2GP). It adds a small HTTP server to WanGP, which takes jobs, reports their progress and hands out the results. How to set up llama-lb is in [docs/wan2gp.md](../../docs/wan2gp.md).

## Install

1. Copy this folder into WanGP's `plugins` folder, under the name `wan2gp-llama-lb`.
2. Set the environment variables below, start WanGP and enable the plugin in **Apps & PlugIn Manager**. Then restart WanGP.
3. Check it: `curl -H "Authorization: Bearer $LLAMA_LB_WAN2GP_KEY" http://127.0.0.1:7990/health`

| Variable | Default | |
|---|---|---|
| `LLAMA_LB_WAN2GP_KEY` | none | the key llama-lb has to send, for example from `openssl rand -hex 32` |
| `LLAMA_LB_WAN2GP_HOST` | `127.0.0.1` | `0.0.0.0` to be reachable from other machines; needs a key |
| `LLAMA_LB_WAN2GP_PORT` | 7990 | |

The connection is not encrypted. Use it in a trusted network, or put a reverse proxy with HTTPS in front.

## Interface

| Request | |
|---|---|
| `GET /health` | 200 when WanGP is ready |
| `GET /models/{model_type}` | what a model can do, and its LoRAs |
| `PUT /files/{id}` | an input picture as the body: PNG, JPEG or WebP, up to 64 MB |
| `PUT /jobs/{id}` | queues `{"model": "ltx2_22B_distilled", "kind": "video", "settings": {"prompt": "…"}, "files": {"image_start": ["<file id>"]}}` |
| `GET /jobs/{id}` | `status` (`queued`, `in_progress`, `completed`, `failed`, `cancelled`), `progress`, `error` and `files` |
| `GET /jobs/{id}/files/{n}` | a result; `?format=png` converts a picture, `?variant=thumbnail` gives the first frame of a video |
| `DELETE /jobs/{id}` | cancels a job, or forgets a finished one |

A job of the kind `image` also works with a model that only makes videos from a text (`image_from_video` in its description). It makes the shortest video of the model, and its results are `batch_size` frames of it as PNG files: at most and by default five, or one if the model can make a single frame. These files are deleted with the job, while the video stays in the gallery.

The client chooses the ids, so it can send a request again without starting a second job. Jobs run one after the other, in the queue of the WanGP user interface. Results can be fetched for an hour. The files stay in WanGP's output folder and gallery, where you can delete them.

Settings that name files or addresses are refused, and LoRAs must already be installed.

## Compatibility

Written for WanGP at commit `394a418b73de3cd7f096e2d01089e07f608e74b3` (2026-12-25), and [tested](../../docs/building.md#wangp) with it on a CPU. It needs `WAN2GPPlugin.deepy.web_session()`, which older versions do not have.
