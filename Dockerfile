FROM node:24-bookworm-slim AS web
WORKDIR /src/ui
COPY ui/package.json ui/package-lock.json ./
RUN npm ci
COPY ui ./
RUN npm run build

FROM rust:1-bookworm AS build
WORKDIR /src
# CI only tries whether the image builds, and uses "thin", which is faster.
ARG LTO=fat
ENV CARGO_PROFILE_RELEASE_LTO=$LTO
# Dependencies are built in their own layer, so a source change does not rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -r src
COPY build.rs ./
COPY migrations migrations
COPY --from=web /src/ui/dist ui/dist
COPY openapi openapi
COPY src src
# COPY keeps the files' mtimes, which can be older than the placeholder build.
RUN touch src/main.rs && cargo build --release --locked && mkdir /data

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/llama-lb /usr/local/bin/llama-lb
# Owned by the runtime user, so a new named volume is writable.
COPY --from=build --chown=nonroot:nonroot /data /data
VOLUME /data
EXPOSE 8080
ENV LLAMA_LB_CONFIG=/data/config.yaml
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/usr/local/bin/llama-lb", "healthcheck"]
ENTRYPOINT ["/usr/local/bin/llama-lb"]
CMD ["serve"]
