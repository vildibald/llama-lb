# The real llama.cpp with Gemma 4 E2B and EmbeddingGemma 300M, on a CPU, for `make test-e2e-llamacpp`. See docs/building.md.
FROM ghcr.io/ggml-org/llama.cpp:server-b13728@sha256:997afcc08f53e946733e60c3677171103c47cd0d588b68375f30eca3978a5647

# Part of the image, so that Docker checks it and keeps it between runs.
ADD --checksum=sha256:8e30dff3ac4c8434c49a7036fa15564bdbb6044e42bf04550bf1a096ad7e6a52 \
    https://huggingface.co/ggml-org/gemma-4-E2B-it-GGUF/resolve/2a8538c2e2d4687953a86c422c7c623cfd022880/gemma-4-E2B-it-Q4_0.gguf \
    /models/gemma-4-e2b.gguf
ADD --checksum=sha256:b5ce9d77a3fc4b3b39ccb5643c36777911cc4eb46a66962eadfa3f5f60490d63 \
    https://huggingface.co/ggml-org/embeddinggemma-300M-GGUF/resolve/0f741b5a6585bd53aeb15cd1372c56f2a0f65e12/embeddinggemma-300M-Q8_0.gguf \
    /models/embeddinggemma-300m.gguf
