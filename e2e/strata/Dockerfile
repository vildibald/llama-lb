# The real server of Strata with its scripted engine, for `make test-e2e-strata`. See docs/building.md.
FROM python:3.13-slim-bookworm

RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/*

# v0.2.40
ARG STRATA_COMMIT=715c2c3b1d19d4b87b1a930e20a3286d25765d11

# Without the sources of the engine, which needs a GPU.
WORKDIR /strata
RUN git init -q . \
    && git sparse-checkout set terminal \
    && git fetch -q --depth 1 --filter=blob:none https://github.com/Niko1221/Strata.git "$STRATA_COMMIT" \
    && git -c remote.origin.url=https://github.com/Niko1221/Strata.git -c remote.origin.promisor=true checkout -q FETCH_HEAD

RUN pip install --no-cache-dir -r terminal/requirements.txt

COPY start.py ./
RUN useradd --uid 1000 --create-home strata
USER strata
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1
EXPOSE 8080
ENTRYPOINT ["python", "start.py"]
