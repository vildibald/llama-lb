# The real server of QEngine with its mock engine, for `make test-e2e-qengine`. See docs/building.md.
FROM python:3.12-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl gcc git libc6-dev \
    && rm -rf /var/lib/apt/lists/*

# v2.7.2
ARG QENGINE_COMMIT=f74809090e9e000db07043d25135a98cf2bcd2be

# Without the sources of the engine, which needs a GPU.
WORKDIR /qengine
RUN git init -q . \
    && git sparse-checkout set server tests/mock_engine.c \
    && git fetch -q --depth 1 --filter=blob:none https://github.com/bpx03/QEngine.git "$QENGINE_COMMIT" \
    && git -c remote.origin.url=https://github.com/bpx03/QEngine.git -c remote.origin.promisor=true checkout -q FETCH_HEAD \
    && gcc -O2 -shared -fPIC -o /qengine/mock.so tests/mock_engine.c

# Of requirements.txt, without PyTorch and the rest for pictures.
RUN pip install --no-cache-dir fastapi==0.136.3 uvicorn==0.49.0 Jinja2==3.1.6 tokenizers==0.22.2 numpy==2.3.5 \
    llguidance==1.9.1 nvidia-ml-py==13.610.43 httpx==0.29.0 rich==15.0.0

# The tokenizer and the chat template of a model, without its weights.
ARG MODEL=https://huggingface.co/bpx03/Qwen4-35B-A3B-KF4-DenseINT8-QEngine/resolve/93d42a4a509a2ef71987ef459be52c59ba9e51c9
RUN mkdir /model \
    && for file in config.json generation_config.json tokenizer.json tokenizer_config.json chat_template.jinja; do \
        curl -fsSL --retry 3 -o "/model/$file" "$MODEL/$file" || exit 1; \
    done

COPY start.py ./
RUN useradd --uid 1000 --create-home qengine
USER qengine
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1
EXPOSE 8080 9393
ENTRYPOINT ["python", "start.py"]
