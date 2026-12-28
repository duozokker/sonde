# syntax=docker/dockerfile:1
# Two images from one file. Build from the repository root:
#   docker build -f docker/Dockerfile --target engine  -t sonde .          # search, scrape, crawl, map
#   docker build -f docker/Dockerfile --target browser -t sonde-browser .  # engine + Chromium + Xvfb
# apt's lists and archives live in cache mounts, so they never enter a layer. Stages
# build at the same time, hence the lock.

FROM rust:1.100-slim-trixie AS build
# BoringSSL (Chrome TLS fingerprint) needs cmake, a C++ compiler and libclang.
RUN --mount=type=cache,sharing=locked,target=/var/lib/apt/lists --mount=type=cache,sharing=locked,target=/var/cache/apt \
    apt-get update \
 && apt-get install -y --no-install-recommends \
      build-essential clang cmake git libclang-dev perl pkg-config
WORKDIR /src
COPY . .
# target/ is a cache mount too, so the binary is copied out before the step ends.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked --bin sonde \
 && install -Dsm755 target/release/sonde /out/sonde

FROM debian:trixie-slim AS engine
RUN --mount=type=cache,sharing=locked,target=/var/lib/apt/lists --mount=type=cache,sharing=locked,target=/var/cache/apt \
    apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tini \
 && groupadd --gid 10001 sonde \
 && useradd --uid 10001 --gid sonde --home-dir /data --no-create-home --shell /usr/sbin/nologin sonde \
 && install -d -o sonde -g sonde -m 0700 /data
COPY --from=build /out/sonde /usr/local/bin/sonde
COPY docker/healthcheck.sh /usr/local/bin/sonde-healthcheck
# SQLite, crawl state and browser profiles live here. A new named volume
# inherits this directory's owner and mode.
ENV HOME=/data SONDE_DATA_DIR=/data SONDE_BIND_ADDR=0.0.0.0:7317
WORKDIR /data
USER sonde
EXPOSE 7317
HEALTHCHECK --interval=15s --timeout=5s --start-period=20s --retries=4 CMD ["sonde-healthcheck"]
ENTRYPOINT ["tini", "--", "sonde"]
CMD ["serve"]

FROM engine AS browser
USER root
RUN --mount=type=cache,sharing=locked,target=/var/lib/apt/lists --mount=type=cache,sharing=locked,target=/var/cache/apt \
    apt-get update \
 && apt-get install -y --no-install-recommends \
      chromium xvfb fonts-liberation fonts-noto-color-emoji fonts-noto-core
COPY docker/browser-entrypoint.sh /usr/local/bin/sonde-browser-entrypoint
ENV SONDE_CHROMIUM_PATH=/usr/bin/chromium DISPLAY=:99
USER sonde
ENTRYPOINT ["tini", "-g", "--", "sonde-browser-entrypoint"]
CMD ["serve"]
