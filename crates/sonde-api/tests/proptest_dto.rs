//! Compatibility DTOs: `camelCase` roundtrips and faithful translation.

use proptest::{collection::vec, option, prelude::*};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sonde_api::{Unknown, browserbase::*, firecrawl::*, tavily::*};
use sonde_proto::{HeaderList, RenderMode, SondeConfig, Viewport};
use std::fmt::Debug;

fn word() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,8}"
}

fn words() -> impl Strategy<Value = Option<Vec<String>>> {
    option::of(vec(word(), 0..3))
}

fn formats() -> impl Strategy<Value = Option<Vec<FormatSpec>>> {
    let name = prop_oneof![
        Just("markdown"),
        Just("html"),
        Just("rawHtml"),
        Just("links"),
        Just("text"),
    ];
    let spec = (name, any::<bool>()).prop_map(|(n, object)| {
        if object {
            FormatSpec::Object {
                kind: n.into(),
                options: Unknown::default(),
            }
        } else {
            FormatSpec::Name(n.into())
        }
    });
    option::of(vec(spec, 0..5))
}

prop_compose! {
    fn scrape_options()(
        formats in formats(),
        only_main_content in any::<Option<bool>>(),
        include_tags in words(),
        exclude_tags in words(),
        headers in option::of(vec((word(), word()), 0..3)),
        wait_for in any::<Option<u64>>(),
        timeout in any::<Option<u64>>(),
        solve_challenges in any::<Option<bool>>(),
    ) -> FirecrawlScrapeOptions {
        FirecrawlScrapeOptions {
            formats, only_main_content, include_tags, exclude_tags,
            headers: headers.map(HeaderList), wait_for: wait_for.map(WaitFor::Ms), timeout, solve_challenges,
            ..FirecrawlScrapeOptions::default()
        }
    }
}

prop_compose! {
    fn crawl_request()(
        host in word(),
        include_paths in words(),
        exclude_paths in words(),
        max_discovery_depth in any::<Option<u32>>(),
        limit in any::<Option<usize>>(),
        allow_external_links in any::<Option<bool>>(),
        ignore_query_parameters in any::<Option<bool>>(),
        regex_on_full_url in any::<Option<bool>>(),
        allow_subdomains in any::<Option<bool>>(),
        ignore_robots_txt in any::<Option<bool>>(),
        delay in option::of(0u32..100),
        max_concurrency in any::<Option<usize>>(),
        scrape_options in option::of(scrape_options()),
    ) -> FirecrawlCrawlRequest {
        FirecrawlCrawlRequest {
            url: format!("https://{host}.example/"),
            include_paths, exclude_paths, max_discovery_depth, limit,
            allow_external_links, allow_subdomains, ignore_robots_txt,
            ignore_query_parameters, regex_on_full_url,
            delay: delay.map(f64::from), max_concurrency, scrape_options,
            ..FirecrawlCrawlRequest::default()
        }
    }
}

fn keys(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                keys(v, out);
            }
        }
        Value::Array(items) => items.iter().for_each(|v| keys(v, out)),
        _ => {}
    }
}

fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + Debug>(
    dto: &T,
) -> Result<(), TestCaseError> {
    let json = serde_json::to_value(dto).expect("serialize");
    let mut all = Vec::new();
    keys(&json, &mut all);
    prop_assert!(
        all.iter().all(|k| !k.contains('_')),
        "not camelCase: {all:?}"
    );
    let back: T = serde_json::from_value(json).expect("deserialize");
    prop_assert_eq!(&back, dto);
    Ok(())
}

proptest! {
    #[test]
    fn firecrawl_scrape(url in word(), options in scrape_options()) {
        let dto = FirecrawlScrapeRequest { url: format!("{url}.example"), options };
        roundtrip(&dto)?;
        let out = dto.to_scrape_request().expect("translate");
        prop_assert_eq!(out.url.scheme(), "https");
        let options = &dto.options;
        prop_assert_eq!(out.options.extract.only_main_content, options.only_main_content.unwrap_or(true));
        prop_assert_eq!(&out.options.extract.include_tags, &options.include_tags.clone().unwrap_or_default());
        prop_assert!(out.options.wait_ms <= 60_000 && out.options.timeout_ms <= 300_000);
        prop_assert_eq!(out.options.render == RenderMode::Always, out.options.wait_ms > 0);
    }

    #[test]
    fn firecrawl_crawl(dto in crawl_request()) {
        roundtrip(&dto)?;
        let out = dto.to_crawl_request().expect("translate");
        prop_assert!(out.limit <= 100_000);
        prop_assert!((1..=32).contains(&out.concurrency));
        prop_assert_eq!(out.allow_external, dto.allow_external_links.unwrap_or(false));
        prop_assert_eq!(out.ignore_robots, dto.ignore_robots_txt.unwrap_or(false));
        prop_assert_eq!(out.ignore_query, dto.ignore_query_parameters.unwrap_or(false));
        prop_assert_eq!(out.match_full_url, dto.regex_on_full_url.unwrap_or(false));
        prop_assert_eq!(out.max_depth, dto.max_discovery_depth.unwrap_or(5));
    }

    #[test]
    fn firecrawl_batch(hosts in vec(word(), 1..5), junk in vec("[a-z]{2,5}://", 0..3), options in scrape_options()) {
        let mut urls: Vec<_> = hosts.iter().map(|h| format!("https://{h}.example/")).collect();
        let good = urls.clone();
        urls.extend(junk.iter().cloned());
        let dto = FirecrawlBatchRequest {
            urls, ignore_invalid_urls: Some(true), options,
            ..FirecrawlBatchRequest::default()
        };
        // `ignoreInvalidURLs` is the one name with capitals in a row.
        roundtrip(&dto)?;
        let (out, invalid) = dto.to_crawl_request().expect("translate");
        prop_assert_eq!(out.urls.iter().map(ToString::to_string).collect::<Vec<_>>(), good);
        prop_assert_eq!(invalid, junk);
    }

    #[test]
    fn any_option_is_known_or_refused(name in "[a-z]{3,10}", loud in any::<bool>()) {
        let value = if loud { Value::from(1) } else { Value::Null };
        let extra = |base: Value| {
            let mut body = base;
            body.as_object_mut().expect("object").entry(name.as_str()).or_insert(value.clone());
            body
        };
        let known = ["url", "urls", "origin", "query", "limit", "tbs", "timeout", "integration",
            "proxy", "profile", "render", "headers", "actions", "formats", "sources", "sitemap",
            "delay", "prompt", "webhook", "search", "incremental", "viewport", "stealth", "proxies",
            "location", "parsers"];
        prop_assume!(!known.contains(&name.as_str()));
        let site = serde_json::json!({ "url": "https://a.example/" });
        let scrape: FirecrawlScrapeRequest = serde_json::from_value(extra(site.clone())).expect("dto");
        prop_assert_eq!(scrape.to_scrape_request().is_err(), loud);
        let crawl: FirecrawlCrawlRequest = serde_json::from_value(extra(site.clone())).expect("dto");
        prop_assert_eq!(crawl.to_crawl_request().is_err(), loud);
        let map: FirecrawlMapRequest = serde_json::from_value(extra(site)).expect("dto");
        prop_assert_eq!(map.to_map_request().is_err(), loud);
        let query = serde_json::json!({ "query": "q" });
        let search: FirecrawlSearchRequest = serde_json::from_value(extra(query)).expect("dto");
        prop_assert_eq!(search.to_search_requests().is_err(), loud);
        let session: BrowserbaseCreateSession =
            serde_json::from_value(extra(serde_json::json!({}))).expect("dto");
        prop_assert_eq!(session.to_create_request(&SondeConfig::default()).is_err(), loud);
    }

    #[test]
    fn firecrawl_map(
        host in word(), search in option::of(word()), limit in any::<Option<usize>>(),
        include_subdomains in any::<Option<bool>>(), timeout in any::<Option<u64>>(),
    ) {
        let dto = FirecrawlMapRequest {
            url: format!("https://{host}.example"), search, limit, include_subdomains, timeout,
            ..FirecrawlMapRequest::default()
        };
        roundtrip(&dto)?;
        let out = dto.to_map_request().expect("translate");
        prop_assert_eq!(&out.search, &dto.search);
        prop_assert_eq!(out.include_subdomains, dto.include_subdomains.unwrap_or(true));
    }

    #[test]
    fn firecrawl_document(
        markdown in option::of(word()), raw_html in option::of(word()),
        links in option::of(vec(word(), 0..3)), warning in option::of(word()),
    ) {
        let dto = FirecrawlDocument {
            markdown, raw_html, links, warning,
            ..FirecrawlDocument::default()
        };
        roundtrip(&dto)?;
    }

    #[test]
    fn browserbase_create(
        project_id in option::of(word()), timeout in any::<Option<u64>>(),
        keep_alive in any::<Option<bool>>(), context in option::of(word()),
        viewport in option::of((1u32..4000, 1u32..4000)), user in word(), password in "PW-[A-Z]{12}",
    ) {
        let viewport = viewport.map(|(width, height)| Viewport { width, height });
        let dto = BrowserbaseCreateSession {
            project_id, timeout, keep_alive,
            browser_settings: Some(BrowserSettings {
                context: context.map(|id| BrowserContext {
                    id, persist: Some(true), unknown: Unknown::default(),
                }),
                viewport,
                advanced_stealth: None,
                unknown: Unknown::default(),
            }),
            proxies: Some(Proxies::List(vec![ProxySpec::Parts(ProxyParts {
                kind: Some("external".into()),
                server: Some("http://proxy.example:8080".into()),
                username: Some(user.as_str().into()),
                password: Some(password.as_str().into()),
                ..ProxyParts::default()
            })])),
            ..BrowserbaseCreateSession::default()
        };
        roundtrip(&dto)?;
        let shown = format!("{:?}", dto);
        let quoted = format!("\"{}\"", password);
        prop_assert!(!shown.contains(&quoted));
        let out = dto.to_create_request(&SondeConfig::default()).expect("translate");
        prop_assert_eq!(out.keep_alive, dto.keep_alive.unwrap_or(false));
        prop_assert_eq!(out.viewport, viewport.unwrap_or_default());
        let proxy = out.proxy.expect("proxy");
        prop_assert_eq!(proxy.password.as_ref().map(|p| p.expose()), Some(password.as_str()));
    }

    #[test]
    fn tavily(
        query in word(), max_results in any::<Option<usize>>(), days in any::<Option<u32>>(),
        include_domains in words(), flag in any::<bool>(),
    ) {
        let dto = TavilySearchRequest {
            query, max_results, days, include_domains,
            include_raw_content: Some(RawContent::Flag(flag)),
            ..TavilySearchRequest::default()
        };
        let back: TavilySearchRequest =
            serde_json::from_value(serde_json::to_value(&dto).expect("serialize")).expect("back");
        prop_assert_eq!(&back, &dto);
        let out = dto.to_search_request("2026-12-28".parse().expect("date")).expect("translate");
        prop_assert_eq!(&out.query, &dto.query);
        prop_assert!(out.max_results <= 20);
        prop_assert_eq!(out.include_raw_content, flag);
        prop_assert_eq!(out.time_range.is_some(), dto.days.is_some_and(|days| days <= 366));
    }
}
