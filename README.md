# Sonde

Web search, scraping, crawling and real browser sessions from one self-hosted Rust
binary. Agents use it over MCP, scripts over the command line or REST, and existing
Tavily, Firecrawl and Browserbase clients by changing their base URL.

[Watch the 36 second film](https://github.com/duozokker/sonde/releases/latest/download/contact.mp4),
written in Bloodshot. Its source is in [trailer/](trailer/README.md).

- **Search** asks several engines at once and merges the rankings. No API key needed.
  Engines often refuse datacenter addresses, so the Docker setup starts a private SearXNG
  next to Sonde; Brave, Serper or a proxy work too.
- **Scrape, crawl, map** turn pages, PDF and Office files into Markdown, and can list a
  page's images and contact details. Plain HTTP with a browser's TLS
  fingerprint comes first, Chromium only when a page needs it, and then without loading
  images, video or fonts. Crawls survive a restart, and a repeated crawl can report only
  what changed.
- **Browser sessions** stay open for hours, with saved profiles, CDP access for Playwright
  and Puppeteer, and a live view.
- **Takeover** hands a session to a person for a login or a 2FA code. The agent's
  connection is cut until they are done, and password fields are cleared first.

## Start

Download a build for `x86_64-linux`, `aarch64-linux` or `aarch64-macos`:

```sh
curl -L https://github.com/duozokker/sonde/releases/latest/download/sonde-x86_64-linux.tar.gz | tar xz
cd sonde-x86_64-linux
./sonde scrape https://example.com
./sonde search "rust http client"
./sonde install                               # registers MCP with your coding agents
```

Or build it with Rust 1.100, cmake and clang: `cargo build --release --locked -p sonde-cli`.

Browser features need Chromium or Chrome on the machine. Sonde finds a normal install
or one from Playwright; `SONDE_CHROMIUM_PATH` names another.

A server that keeps sessions and crawls:

```sh
export SONDE_API_TOKEN=$(openssl rand -hex 32)
sonde serve                                   # http://127.0.0.1:7317, MCP at /mcp
SONDE_URL=http://127.0.0.1:7317 sonde session create
```

With Docker, including Chromium:

```sh
cp docker/.env.example docker/.env            # set SONDE_API_TOKEN and COMPOSE_PROFILES
docker compose -f docker/docker-compose.yml up -d --build --wait
```

## Measured

One run on a GitHub runner with 4 cores and 16 GB, from
[bench/results.json](bench/results.json). [bench/README.md](bench/README.md) says how.

| | |
|---|---|
| 40 KB article to Markdown, median | 4.06 ms |
| Browser sessions open at once, each with its own Chromium | 75 |
| Memory of an idle server, without browsers | 20 MB |
| Size of the binary | 43.6 MB |

## Interfaces

| For | Use |
|---|---|
| Claude Code, Cursor, Codex and other MCP clients | `sonde mcp` on stdio, or `/mcp` over HTTP. With `SONDE_URL` set, `sonde mcp` shares that server's sessions |
| Shell and scripts | `sonde <command> --json` |
| Other programs | REST under `/api`: `search`, `scrape`, `map`, `crawl`, `sessions`, `takeover` |
| Tavily clients | `POST /search` |
| Firecrawl v2 clients | `/v2/scrape`, `/v2/batch/scrape`, `/v2/crawl`, `/v2/map`, `/v2/search` |
| Browserbase clients | `/v1/sessions` and `/v1/contexts`, then `connectOverCDP(session.connectUrl)` |

The MCP server follows the `2026-07-28` and `2025-11-25` protocol versions. Clients
without a code mode get five tools, one of which runs small scripts against the engine;
the others get one typed tool per operation. [skills/sonde/SKILL.md](skills/sonde/SKILL.md)
explains to agents when to use what, and how to point each SDK at Sonde.

## Settings

| Variable | Meaning |
|---|---|
| `SONDE_API_TOKEN` | Required unless the server listens on loopback only |
| `SONDE_BIND_ADDR`, `SONDE_PUBLIC_URL` | Listen address, and the origin that links are made from |
| `SONDE_DATA_DIR` | Profiles, crawls and caches. Default `~/.local/share/sonde` |
| `SONDE_FALLBACK_PROXY` | `http://` or `socks5://` proxy for pages that refuse a direct request. Also turns on Startpage as a search engine, which currently refuses most requests without a browser. Suits residential proxies billed by traffic |
| `SONDE_DEFAULT_PROXY` | The same for all traffic, always |
| `SONDE_BRAVE_API_KEY`, `SONDE_SERPER_API_KEY`, `SONDE_SEARXNG_URL` | More search engines |
| `SONDE_PARALLEL_SEARCH` | `1` also asks Parallel's hosted search when the other engines come up short. Sends those queries to a third party; read its terms first |
| `SONDE_TWOCAPTCHA_KEY` | Solves captchas for requests that ask with `solve_challenges` |
| `SONDE_BROWSER_DISPLAY` | `xvfb` gives every browser a screen of its own, `headless` none, `headed` uses `DISPLAY`. Default: `xvfb` if installed |
| `SONDE_MAX_SESSIONS` | Open browser sessions, default 10 |
| `SONDE_CRAWL_RETENTION_HOURS`, `SONDE_CRAWL_STORE_MAX_MB` | When finished crawls are deleted |
| `SONDE_ALLOW_PRIVATE_EGRESS` | `1` allows private addresses |
| `SONDE_LOG` | Log filter, default `warn` |

## Security

- Private, loopback, link-local and cloud metadata addresses are refused for HTTP, crawls
  and everything Chromium loads. Names are resolved once and connected to by address.
- What a page says is data. Results for agents are marked `UNTRUSTED`, and tool
  descriptions never contain page text.
- A takeover link works once. While a person drives, the agent can neither act nor watch.
  This protects against an agent that reads along. It cannot protect against one that
  planted its own script in the page beforehand, so hand over only sessions of agents you
  trust with that site.
- Processes of other users on the same machine can reach a server that runs without
  `SONDE_API_TOKEN`. Set one on shared machines.
- PDF and Office files are converted in a separate process with a time limit and,
  on Linux, a memory limit.
- Every session has its own Chromium with its own screen and clipboard. Chromium opens no
  debugging port; only Sonde is connected to it.
- Chromium runs in its sandbox. `SONDE_CHROMIUM_NO_SANDBOX=1` turns that off and is meant
  for tests with your own pages.

Respect the terms and robots rules of the sites you visit. Crawls follow `robots.txt`
unless told otherwise.

## License

MIT. SearXNG, which the Docker setup can start next to Sonde, is a separate AGPL-3.0
program that Sonde talks to over HTTP.
