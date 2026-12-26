# The real WanGP on a CPU, for `make test-e2e`. See docs/building.md.
#
# Only for local tests: read WanGP's licence before you publish an image with it.
FROM python:3.11-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential git ffmpeg libgl1 libglib2.0-0 libportaudio2 \
    && rm -rf /var/lib/apt/lists/*

# The commit in integrations/wan2gp/README.md.
ARG WANGP_COMMIT=394a418b73de3cd7f096e2d01089e07f608e74b3
# A plugin by the author of WanGP, with its smallest image model.
ARG SD14_COMMIT=604f7526bceb4183bb55b3236376383893710fd5

WORKDIR /wangp
RUN git init -q . \
    && git fetch -q --depth 1 https://github.com/deepbeepmeep/Wan2GP.git "$WANGP_COMMIT" \
    && git checkout -q FETCH_HEAD \
    && git init -q plugins/wan2gp-stable-diffusion-1-4 \
    && cd plugins/wan2gp-stable-diffusion-1-4 \
    && git fetch -q --depth 1 https://github.com/deepbeepmeep/wan2gp-stable-diffusion-1-4.git "$SD14_COMMIT" \
    && git checkout -q FETCH_HEAD

# The versions of WanGP's own Dockerfile, but for the CPU. Triton only works with a GPU.
RUN pip install --no-cache-dir torch==2.10.0 torchvision==0.25.0 torchaudio==2.10.0 \
        --index-url https://download.pytorch.org/whl/cpu \
    && pip install --no-cache-dir -r requirements.txt \
    && (pip uninstall -y triton || true)

COPY cpu_device.py wgp_config.json ./
# Where WanGP itself replaces CUDA on a Mac, before anything else has used it.
RUN sed -i '0,/^import torch$/s//import torch\nimport cpu_device; cpu_device.install()/' wgp.py \
    && grep -q '^import cpu_device' wgp.py \
    && useradd --uid 1000 --create-home wangp \
    && mkdir -p ckpts outputs plugins/wan2gp-llama-lb \
    && chown -R wangp /wangp

USER wangp
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    SDL_AUDIODRIVER=dummy \
    HF_HOME=/wangp/ckpts/.huggingface \
    HF_HUB_DISABLE_TELEMETRY=1 \
    GRADIO_ANALYTICS_ENABLED=False
VOLUME /wangp/ckpts
EXPOSE 7990
ENTRYPOINT ["python", "wgp.py"]
