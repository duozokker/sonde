<p>
<picture>
  <source media="(max-width: 600px)" srcset=".github/media/banner-phone.webp">
  <img src=".github/media/banner.webp" width="100%" alt="Sonde. Web search, scraping and real browsers for AI agents. A metal probe touches dark glass, and the page inside lights up.">
</picture>
</p>

<p align="center">
  <a href="#compared-with-firecrawl-tavily-and-browserbase"><img src=".github/media/tag-firecrawl.webp" height="24" alt="Firecrawl alternative"></a>
  <a href="#compared-with-firecrawl-tavily-and-browserbase"><img src=".github/media/tag-tavily.webp" height="24" alt="Tavily alternative"></a>
  <a href="#compared-with-firecrawl-tavily-and-browserbase"><img src=".github/media/tag-browserbase.webp" height="24" alt="Browserbase alternative"></a>
  <a href="#ways-to-use-it"><img src=".github/media/tag-mcp.webp" height="24" alt="MCP server"></a>
  <a href="LICENSE"><img src=".github/media/tag-license.webp" height="24" alt="MIT license"></a>
</p>

Sonde is an open source alternative to Firecrawl, Tavily and Browserbase, in one program that
you run yourself. AI agents use it to search the web, read pages and work in a real browser.

https://github.com/user-attachments/assets/01ef2857-7392-4dcf-9ac8-954d3c877941

```sh
curl -fsSL https://raw.githubusercontent.com/duozokker/sonde/main/install.sh | sh
```

## Let your agent set it up

Paste this into Claude Code, Codex, Cursor or another coding agent:

```text
Set up Sonde for me, so that you can search the web, read pages and use a browser.
Follow this guide from start to finish:
https://raw.githubusercontent.com/duozokker/sonde/main/docs/agent-setup.md

If SONDE_URL is set in your environment, connect to that server. Otherwise install Sonde
on this machine. Never print SONDE_API_TOKEN or write its value into a file.
At the end, show me the result of every check in the guide.
```

To use a server you already have, set `SONDE_URL` and `SONDE_API_TOKEN` before you start the
agent. You can also read [the guide](docs/agent-setup.md) and do it by hand.

## What it does

| Job | How Sonde does it |
|---|---|
| **Search** | Google's results in about a third of a second, without an API key. Other engines step in when needed |
| **Find companies, jobs, places, products, ads and posts** | Asks registers, directories and platforms, and answers with typed fields. `sonde search "tax firms" --topic company --location Mannheim --max 1000` |
| **Find people and their addresses** | Reads who runs a company from its own website, and asks the mail server whether an address exists, without sending anything. `sonde email "Erika Mustermann@example.de"` |
| **Check a list of sites** | Says which ones use a product, with the page that proves it, or what a site is built with |
| **Scrape** | Turns a page, PDF or Office file into Markdown, and says so when a page needs a login |
| **Read social media** | Profiles, posts, comments and transcripts from YouTube, X, Instagram, TikTok, LinkedIn, Threads, Bluesky and [others](docs/platforms.md), and reviews from Google Maps. Newest first, with exact times and counts, mostly in one or two seconds, without an account. Where X or Instagram shows visitors less, the answer names what is `missing`. `sonde scrape https://www.instagram.com/nasa/ --max-items 20` |
| **Crawl and map** | Follows a site or lists its URLs. Survives a restart, and can report only what changed since last time |
| **Browser sessions** | Stay open for up to 30 days, with saved logins, a live view, and access for Playwright and Puppeteer |
| **Takeover** | Hands the browser to a person for a login or a 2FA code. The agent is cut off meanwhile, and password fields are cleared before it returns |

Sonde first asks for a page over plain HTTP with the TLS fingerprint of a browser. It starts
Chromium only when a page needs it, and then skips images, video and fonts.

Some sites refuse the addresses of datacenters, LinkedIn for one. On a server, set a
residential proxy: Sonde uses it only after a site refused the direct request.

## Try it

```sh
sonde scrape https://example.com
sonde search "rust http client"
sonde search "DATEV eG" --topic company
sonde scrape https://example.com --format tech
sonde map https://example.com
sonde install                     # adds the MCP server to the agents on this machine
```

Browser sessions need Chromium or Chrome on the machine.
[docs/install.md](docs/install.md) has the other ways to install Sonde: by hand, from source,
as a server and with Docker. [docs/deploy.md](docs/deploy.md) covers hosting.

## Measured

<picture>
  <source media="(max-width: 600px)" srcset=".github/media/measured-phone.webp">
  <img src=".github/media/measured.webp" width="100%" alt="4.06 ms to turn a 40 KB article into Markdown, median. 75 browser sessions open at once. 20.3 MB of memory for an idle server. 43.6 MB for the binary.">
</picture>

One run on a GitHub runner with 4 cores and 16 GB. Each of the 75 sessions had its own
Chromium. The idle server had no browser open. The numbers are in
[bench/results.json](bench/results.json), the method in [bench/README.md](bench/README.md).

## Compared with Firecrawl, Tavily and Browserbase

| | Sonde | Firecrawl | Tavily | Browserbase |
|---|---|---|---|---|
| Where it runs | Your machine | Their cloud, [a local program][fc-local] or [your server][fc-self] | [Their cloud][tv] | [Their cloud][bb-managed] |
| License | MIT | [AGPL-3.0][fc-license] | | |
| Web search | Yes | Yes. [The local program asks their cloud][fc-local] | [Yes][tv-search] | [Yes][bb-search] |
| Page to Markdown | Yes, also PDF and Office | [Yes, also PDF and Office][fc-parse] | [Yes][tv-extract] | [Yes, without JavaScript or PDF][bb-fetch] |
| Crawl and map | Yes | [Yes][fc-crawl] | [Yes][tv-crawl] | |
| Browser sessions | Up to 30 days | [In their cloud][fc-cloud], [up to 1 hour][fc-browser] | | [Up to 6 hours][bb-timeout] |
| A person can step in | Yes, and the agent is cut off meanwhile | [Yes, live view][fc-browser] | | [Yes, live view][bb-live] |
| Data in your own JSON schema | No | [Yes][fc-json] | [In research reports][tv-research] | [Yes][bb-fetch] |
| Proxies | Bring your own | [Included][fc-proxies] | | [Included in paid plans][bb-plans] |
| Captchas | A person, or your 2Captcha key | | | [Solved for you in paid plans][bb-plans] |
| Price | Free. You pay for your machine | [1,000 credits a month free][fc-billing], then paid | [1,000 credits a month free][tv-credits], then paid | [1 browser hour free][bb-plans], then from $20 a month |

Checked against their documentation on 28 December 2026. An empty cell means that we found
nothing to cite.

**When another tool fits better**

- **Firecrawl** fills your JSON schema from a page, acts on a page from a prompt, and connects
  to [data providers][fc-alexandria] for filings and court records. Its proxies come with it.
- **Tavily** runs the search for you, so no engine turns your server away, and it writes
  [research reports with sources][tv-research].
- **Browserbase** runs 100 browsers at once on its $99 plan and [records every session][bb-replay].
  It solves captchas and has a SOC 2 report.

With Sonde you run the machine, the updates and the proxies yourself.

## Keep your code

Clients of all three services work with Sonde once you change their address:

```python
TavilyClient(api_key=token, api_base_url="http://localhost:7317")
Firecrawl(api_key=token, api_url="http://localhost:7317")
Browserbase(api_key=token, base_url="http://localhost:7317")
```

| Clients of | What Sonde answers |
|---|---|
| Tavily | `POST /search` |
| Firecrawl v2 | `/v2/scrape`, `/v2/batch/scrape`, `/v2/crawl`, `/v2/map`, `/v2/search` |
| Browserbase | `/v1/sessions` and `/v1/contexts`, then `connectOverCDP(session.connectUrl)` |

Some options have no equivalent, such as Firecrawl's `json` format, `actions` and webhooks.
Those requests fail with a message that names the option.
[The skill](skills/sonde/SKILL.md#existing-sdks) lists the settings for JavaScript, and the
environment variables that the SDKs ignore.

## Ways to use it

| For | Use |
|---|---|
| Claude Code, Cursor, Codex and other MCP clients | `sonde mcp` on stdio, or `/mcp` over HTTP. With `SONDE_URL` set, `sonde mcp` shares that server's sessions |
| Shell and scripts | `sonde <command> --json` |
| Other programs | REST under `/api`: `search`, `scrape`, `map`, `crawl`, `sessions`, `takeover` |

The MCP server follows the `2026-07-28` and `2025-11-25` protocol versions. Clients without a
code mode get five tools, one of which runs small scripts against the engine. The others get
one typed tool per operation. [skills/sonde/SKILL.md](skills/sonde/SKILL.md) tells agents when
to use what.

## Questions

**Is there an open source alternative to Browserbase?**
Sonde is one. It serves the Browserbase session API from your own machine, each session in its
own Chromium. Playwright and Puppeteer connect as before.

**Can I search the web from an agent without an API key?**
Yes, `sonde search` needs none, on a laptop and on a server. The results come from public
result pages, which can change. To depend on them less, add SearXNG, a search key or a proxy.

**Can it build a list of companies?**
Yes. Ask for a trade and a town, and Sonde joins what registers, chambers, directories and
OpenStreetMap know. For one website it reads the imprint and checks the VAT number. Lists are
most complete in Germany, Switzerland, France and the UK. Revenue, shareholders and funding
are not included. Business contacts are personal data too: you need a reason to keep them.

**How does an agent get past a login or a 2FA code?**
It asks for a takeover and gives you a link that works once. You sign in and press Finish. The
agent is disconnected in the meantime, password fields are cleared before it comes back, and it
continues in the same browser. [What this cannot protect against](docs/security-model.md).

**Does Sonde send my data to anyone?**
Pages are requested from the sites themselves. Searches go to the search engines, registers
and platforms that answer them, and looking up a site's technology asks Google's public DNS.
Other services take part only if you set their key or switch them on.

## Settings and security

Sonde runs without configuration. [docs/settings.md](docs/settings.md) lists the variables for
proxies, search keys, limits and storage.

- Private, loopback and cloud metadata addresses are refused, for HTTP and for Chromium.
- Text from a page reaches the agent marked `UNTRUSTED`.
- A server that listens beyond loopback needs `SONDE_API_TOKEN`.
- Every session has its own Chromium, which runs in its sandbox.

[docs/security-model.md](docs/security-model.md) has the details, and what a takeover cannot protect against.
Respect the terms and robots rules of the sites you visit. Crawls follow `robots.txt` unless
told otherwise.

## License

[MIT](LICENSE). SearXNG, which the Docker setup can start next to Sonde, is a separate AGPL-3.0
program that Sonde talks to over HTTP. The film is written in Bloodshot, and its source is in
[trailer/](trailer/README.md).

[fc-local]: https://github.com/firecrawl/firecrawl#what-runs-where
[fc-self]: https://docs.firecrawl.dev/contributing/self-host
[fc-license]: https://github.com/firecrawl/firecrawl#license
[fc-parse]: https://docs.firecrawl.dev/features/document-parsing
[fc-crawl]: https://docs.firecrawl.dev/features/crawl
[fc-cloud]: https://docs.firecrawl.dev/contributing/open-source-or-cloud
[fc-browser]: https://docs.firecrawl.dev/features/browser
[fc-json]: https://docs.firecrawl.dev/features/llm-extract
[fc-proxies]: https://docs.firecrawl.dev/features/proxies
[fc-billing]: https://docs.firecrawl.dev/billing
[fc-alexandria]: https://docs.firecrawl.dev/features/alexandria
[tv]: https://docs.tavily.com
[tv-search]: https://docs.tavily.com/documentation/api-reference/endpoint/search
[tv-extract]: https://docs.tavily.com/documentation/api-reference/endpoint/extract
[tv-crawl]: https://docs.tavily.com/documentation/api-reference/endpoint/crawl
[tv-research]: https://docs.tavily.com/documentation/api-reference/endpoint/research
[tv-credits]: https://docs.tavily.com/documentation/api-credits
[bb-managed]: https://docs.browserbase.com/platform/browser/getting-started/remote-browser-versus-local-browser
[bb-search]: https://docs.browserbase.com/platform/search/overview
[bb-fetch]: https://docs.browserbase.com/platform/fetch/overview
[bb-timeout]: https://docs.browserbase.com/platform/browser/long-sessions/timeouts
[bb-live]: https://docs.browserbase.com/platform/browser/observability/session-live-view
[bb-plans]: https://docs.browserbase.com/account/billing/plans
[bb-replay]: https://docs.browserbase.com/platform/browser/observability/session-replay
