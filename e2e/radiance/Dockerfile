# The real Radiance with small models for text and pictures, on a CPU, for `make test-e2e-radiance`.
# See docs/building.md.
ARG RADIANCE=stilldeadcode/radiance:2.13.0@sha256:0e00ca2f8243da7e35f79df0eb0a57f76e0d1370034456f96bfada9d5ca0c328

# The models are part of the image, so that Docker checks them and keeps them between runs.
FROM $RADIANCE AS upscaler
USER 0
ADD --checksum=sha256:37f9a931c215f040aa6d50f711f2cb115f713c46df1d0d6469a8bd7bfe9a60bb \
    https://huggingface.co/Comfy-Org/Real-ESRGAN/resolve/5fd49b7b278836f48af63ecd314d0f98ab336105/RealESRGAN_x4plus.safetensors \
    /models/esrgan.safetensors
RUN rad-convert /models/esrgan.safetensors -o /models/esrgan.rad \
        --recipe /opt/radiance/share/radiance/recipes/esrgan-bf16.recipe

FROM $RADIANCE
# Creates the folder, which --chmod would make unreadable.
WORKDIR /models/qwen
# Not a quantised one: those need kernels that only GPUs have.
ARG QWEN=https://huggingface.co/Qwen/Qwen3.5-0.8B/resolve/2fc06364715b967f1860aea9cf38778875588b17
ADD --chmod=644 --checksum=sha256:04b1c301231dd422b8860db31311ab2721511346a32cb1e079c4c4e5f1fe4696 \
    $QWEN/model.safetensors-00001-of-00001.safetensors ./
ADD --chmod=644 --checksum=sha256:d8a08838a613b025eb7952ed9db11696213e57e76a375661ef5c12f9dd5dcf4e \
    $QWEN/model.safetensors.index.json ./
ADD --chmod=644 --checksum=sha256:b90b86f35c8e6925ef74ee04d0e758f0a845c83a42089ad82bbaa948de9b4204 \
    $QWEN/config.json ./
ADD --chmod=644 --checksum=sha256:5f9e4d4901a92b997e463c1f46055088b6cca5ca61a6522d1b9f64c4bb81cb42 \
    $QWEN/tokenizer.json ./
ADD --chmod=644 --checksum=sha256:49e2b6e395f959f077f1e992b338919c0d4a9732fc6e613995e06557f843500c \
    $QWEN/tokenizer_config.json ./
ADD --chmod=644 --checksum=sha256:273d8e0e683b885071fb17e08d71e5f2a5ddfb5309756181681de4f5a1822d80 \
    $QWEN/chat_template.jinja ./
ADD --chmod=644 --checksum=sha256:27225450ac9c6529872ee1924fcb0962ff5634834f817040f444118116f4e516 \
    $QWEN/preprocessor_config.json ./
COPY --from=upscaler --chmod=644 /models/esrgan.rad /models/
COPY radiance.yaml /etc/radiance.yaml
CMD ["--config", "/etc/radiance.yaml"]
