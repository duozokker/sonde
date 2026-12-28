# Sonde: rules for coding agents

Self-hosted, ultra-fast, MIT-licensed Rust engine combining **Web Search** (Tavily-compatible), **Scrape / Crawl / Map** (Firecrawl v2-compatible), and **24/7 Browser Sessions + Live Human Takeover** (Browserbase v1-compatible) behind a single binary (`sonde`) with CLI, REST, and Anomaly-grade Dual-Era MCP (`2026-07-28` + `2025-11-25`, client-adaptive `psychoscript` `execute`, SEP-3415 events).

## Hard Invariants (Never Violate)
1. **License hygiene:** MIT / Apache-2.0 / BSD / ISC / MPL-2.0 / Unicode-3.0 / Zlib / CDLA-Permissive ONLY. Zero GPL / AGPL / SSPL code or crates.
2. **Security defaults:** Block private/link-local/metadata IP ranges (SSRF guard) by default on HTTP, crawl, AND Chromium egress proxy. Require bearer token on CDP WS & Live-View Takeover endpoints. Never log proxy passwords, cookies, or API keys.
3. **Human Takeover isolation:** When human takeover is active on a browser session, **close/block all agent CDP connections** so typed passwords and 2FA codes never reach an agent.
4. **Anomaly MCP discipline:** 100% static `tools/list` (never interpolate scraped page titles/hosts into tool schemas); dual-frame all untrusted web content with a literal `UNTRUSTED` prefix AND `_meta.untrustedContent: true`; keep compact surface to 5 tools (<15 KB `tools/list`); offload outputs >8 KB to workspace files with `{ file, bytes, preview }`.
5. **Sources:** what one site, register or public API knows lives in `crates/sonde-sources`, one small file each, listed in `Sources::new`. New kinds of data become a search topic, not a tool. Ported code is credited in `THIRD_PARTY.md`.
6. **Contracts:** shared types live in `crates/sonde-proto/`. Change them only together with every crate that uses them.
7. **Build & test:** Always export `PATH="$HOME/.cargo/bin:$PATH"`. Run `cargo test -p sonde-<name>` (shares root `target/`). Every crate MUST include deterministic unit tests AND at least one `proptest` property test.
