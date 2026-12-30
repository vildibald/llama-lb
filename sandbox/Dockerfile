# Sandboxes for the code_interpreter tool of llama-lb, see docs/code-interpreter.md.

# What the code of a model sees.
FROM python:3.13-slim-bookworm AS inner
COPY requirements.txt /tmp/
RUN pip install --no-cache-dir --require-hashes -r /tmp/requirements.txt \
    && rm /tmp/requirements.txt \
    && MPLCONFIGDIR=/opt/matplotlib python3 -c 'import matplotlib.font_manager' \
    && chmod -R a+rX /opt/matplotlib \
    && mkdir -p /mnt/data
COPY runner.py kernel.py /opt/runner/

FROM python:3.13-slim-bookworm
ARG GVISOR=20261221.0
ARG GVISOR_SHA512_amd64=65c0f20ad32e048f78b9cd93f9802a2fb6d6ba22cc1e2cd9036efd5b091c2605775bcb8d666ec7157335969bd829e7e4b8509f51ab0cb53ef2265becf8f92f2c
ARG GVISOR_SHA512_arm64=f8c2cb8dfd305162577ea301d88d0b3d8f393eb19ea9e6f849b4bf6a43fd9c101e2ea6e47f5cbb857c9f6550c905fe5c11d815cd14ce7ce88a59327e2e8ea9a6
RUN set -eu; arch=$(uname -m); \
    case "$arch" in \
        x86_64) sum=$GVISOR_SHA512_amd64 ;; \
        aarch64) sum=$GVISOR_SHA512_arm64 ;; \
    esac; \
    python3 -c 'import sys, urllib.request as r; r.urlretrieve(sys.argv[1], "/tmp/gvisor.tar.bz2")' \
        "https://storage.googleapis.com/gvisor/releases/release/$GVISOR/$arch/gvisor.tar.bz2"; \
    echo "$sum  /tmp/gvisor.tar.bz2" | sha512sum -c -; \
    mkdir /opt/gvisor; \
    python3 -c 'import tarfile; tarfile.open("/tmp/gvisor.tar.bz2").extractall("/opt/gvisor", filter="tar")'; \
    cd /opt/gvisor; \
    rm /tmp/gvisor.tar.bz2 containerd-shim-runsc-v1 \
        gvisor-bin/checkpointgofer gvisor-bin/runsc-metric-server; \
    chmod -R a+rX .
# Nothing here may give more rights to the user of the manager.
RUN find / -xdev -perm /6000 -type f -exec chmod a-s {} + \
    && useradd --uid 1000 --no-create-home sandbox \
    && install -d -o sandbox /work /run/sandbox
COPY --from=inner / /rootfs
COPY manager.py /manager.py
USER sandbox
VOLUME /run/sandbox
HEALTHCHECK --interval=30s --timeout=10s --start-period=20s CMD ["python3", "/manager.py", "health"]
ENTRYPOINT ["python3", "/manager.py"]
