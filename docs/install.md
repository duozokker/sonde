# Install

## A binary

```sh
curl -fsSL https://raw.githubusercontent.com/duozokker/sonde/main/install.sh | sh
```

The [script](../install.sh) picks the build for your machine, checks its SHA-256 and writes
`~/.local/bin/sonde`. `SONDE_INSTALL_DIR` names another folder. There are builds for
`x86_64-linux`, `aarch64-linux` and `aarch64-macos`. To do it by hand:

```sh
curl -L https://github.com/duozokker/sonde/releases/latest/download/sonde-x86_64-linux.tar.gz | tar xz
./sonde-x86_64-linux/sonde --version
```

`sonde install` then registers the MCP server with the coding agents it finds.
`sonde install --dry-run` shows the changes first, `sonde install --uninstall` takes them back.

## From source

You need Rust 1.100, cmake and clang.

```sh
git clone https://github.com/duozokker/sonde && cd sonde
cargo build --release --locked -p sonde-cli
```

## Chromium

Browser sessions, and pages that need JavaScript, use the Chromium or Chrome on the machine.
Sonde finds a normal install or one from Playwright; `SONDE_CHROMIUM_PATH` names another.
Everything else works without it.

## A server that keeps sessions and crawls

```sh
export SONDE_API_TOKEN=$(openssl rand -hex 32)
sonde serve                                   # http://127.0.0.1:7317, MCP at /mcp
```

From another shell with the same token:

```sh
SONDE_URL=http://127.0.0.1:7317 sonde session create
```

## Docker

Search, scrape, crawl and map, without a browser:

```sh
export SONDE_API_TOKEN=$(openssl rand -hex 32)
docker run -d --name sonde -p 127.0.0.1:7317:7317 -v sonde:/data -e SONDE_API_TOKEN \
  ghcr.io/duozokker/sonde:engine
```

With Chromium, and with a private SearXNG next to it, use the Compose file. It builds the
image from this repository and carries the seccomp profile that Chromium's sandbox needs:

```sh
cp docker/.env.example docker/.env            # set SONDE_API_TOKEN and COMPOSE_PROFILES
docker compose -f docker/docker-compose.yml up -d --build --wait
```
