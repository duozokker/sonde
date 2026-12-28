# syntax=docker/dockerfile:1
# Headless Linux toolchain for the Sonde trailer. It holds Bloodshot's build
# dependencies, a pinned Bloodshot checkout and no Sonde source.
# Pins follow Bloodshot's docs/setup.md and .github/workflows/check.yml.
FROM ubuntu:24.04

ARG BLOODSHOT_REF=db07b3c
ARG WGPU_VERSION=v29.0.1.1
ARG FFMPEG_URL=https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/download/autobuild-2026-11-30-12-45/ffmpeg-n8.1.3-1018-g945159fc5b-linux64-gpl-shared-8.1.tar.xz
ARG FFMPEG_SHA256=e74164b65c9ea1487ace76af2c1ff7b3b1476bd4d62bd584b0fd986e0a8f3222

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl git rsync unzip xz-utils util-linux pkg-config python3-minimal \
      clang-20 lld-20 glslc zlib1g-dev \
      libfribidi-dev libfreetype-dev libharfbuzz-dev libfontconfig-dev \
      libpng-dev libcairo2-dev libexif-dev libglu1-mesa-dev libicu-dev \
      libwayland-dev wayland-protocols libxkbcommon-dev libxkbcommon-x11-dev \
      libxcb1-dev libxcb-cursor-dev libxcb-icccm4-dev libxcb-image0-dev \
      libxcb-keysyms1-dev libxcb-randr0-dev libxcb-render-util0-dev \
      libxcb-shm0-dev libxcb-sync-dev libxcb-xfixes0-dev libxcb-xinput-dev \
      libxcb-xkb-dev libx11-xcb-dev libdbus-1-dev \
      libvulkan1 mesa-vulkan-drivers vulkan-tools \
      fonts-noto-core fonts-dejavu-core fonts-liberation \
 && ln -s /usr/bin/clang-20 /usr/local/bin/clang \
 && ln -s /usr/bin/clang-20 /usr/local/bin/cc \
 && ln -s /usr/bin/ld.lld-20 /usr/local/bin/ld.lld \
 && rm -rf /var/lib/apt/lists/*

RUN curl -fsSL --retry 3 -o /tmp/wgpu.zip \
      "https://github.com/gfx-rs/wgpu-native/releases/download/${WGPU_VERSION}/wgpu-linux-x86_64-release.zip" \
 && mkdir -p /opt/wgpu-29 && unzip -q /tmp/wgpu.zip -d /opt/wgpu-29 && rm /tmp/wgpu.zip \
 && curl -fsSL --retry 3 -o /tmp/ffmpeg.tar.xz "$FFMPEG_URL" \
 && echo "$FFMPEG_SHA256  /tmp/ffmpeg.tar.xz" | sha256sum -c - \
 && mkdir /opt/ffmpeg && tar -xJf /tmp/ffmpeg.tar.xz -C /opt/ffmpeg --strip-components=1 && rm /tmp/ffmpeg.tar.xz \
 && cp -a /opt/ffmpeg/include/. /opt/wgpu-29/include/. /usr/local/include/ \
 && cp -a /opt/ffmpeg/lib/lib*.so* /usr/local/lib/ \
 && cp -a /opt/wgpu-29/lib/libwgpu_native.* /usr/local/lib/ \
 && ln -s /opt/ffmpeg/bin/ffmpeg /opt/ffmpeg/bin/ffprobe /usr/local/bin/ \
 && ldconfig

ENV WGPU_HOME=/opt/wgpu-29 BLOOD_CC=clang CC=clang BLOOD_CACHE_DIR=/opt/blood-cache
RUN git clone https://github.com/anomalyco/bloodshot /opt/bloodshot \
 && git -C /opt/bloodshot checkout --detach "$BLOODSHOT_REF" \
 && mkdir -m 700 /opt/blood-cache \
 && cd /opt/bloodshot && ./scripts/bloodshot setup

WORKDIR /opt/bloodshot
# The film is mounted at trailer/ as one more workspace member.
RUN perl -pi -e 's/^(\s*)"tools",/$1"tools",\n$1"trailer",/' workspace.blood \
 && grep -q '"trailer"' workspace.blood && mkdir trailer bench
