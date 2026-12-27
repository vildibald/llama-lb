# The real ComfyUI with Stable Diffusion 1.5, on a CPU, for `make test-e2e-comfyui`. See docs/building.md.
FROM python:3.13-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/*

# v0.50.0
ARG COMFYUI_COMMIT=908b255d84823bcd8449ce149bdd1ef3706a6490

WORKDIR /comfyui
RUN git init -q . \
    && git fetch -q --depth 1 https://github.com/comfyanonymous/ComfyUI.git "$COMFYUI_COMMIT" \
    && git checkout -q FETCH_HEAD

RUN pip install --no-cache-dir torch==2.16.0 torchvision==0.29.1 \
        --index-url https://download.pytorch.org/whl/cpu \
    && pip install --no-cache-dir -r requirements.txt

RUN useradd --uid 1000 --create-home comfyui \
    && mkdir -p input output temp user \
    && chown -R comfyui input output temp user

# Part of the image, so that Docker checks it and keeps it between runs.
ADD --chmod=644 --checksum=sha256:e9476a13728cd75d8279f6ec8bad753a66a1957ca375a1464dc63b37db6e3916 \
    https://huggingface.co/Comfy-Org/stable-diffusion-1.5/resolve/9cfd069101959ca3828bf9c04a4419870832b74f/v1-5-pruned-emaonly-fp16.safetensors \
    models/checkpoints/sd15.safetensors

USER comfyui
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    HF_HUB_DISABLE_TELEMETRY=1
EXPOSE 8188
ENTRYPOINT ["python", "main.py", "--cpu", "--listen", "0.0.0.0", "--disable-all-custom-nodes", "--disable-api-nodes"]
