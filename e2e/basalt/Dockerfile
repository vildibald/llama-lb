# The real server of Basalt with its scripted engine, for `make test-e2e-basalt`. See docs/building.md.
FROM python:3.13-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/*

# v0.10.0
ARG BASALT_COMMIT=a4cfc94f798402d9895a55a68fdd3fafcc6ec429

# Without the sources of the engine, which needs a GPU.
WORKDIR /basalt
RUN git init -q . \
    && git sparse-checkout set serve tools data \
    && git fetch -q --depth 1 --filter=blob:none https://github.com/jesdga95/basalt.git "$BASALT_COMMIT" \
    && git -c remote.origin.url=https://github.com/jesdga95/basalt.git -c remote.origin.promisor=true checkout -q FETCH_HEAD

RUN pip install --no-cache-dir uv==0.9.18 \
    && uv sync --frozen --no-cache
COPY start.py ./
RUN useradd --uid 1000 --create-home basalt
USER basalt
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONPATH=/basalt
EXPOSE 8080
ENTRYPOINT [".venv/bin/python", "start.py"]
