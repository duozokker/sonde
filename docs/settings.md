# Settings

Sonde runs without any of these. All are environment variables.

| Variable | Meaning |
|---|---|
| `SONDE_API_TOKEN` | Required unless the server listens on loopback only |
| `SONDE_BIND_ADDR`, `SONDE_PUBLIC_URL` | Listen address, and the origin that links are made from |
| `SONDE_DATA_DIR` | Profiles, crawls and caches. Default `~/.local/share/sonde` |
| `SONDE_FALLBACK_PROXY` | `http://` or `socks5://` proxy for pages that refuse a direct request. With several, separated by commas, a site that refuses one is asked through the next, three at most for one page. Never after a `429`: that asks Sonde to slow down, so it leaves the site alone for as long as it says, one hour at most, or a minute, and answers `rate_limited`. Browsers use the first. Also turns on Startpage as a search engine, asked only when the free ones fall short. Suits residential proxies billed by traffic |
| `SONDE_FALLBACK_PROXY_MAX_MB` | Megabytes a day (UTC) after which pages are no longer fetched through `SONDE_FALLBACK_PROXY`. Default 0, no limit. Counts pages after decompression, about three to four times the real traffic, so it mostly stops early. Requests under way still finish. Does not count TLS, what the HTTP client repeats by itself or what came before a restart, and neither counts nor stops browsers. Startpage is then asked directly, which it mostly refuses |
| `SONDE_DEFAULT_PROXY` | The same for all traffic, always |
| `SONDE_BRAVE_API_KEY`, `SONDE_SERPER_API_KEY`, `SONDE_SEARXNG_URL` | More search engines |
| `SONDE_PARALLEL_SEARCH` | `1` also asks Parallel's hosted search when the other engines come up short, and for posts on LinkedIn. Sends those queries to a third party; read its terms first |
| `SONDE_TWOCAPTCHA_KEY` | Solves captchas for requests that ask with `solve_challenges` |
| `SONDE_BROWSER_DISPLAY` | `xvfb` gives every browser a screen of its own, `headless` none, `headed` uses `DISPLAY`. Default: `xvfb` if installed |
| `SONDE_MAX_SESSIONS` | Open browser sessions, default 10 |
| `SONDE_CRAWL_RETENTION_HOURS`, `SONDE_CRAWL_STORE_MAX_MB` | When finished crawls are deleted |
| `SONDE_ALLOW_PRIVATE_EGRESS` | `1` allows private addresses |
| `SONDE_LOG` | Log filter, default `warn` |

The pause is for the whole host, with two exceptions that count for themselves: every query of X, and the text of YouTube's captions, which it limits before its pages. That one rests for ten minutes.

What the pause after a `429` does not cover yet: a `429` on the page behind a solved captcha, redirects inside the browser, and browser sessions that somebody steers. Sonde keeps 65,536 pauses and asks no new site while that many last; requests sent at the same instant can go a little past that number.
