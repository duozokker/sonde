mod common;

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use common::*;
use serde_json::{Value, json};
use sonde_api::{ApiState, McpHttpHandler, McpHttpRequest, build_router, serve_with_shutdown};
use sonde_proto::SondeRuntime;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn auth_guards_every_protected_route() {
    let (app, _) = app();
    let protected = [
        (Method::GET, "/metrics"),
        (Method::POST, "/search"),
        (Method::POST, "/tavily/search"),
        (Method::POST, "/v2/scrape"),
        (Method::POST, "/v2/crawl"),
        (Method::GET, "/v2/crawl/x"),
        (Method::DELETE, "/v2/crawl/x"),
        (Method::GET, "/v2/crawl/x/errors"),
        (Method::POST, "/v2/map"),
        (Method::POST, "/v2/search"),
        (Method::GET, "/v2/crawl/active"),
        (Method::POST, "/v2/batch/scrape"),
        (Method::GET, "/v2/batch/scrape/x"),
        (Method::DELETE, "/v2/batch/scrape/x"),
        (Method::GET, "/v2/batch/scrape/x/errors"),
        (Method::GET, "/api/crawl/x/changes"),
        (Method::GET, "/v1/sessions"),
        (Method::POST, "/v1/sessions"),
        (Method::POST, "/v1/contexts"),
        (Method::GET, "/v1/sessions/x"),
        (Method::POST, "/v1/sessions/x"),
        (Method::DELETE, "/v1/sessions/x"),
        (Method::GET, "/v1/sessions/x/debug"),
        (Method::POST, "/v1/sessions/x/act"),
        (Method::POST, "/v1/sessions/x/takeover"),
        (Method::GET, "/v1/sessions/x/cdp"),
        (Method::GET, "/cdp/x"),
        (Method::GET, "/v1/takeover/x"),
        (Method::GET, "/mcp"),
        (Method::POST, "/mcp"),
        (Method::DELETE, "/mcp"),
    ];
    for (method, path) in protected {
        for presented in [None, Some("Bearer wrong"), Some("Basic dGVzdA==")] {
            let mut req = anonymous(method.clone(), path, None);
            if let Some(v) = presented {
                req.headers_mut()
                    .insert(header::AUTHORIZATION, v.parse().expect("header"));
            }
            let reply = send(&app, req).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
            assert_eq!(reply.headers[header::WWW_AUTHENTICATE], "Bearer");
            assert!(!reply.text.contains(TOKEN));
        }
    }
    let accepted = [
        (header::AUTHORIZATION.as_str(), format!("Bearer {TOKEN}")),
        ("x-api-key", TOKEN.into()),
        ("x-bb-api-key", TOKEN.into()),
    ];
    for (name, value) in accepted {
        let mut req = anonymous(Method::GET, "/v1/sessions", None);
        req.headers_mut().insert(
            header::HeaderName::from_static(name),
            value.parse().expect("header"),
        );
        assert_eq!(send(&app, req).await.status, StatusCode::OK, "{name}");
    }
}

#[tokio::test]
async fn open_routes_need_no_token() {
    let (app, _) = app();
    for path in ["/health", "/healthz"] {
        let reply = send(&app, anonymous(Method::GET, path, None)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.json()["status"], "ok");
    }
    for path in ["/takeover/take_x", "/live/sess_x"] {
        let reply = send(&app, anonymous(Method::GET, path, None)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.headers[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(reply.headers[header::CACHE_CONTROL], "no-store");
        assert!(reply.text.starts_with("<!doctype html>"));
    }
    // Reaches the controller, which knows no such takeover.
    let body = Some(json!({ "ticket": "nope" }));
    let reply = send(&app, anonymous(Method::POST, "/v1/takeover/x/redeem", body)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn custom_takeover_page_is_served() {
    let rt = runtime(config(Some(TOKEN)), None);
    let app = build_router(ApiState::new(rt).with_takeover_html("<p>mine</p>"));
    let reply = send(&app, anonymous(Method::GET, "/takeover/x", None)).await;
    assert_eq!(reply.text, "<p>mine</p>");
}

#[tokio::test]
async fn native_routes_round_trip_proto_types() {
    use sonde_proto::*;
    fn read<T: serde::de::DeserializeOwned>(reply: &Reply) -> T {
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        serde_json::from_str(&reply.text).expect("proto type")
    }
    let (app, _) = app();
    let url: Url = "https://example.com/".parse().expect("url");
    let to = |v: &dyn erased::Json| v.json();

    let found: SearchResponse =
        read(&post(&app, "/api/search", to(&SearchRequest::new("rust"))).await);
    assert!(!found.results.is_empty());
    let page: ScrapeResponse =
        read(&post(&app, "/api/scrape", to(&ScrapeRequest::new(url.clone()))).await);
    assert_eq!(page.status, 200);
    let bad = post(&app, "/api/email", json!({ "question": "erika" })).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let _: MapResponse = read(&post(&app, "/api/map", to(&MapRequest::new(url.clone()))).await);

    let job: CrawlJob = read(&post(&app, "/api/crawl", to(&CrawlRequest::new(url))).await);
    let _: CrawlJob = read(&get(&app, &format!("/api/crawl/{}", job.id)).await);
    let _: CrawlPage = read(&get(&app, &format!("/api/crawl/{}/pages?limit=2", job.id)).await);
    let bad = get(&app, &format!("/api/crawl/{}/pages?limit=x", job.id)).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    let s: SessionInfo =
        read(&post(&app, "/api/sessions", to(&CreateSessionRequest::default())).await);
    let all: Vec<SessionInfo> = read(&get(&app, "/api/sessions").await);
    assert_eq!(all.len(), 1);
    let act = json!({ "action": "snapshot" });
    let _: PageSnapshot = read(&post(&app, &format!("/api/sessions/{}/act", s.id), act).await);
    let files = format!("/api/sessions/{}/files", s.id);
    // More than other requests may have.
    let large = "A".repeat(4 << 20);
    let file = json!({ "name": "cv.pdf", "content_base64": large });
    let stored = post(&app, &files, file).await;
    assert_eq!(stored.json()["bytes"], 3 << 20, "{}", stored.text);
    let bad = json!({ "name": "cv.pdf", "content_base64": "%" });
    let bad = post(&app, &files, bad).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    let ask = TakeoverRequest::new(s.id.clone(), "2FA");
    let ticket: TakeoverTicket = read(&post(&app, "/api/takeover", to(&ask)).await);
    assert_eq!(ticket.session_id, s.id);
    let closed: SessionInfo = read(&delete(&app, &format!("/api/sessions/{}", s.id)).await);
    assert!(closed.state.is_terminal());

    let refused = send(&app, anonymous(Method::GET, "/api/sessions", None)).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED);
}

mod erased {
    pub trait Json {
        fn json(&self) -> serde_json::Value;
    }
    impl<T: serde::Serialize> Json for T {
        fn json(&self) -> serde_json::Value {
            serde_json::to_value(self).expect("json")
        }
    }
}

#[tokio::test]
async fn a_takeover_router_replaces_the_page() {
    let rt = runtime(config(Some(TOKEN)), None);
    let mine =
        axum::Router::new().route("/takeover/{id}", axum::routing::get(|| async { "routed" }));
    let app = build_router(ApiState::new(rt).with_takeover_router(mine));
    let reply = send(&app, anonymous(Method::GET, "/takeover/x", None)).await;
    assert_eq!(reply.text, "routed");
}

#[tokio::test]
async fn tavily_search() {
    let (app, _) = app();
    for path in ["/search", "/tavily/search"] {
        let reply = post(
            &app,
            path,
            json!({
                "query": "rust", "max_results": 3, "search_depth": "advanced",
                "topic": "news", "time_range": "w", "include_answer": true,
                "include_raw_content": "markdown"
            }),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
        let body = reply.json();
        assert_eq!(body["query"], "rust");
        assert_eq!(body["results"].as_array().map(Vec::len), Some(3));
        assert_eq!(body["results"][0]["content"], "Snippet for rust");
        assert_eq!(
            body["results"][0]["raw_content"],
            sonde_proto::mock::PAGE_MARKDOWN
        );
        assert!(body["response_time"].is_f64());
        assert_eq!(body["answer"], Value::Null);
        let warning = body["warnings"][0].as_str().expect("warning");
        assert!(warning.contains("No answer was generated"), "{warning}");
        // Still a valid `SearchResponse` for native clients.
        let native: sonde_proto::SearchResponse = serde_json::from_value(body).expect("native");
        assert_eq!(native.results.len(), 3);
    }
    let reply = post(&app, "/search", json!({ "query": " " })).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let error = &reply.json()["error"];
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(error["fix"], "Pass a non-empty query.");
    assert!(error["message"].is_string());

    // Python's SDK shows `detail.error` and nothing else.
    for bad in [
        json!({ "query": "q", "max_age_hours": 1 }),
        json!({ "query": "q", "start_date": "yesterday" }),
        json!({ "query": 7 }),
    ] {
        let reply = post(&app, "/search", bad).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        let shown = reply.json()["detail"]["error"].as_str().map(str::len);
        assert!(shown > Some(20), "{}", reply.text);
    }
    let plain = post(
        &app,
        "/search",
        json!({ "query": "q", "include_answer": false }),
    )
    .await;
    assert_eq!(plain.json().get("warnings"), None);
}

#[tokio::test]
async fn dates_outside_the_window_are_removed() {
    let day = |ago: i64| (sonde_proto::Utc::now() - chrono::TimeDelta::days(ago)).to_rfc3339();
    let recent: &'static str = day(1).leak();
    let old: &'static str = day(5).leak();
    let app = scripted(|s| {
        s.urls = vec![
            ("https://example.com/old", Some(old)),
            ("https://example.com/older", Some("6 days ago")),
            ("https://example.com/recent", Some(recent)),
            ("https://example.com/hours", Some("3 hours ago")),
            ("https://example.com/undated", None),
        ];
    });
    let body = json!({ "query": "q", "days": 2, "max_results": 2 });
    let found = post(&app, "/search", body).await.json();
    let urls: Vec<_> = (0..3).map(|i| found["results"][i]["url"].clone()).collect();
    assert_eq!(
        urls,
        [
            json!("https://example.com/recent"),
            json!("https://example.com/hours"),
            Value::Null
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn raw_content_has_one_time_budget_and_no_error_pages() {
    let app = scripted(|s| {
        s.urls = vec![
            ("https://example.com/fine", None),
            ("https://example.com/status/404", None),
            ("https://example.com/challenge", None),
        ];
        s.urls
            .extend((0..12).map(|_| ("https://example.com/slow", None)));
        s.delay = Duration::from_secs(20);
    });
    for (path, flag) in [("/search", json!("markdown")), ("/api/search", json!(true))] {
        let started = tokio::time::Instant::now();
        let body = json!({ "query": "q", "max_results": 15, "include_raw_content": flag });
        let reply = post(&app, path, body).await;
        let took = started.elapsed();
        assert!(
            took >= Duration::from_secs(44) && took < Duration::from_secs(50),
            "{took:?}"
        );
        let found = reply.json();
        let ms = found["response_time_ms"].as_u64().expect("time");
        assert!((44_000..50_000).contains(&ms), "covers the pages: {ms}");
        let has = |i: usize| found["results"][i]["raw_content"].is_string();
        assert!(has(0) && !has(1) && !has(2), "{path}");
        let slow = (3..15).filter(|i| has(*i)).count();
        assert_eq!(slow, 8, "two waves of four fit, and are not thrown away");
    }
}

#[tokio::test]
async fn firecrawl_scrape_is_camel_case() {
    let (app, _) = app();
    let reply = post(
        &app,
        "/v2/scrape",
        json!({
            "url": "example.com/a",
            "formats": ["markdown", { "type": "rawHtml" }, "links"],
            "onlyMainContent": false, "waitFor": 5, "includeTags": ["main"],
            "headers": { "Cookie": "a=b" }, "proxy": "auto", "maxAge": 0
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let body = reply.json();
    assert_eq!(body["success"], true);
    let data = &body["data"];
    assert_eq!(data["markdown"], sonde_proto::mock::PAGE_MARKDOWN);
    assert_eq!(data["rawHtml"], Value::Null, "the mock returns no raw HTML");
    assert_eq!(data["html"], Value::Null, "html was not requested");
    assert_eq!(data["links"], json!(["https://example.com/next"]));
    assert_eq!(data["metadata"]["sourceURL"], "https://example.com/a");
    assert_eq!(data["metadata"]["statusCode"], 200);
    assert_eq!(
        data["metadata"]["rendered"], true,
        "waitFor implies rendering"
    );
    assert!(!reply.text.contains("raw_html") && !reply.text.contains("status_code"));
}

#[tokio::test]
async fn firecrawl_errors_have_the_firecrawl_shape() {
    let (app, _) = app();
    for (body, status, code) in [
        (
            json!({ "url": "https://example.com", "formats": ["summary"] }),
            400,
            "invalid_request",
        ),
        (
            json!({ "url": "https://example.com", "actions": [{ "type": "click" }] }),
            400,
            "invalid_request",
        ),
        (json!({ "url": "http://127.0.0.1/" }), 403, "egress_blocked"),
        (
            json!({ "url": "https://example.com/error" }),
            504,
            "timeout",
        ),
        (json!({ "url": 7 }), 400, "invalid_request"),
    ] {
        let reply = post(&app, "/v2/scrape", body).await;
        assert_eq!(reply.status.as_u16(), status, "{}", reply.text);
        let out = reply.json();
        assert_eq!(out["success"], false, "{}", reply.text);
        assert_eq!(out["code"], code);
        assert_eq!(out["error"], out["message"]);
        assert!(out.as_object().expect("object").contains_key("fix"));
    }
}

#[tokio::test]
async fn firecrawl_screenshots_leave_no_session_behind() {
    let (app, rt) = app();
    for wait in [0, 1] {
        let body = json!({
            "url": "https://example.com/", "waitFor": wait,
            "formats": [{ "type": "screenshot", "viewport": { "width": 800, "height": 600 } }],
        });
        let reply = post(&app, "/v2/scrape", body).await;
        let data = &reply.json()["data"];
        assert_eq!(data["screenshot"], "data:image/png;base64,iVBORw0KGgo=");
        assert_eq!(data["markdown"], Value::Null);
        assert_eq!(data["metadata"]["statusCode"], 200);
    }
    // The page fails here, and the browser refuses it as well.
    let blocked = json!({ "url": "http://127.0.0.1/", "formats": ["screenshot"] });
    let reply = post(&app, "/v2/scrape", blocked).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let sessions = rt.browser().list().await.expect("list");
    assert_eq!(sessions.len(), 3);
    assert!(sessions.iter().all(|s| s.state.is_terminal()));

    let cookie = json!({
        "url": "https://example.com/", "formats": ["screenshot"], "headers": { "Cookie": "a=b" },
    });
    let reply = post(&app, "/v2/scrape", cookie).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    for (path, body) in [
        (
            "/v2/crawl",
            json!({ "url": "https://example.com/", "scrapeOptions": { "formats": ["screenshot"] } }),
        ),
        (
            "/v2/batch/scrape",
            json!({ "urls": ["https://example.com/"], "formats": ["screenshot"] }),
        ),
        (
            "/v2/search",
            json!({ "query": "q", "scrapeOptions": { "formats": ["screenshot"] } }),
        ),
    ] {
        let reply = post(&app, path, body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(reply.json()["success"], false, "{path}");
    }
}

#[tokio::test]
async fn firecrawl_batches() {
    let (app, _) = app();
    let body = json!({
        "urls": ["https://example.com/a", "nonsense://"], "ignoreInvalidURLs": true,
        "formats": ["markdown"],
    });
    let reply = post(&app, "/v2/batch/scrape", body.clone()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let started = reply.json();
    let id = started["id"].as_str().expect("id");
    let path = format!("/v2/batch/scrape/{id}");
    assert_eq!(started["url"], format!("http://127.0.0.1:7317{path}"));
    assert_eq!(started["invalidURLs"], json!(["nonsense://"]));
    let status = get(&app, &path).await.json();
    assert_eq!(status["status"], "completed");
    assert!(status["createdAt"].is_string() && status["completedAt"].is_string());
    assert_eq!(
        status["data"][0]["markdown"],
        sonde_proto::mock::PAGE_MARKDOWN
    );
    assert_eq!(status["data"][0]["links"], Value::Null, "not asked for");
    let errors = get(&app, &format!("{path}/errors")).await.json();
    assert_eq!(errors, json!({ "errors": [], "robotsBlocked": [] }));
    assert_eq!(delete(&app, &path).await.json()["success"], true);

    let mut strict = body;
    strict["ignoreInvalidURLs"] = false.into();
    let reply = post(&app, "/v2/batch/scrape", strict).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    let ok = scrape_response().await;
    let app = scripted(|s| {
        s.page_size = 1;
        s.items = vec![
            sonde_proto::CrawlItem {
                url: "https://example.com/".into(),
                depth: 0,
                result: Some(ok),
                error: None,
            };
            2
        ];
    });
    let next = get(&app, "/v2/batch/scrape/b1").await.json()["next"].clone();
    assert_eq!(next, "http://127.0.0.1:7317/v2/batch/scrape/b1?cursor=1");
}

#[tokio::test]
async fn active_crawls_and_changes() {
    use sonde_proto::{CrawlJob, CrawlJobStatus};
    let job = |id: &str, status| CrawlJob {
        id: id.into(),
        status,
        url: "https://example.com/".into(),
        total: 0,
        completed: 0,
        failed: 0,
        created_at: chrono::Utc::now(),
        finished_at: None,
        error: None,
    };
    let app = scripted(|s| {
        s.jobs = vec![
            job("crawl_1", CrawlJobStatus::Running),
            job("crawl_2", CrawlJobStatus::Completed),
            job("batch_3", CrawlJobStatus::Running),
            job("crawl_4", CrawlJobStatus::Queued),
        ];
    });
    let active = get(&app, "/v2/crawl/active").await.json();
    let entry = |id: &str| {
        json!({
            "id": id, "teamId": "sonde", "url": "https://example.com/", "status": "scraping",
            "options": null,
        })
    };
    assert_eq!(
        active,
        json!({ "success": true, "crawls": [entry("crawl_1"), entry("crawl_4")] })
    );

    let changes = get(&app, "/api/crawl/crawl_2/changes?cursor=7")
        .await
        .json();
    assert_eq!(changes["previous"], "crawl_before");
    assert_eq!(changes["next_cursor"], "7");
    let bad = get(&app, "/api/crawl/crawl_2/changes?limit=x").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(start_paused = true)]
async fn firecrawl_search_finds_and_scrapes() {
    let app = scripted(|s| {
        s.urls = vec![
            ("https://example.com/fine", Some("2026-12-01")),
            ("ftp://example.com/file", None),
            ("https://example.com/error", None),
            ("https://example.com/slow", None),
        ];
        s.delay = Duration::from_secs(120);
    });
    let plain = post(
        &app,
        "/v2/search",
        json!({ "query": "q", "sources": ["web", "news"], "limit": 2 }),
    )
    .await
    .json();
    assert_eq!(plain["success"], true);
    assert_eq!(plain["warning"], Value::Null);
    let web = &plain["data"]["web"][0];
    assert_eq!(web["url"], "https://example.com/fine");
    assert_eq!(web["position"], 1);
    assert!(web["description"].is_string() && web.get("date").is_none());
    assert!(web.get("metadata").is_none(), "nothing was scraped");
    let news = &plain["data"]["news"][0];
    assert_eq!(news["date"], "2026-12-01");
    assert!(news["snippet"].is_string() && news.get("description").is_none());
    assert_eq!(plain["data"]["web"].as_array().map(Vec::len), Some(1));

    let started = tokio::time::Instant::now();
    let body = json!({
        "query": "q", "limit": 60, "timeout": 5000, "scrapeOptions": { "formats": ["markdown"] },
    });
    let scraped = post(&app, "/v2/search", body).await.json();
    assert!(started.elapsed() < Duration::from_secs(6));
    let web = &scraped["data"]["web"];
    assert_eq!(web[0]["markdown"], sonde_proto::mock::PAGE_MARKDOWN);
    assert!(scraped["data"].get("news").is_none());
    for failed in [1, 2] {
        assert!(web[failed]["metadata"]["error"].is_string(), "{failed}");
        assert_eq!(web[failed]["markdown"], Value::Null);
    }
    let warning = scraped["warning"].as_str().expect("warning");
    assert!(warning.contains("At most 50"));
}

#[tokio::test]
async fn firecrawl_crawl_and_map() {
    let (app, _) = app();
    let reply = post(
        &app,
        "/v2/crawl",
        json!({
            "url": "https://example.com/", "limit": 5, "maxDiscoveryDepth": 1,
            "includePaths": ["^/"], "sitemap": "skip", "delay": 0.5,
            "scrapeOptions": { "formats": ["markdown"], "onlyMainContent": true }
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let started = reply.json();
    let id = started["id"].as_str().expect("id");
    assert_eq!(
        started["url"],
        format!("http://127.0.0.1:7317/v2/crawl/{id}")
    );

    let status = get(&app, &format!("/v2/crawl/{id}")).await.json();
    assert_eq!(status["success"], true);
    assert_eq!(status["status"], "completed");
    assert_eq!(status["creditsUsed"], 1);
    assert_eq!(status["next"], Value::Null);
    assert_eq!(
        status["data"][0]["markdown"],
        sonde_proto::mock::PAGE_MARKDOWN
    );
    assert_eq!(status["data"][0]["html"], Value::Null);
    assert_eq!(status["data"][0]["links"], Value::Null);

    let past = get(&app, &format!("/v2/crawl/{id}?cursor=1&limit=10"))
        .await
        .json();
    assert_eq!(past["data"], json!([]));
    let bad = get(&app, &format!("/v2/crawl/{id}?cursor=zz")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    let cancelled = delete(&app, &format!("/v2/crawl/{id}")).await;
    assert_eq!(cancelled.json()["success"], true);
    assert_eq!(
        get(&app, "/v2/crawl/crawl_none").await.status,
        StatusCode::NOT_FOUND
    );

    let hook = post(
        &app,
        "/v2/crawl",
        json!({ "url": "https://example.com/", "webhook": "https://example.com/h" }),
    )
    .await;
    assert_eq!(hook.status, StatusCode::BAD_REQUEST);

    let map = post(
        &app,
        "/v2/map",
        json!({ "url": "https://example.com/", "limit": 1, "includeSubdomains": false }),
    )
    .await
    .json();
    assert_eq!(map["success"], true);
    assert_eq!(map["links"][0]["url"], "https://example.com/");
    assert_eq!(map["truncated"], true);
}

#[tokio::test]
async fn short_pages_link_to_all_results_and_errors_are_listed() {
    use sonde_proto::*;
    let ok = scrape_response().await;
    let app = scripted(|s| {
        s.page_size = 2;
        s.items = (0..7)
            .map(|i| {
                let error = match i {
                    1 => Some(SondeError::timeout("fetch", 9)),
                    6 => Some(SondeError::new(
                        ErrorCode::Forbidden,
                        "disallowed by robots.txt",
                    )),
                    _ => None,
                };
                CrawlItem {
                    url: format!("https://example.com/{i}"),
                    depth: 1,
                    result: error.is_none().then(|| ok.clone()),
                    error,
                }
            })
            .collect();
    });
    let (mut path, mut pages, mut data) = (Some("/v2/crawl/c1?limit=5".to_owned()), 0, 0);
    while let Some(next) = path {
        let body = get(&app, &next).await.json();
        pages += 1;
        data += body["data"].as_array().expect("data").len();
        path = body["next"].as_str().map(|url| {
            assert!(url.ends_with("&limit=5"), "{url}");
            url.replace("http://127.0.0.1:7317", "")
        });
    }
    assert_eq!((pages, data), (4, 5));

    let body = get(&app, "/v2/crawl/c1/errors").await.json();
    assert_eq!(
        body,
        json!({
            "errors": [
                {
                    "id": "c1-0", "url": "https://example.com/1", "code": "timeout",
                    "error": "fetch exceeded 9 ms",
                },
                {
                    "id": "c1-1", "url": "https://example.com/6", "code": "forbidden",
                    "error": "disallowed by robots.txt",
                },
            ],
            "robotsBlocked": ["https://example.com/6"],
        })
    );
    let (real, _) = common::app();
    let missing = get(&real, "/v2/crawl/none/errors").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.json()["success"], false);
}

async fn scrape_response() -> sonde_proto::ScrapeResponse {
    use sonde_proto::*;
    let url = "https://example.com/".parse().expect("url");
    let crawler = mock::MockRuntime::default().crawler();
    crawler.scrape(ScrapeRequest::new(url)).await.expect("page")
}

#[tokio::test]
async fn browserbase_options_that_cannot_be_honoured_are_refused() {
    let (app, _) = app();
    let external = json!({ "type": "external", "server": "http://proxy.example:1" });
    let with = |key: &str, value: Value| {
        let mut rule = external.clone();
        rule[key] = value;
        rule
    };
    for bad in [
        json!({ "browserSettings": { "context": { "id": "c", "persist": false } } }),
        json!({ "browserSettings": { "context": { "id": "c", "persist": true, "ttl": 1 } } }),
        json!({ "browserSettings": { "allowedDomains": ["example.com"] } }),
        json!({ "browserSettings": { "extensionId": "e" } }),
        json!({ "browserSettings": { "solveCaptchas": true } }),
        json!({ "browserSettings": { "os": "windows" } }),
        json!({ "extensionId": "e" }),
        json!({ "proxySettings": { "caCertificates": ["c"] } }),
        json!({ "region": "eu-central-1" }),
        json!({ "keepalive": true }),
        json!({ "proxies": [with("pasword", json!("x"))] }),
        json!({ "proxies": [with("domainPattern", json!("x\\.com")), external] }),
        json!({ "proxies": [{ "domainPattern": "x" }] }),
        json!({ "proxies": [{ "type": "browserbase", "geolocation": { "country": "DE" } }] }),
        json!({ "proxies": [{ "type": "tunnel", "server": "http://proxy.example:1" }] }),
        json!({ "userMetadata": { "k": "x".repeat(600) } }),
    ] {
        let reply = post(&app, "/v1/sessions", bad.clone()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        assert!(reply.json()["error"]["fix"].is_string(), "{bad}");
    }
    let off = json!({
        "extensionId": null, "proxySettings": {}, "stagehand": false,
        "browserSettings": {
            "allowedDomains": [], "recordSession": false, "size": "regular", "os": "linux",
        },
    });
    for (body, proxied) in [
        (off, false),
        (json!({ "proxies": [{ "type": "none" }] }), false),
        // The first rule fits every domain, so the second never applies.
        (
            json!({ "proxies": [external, { "type": "none", "domainPattern": "x" }] }),
            true,
        ),
    ] {
        let reply = post(&app, "/v1/sessions", body).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
        let session = reply.json();
        assert_eq!(session["has_proxy"], proxied);
        let bytes = if proxied { Value::Null } else { json!(0) };
        assert_eq!(session["proxyBytes"], bytes);
        assert_eq!(session["seleniumRemoteUrl"], Value::Null);
        assert_eq!(session["warnings"], Value::Null);
    }

    let mut config = config(Some(TOKEN));
    config.default_proxy = Some("http://default.example:1".parse().expect("proxy"));
    let app = build_router(ApiState::new(runtime(config, None)));
    let bypass = json!({ "proxies": [{ "type": "none" }] });
    let reply = post(&app, "/v1/sessions", bypass).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn contexts_are_made_and_used() {
    let (app, _) = app();
    let reply = post(&app, "/v1/contexts", json!({ "projectId": "p" })).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    let context = reply.json();
    let id = context["id"].as_str().expect("id");
    assert!(id.len() <= 64 && id.starts_with("ctx_"), "{id}");
    assert_eq!(context["projectId"], "p");
    let another = send(&app, request(Method::POST, "/v1/contexts", None)).await;
    assert_ne!(another.json()["id"], context["id"]);
    let named = post(&app, "/v1/contexts", json!({ "name": "mine" })).await;
    assert_eq!(named.status, StatusCode::BAD_REQUEST);

    // Browserbase's default for `persist`: allowed, but not silently different.
    let body = json!({ "browserSettings": { "context": { "id": id } } });
    let reply = post(&app, "/v1/sessions", body).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    let session = reply.json();
    assert_eq!(session["contextId"], *id);
    assert_eq!(session["warnings"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn sessions_can_be_found_by_metadata() {
    let (app, _) = app();
    let staging = create_session(&app, json!({ "userMetadata": { "env": "staging" } })).await;
    create_session(&app, json!({ "userMetadata": { "env": "live" } })).await;
    create_session(&app, json!({})).await;
    let q = "/v1/sessions?q=user_metadata%5B%27env%27%5D%3A%27staging%27";
    let found = get(&app, q).await.json();
    assert_eq!(found.as_array().map(Vec::len), Some(1));
    assert_eq!(found[0]["id"], staging);
    let bad = get(&app, "/v1/sessions?q=env").await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn debug_links_only_open_the_view_and_touch_nothing() {
    let (app, rt) = app();
    let id = create_session(&app, json!({})).await;
    let session = get(&app, &format!("/v1/sessions/{id}")).await.json();
    let connect = session["connectUrl"].as_str().expect("url");
    let (_, key) = connect.split_once("signingKey=").expect("key");
    let path = format!("/v1/sessions/{id}/debug");
    let live = session["liveViewUrl"].as_str().expect("url");
    assert!(live.starts_with(&format!("http://127.0.0.1:7317/live/{id}#token=")));
    let expected = json!({
        "debuggerUrl": live, "debuggerFullscreenUrl": live, "pages": [],
        "wsUrl": format!("ws://127.0.0.1:7317/v1/sessions/{id}/cdp"),
    });
    let reply = get(&app, &path).await;
    assert_eq!(reply.json(), expected);
    assert!(!reply.text.contains(key) && !reply.text.contains(TOKEN));

    // The same while a human types a password: nothing about the page.
    rt.browser().begin_takeover(&id).await.expect("takeover");
    assert_eq!(get(&app, &path).await.json(), expected);

    delete(&app, &format!("/v1/sessions/{id}")).await;
    assert_eq!(get(&app, &path).await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn browserbase_sessions() {
    let (app, _) = app();
    let reply = post(
        &app,
        "/v1/sessions",
        json!({
            "projectId": "p1", "keepAlive": true, "timeout": 120,
            "browserSettings": { "viewport": { "width": 800, "height": 600 },
                                 "context": { "id": "ctx1", "persist": true } },
            "userMetadata": { "k": "v" }
        }),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    let s = reply.json();
    let id = s["id"].as_str().expect("id").to_owned();
    assert_eq!(s["status"], "RUNNING");
    assert_eq!(s["projectId"], "p1");
    assert_eq!(s["keepAlive"], true);
    assert_eq!(s["contextId"], "ctx1");
    assert_eq!(s["userMetadata"]["k"], "v");
    let connect = s["connectUrl"].as_str().expect("connectUrl");
    let bare = format!("ws://127.0.0.1:7317/v1/sessions/{id}/cdp");
    let key = connect.strip_prefix(&format!("{bare}?signingKey="));
    assert_eq!(key.map(str::len), Some(64), "{connect}");
    assert_eq!(s["signingKey"].as_str(), key);
    assert_eq!(s["cdp_ws_url"], bare);
    assert!(!reply.text.contains(TOKEN));
    // Native clients read the same object.
    let native: sonde_proto::SessionInfo = serde_json::from_value(s).expect("native");
    assert_eq!(native.id, id);

    let list = get(&app, "/v1/sessions?status=RUNNING").await.json();
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    let one = get(&app, &format!("/v1/sessions/{id}")).await.json();
    assert_eq!(one["keepAlive"], true);
    // Only its creator is told the key.
    assert!(one.get("signingKey").is_none() && one.get("endedAt").is_none());

    let snap = post(
        &app,
        &format!("/v1/sessions/{id}/act"),
        json!({ "action": "navigate", "url": "https://example.com/x", "screenshot": true }),
    )
    .await
    .json();
    assert_eq!(snap["url"], "https://example.com/x");
    assert!(snap["screenshot_png_base64"].is_string());

    let bad = post(
        &app,
        &format!("/v1/sessions/{id}"),
        json!({ "status": "x" }),
    )
    .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    let released = post(
        &app,
        &format!("/v1/sessions/{id}"),
        json!({ "status": "REQUEST_RELEASE", "projectId": "p1" }),
    )
    .await
    .json();
    assert_eq!(released["status"], "COMPLETED");
    assert!(released["endedAt"].is_string());
    assert_eq!(
        delete(&app, &format!("/v1/sessions/{id}")).await.status,
        StatusCode::OK
    );
    assert_eq!(
        get(&app, "/v1/sessions/sess_none").await.status,
        StatusCode::NOT_FOUND
    );
    // An empty body is a default session.
    let empty = send(&app, request(Method::POST, "/v1/sessions", None)).await;
    assert_eq!(empty.status, StatusCode::CREATED);
}

#[tokio::test]
async fn bodies_are_limited_and_never_echoed() {
    let rt = runtime(config(Some(TOKEN)), None);
    let app = build_router(ApiState::new(rt).with_max_body_bytes(256));
    let reply = post(&app, "/search", json!({ "query": "x".repeat(500) })).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.json()["error"]["code"], "payload_too_large");

    let public = json!({ "ticket": "x".repeat(20_000) });
    let reply = post(&app, "/v1/takeover/x/redeem", public).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);

    for (path, body) in [
        ("/search", json!({ "query": "q", "max_results": "hunter2" })),
        (
            "/v1/sessions",
            json!({ "proxy": "ftp://u:hunter2@proxy.example" }),
        ),
        ("/v1/sessions", json!({ "keepAlive": "hunter2" })),
    ] {
        let reply = post(&app, path, body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);
        assert!(!reply.text.contains("hunter2"), "{}", reply.text);
    }

    let mut req = request(Method::POST, "/search", Some(json!({ "query": "q" })));
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "text/plain".parse().expect("header"));
    assert_eq!(send(&app, req).await.status, StatusCode::BAD_REQUEST);

    assert_eq!(get(&app, "/nope").await.status, StatusCode::NOT_FOUND);
    let wrong = get(&app, "/search").await;
    assert_eq!(wrong.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong.json()["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn without_a_token_foreign_origins_and_hosts_are_refused() {
    let app = build_router(ApiState::new(runtime(config(None), None)));
    let call = |host: &str, origin: Option<&str>| {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/v1/sessions")
            .header(header::HOST, host);
        if let Some(o) = origin {
            builder = builder.header(header::ORIGIN, o);
        }
        builder.body(Body::empty()).expect("request")
    };
    let ok = send(&app, call("127.0.0.1:7317", None)).await;
    assert_eq!(ok.status, StatusCode::CREATED);
    for (host, origin) in [
        ("127.0.0.1:7317", Some("https://evil.example")),
        ("rebound.example", Some("http://rebound.example")),
        ("rebound.example", None),
    ] {
        let reply = send(&app, call(host, origin)).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{host} {origin:?}");
    }
}

#[tokio::test]
async fn metrics_in_both_formats() {
    let (app, _) = app();
    create_session(&app, json!({})).await;
    send(&app, anonymous(Method::GET, "/metrics", None)).await;
    let text = get(&app, "/metrics").await;
    assert!(
        text.text.contains("sonde_sessions_active 1"),
        "{}",
        text.text
    );
    assert!(text.text.contains("sonde_auth_failures_total 1"));
    let json = get(&app, "/metrics?format=json").await.json();
    assert_eq!(json["sessions"]["active"], 1);
    assert_eq!(json["responses"]["4xx"], 1);
}

struct Echo;

#[async_trait]
impl McpHttpHandler for Echo {
    async fn handle(&self, request: McpHttpRequest) -> Response {
        let names: Vec<&str> = request.headers.keys().map(|k| k.as_str()).collect();
        axum::Json(json!({
            "method": request.method.as_str(),
            "headers": names,
            "body": String::from_utf8_lossy(&request.body),
        }))
        .into_response()
    }
}

#[tokio::test]
async fn mcp_is_pluggable_and_sees_no_credentials() {
    let (bare, rt) = app();
    let reply = post(&bare, "/mcp", json!({})).await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(reply.json()["error"]["code"], "not_configured");

    let app = build_router(ApiState::new(rt).with_mcp_handler(Arc::new(Echo)));
    let mut req = request(Method::POST, "/mcp", Some(json!({ "jsonrpc": "2.0" })));
    for name in [
        "x-api-key",
        "x-bb-api-key",
        "cookie",
        "mcp-protocol-version",
    ] {
        req.headers_mut().insert(
            header::HeaderName::from_static(name),
            TOKEN.parse().expect("header"),
        );
    }
    let out = send(&app, req).await.json();
    assert_eq!(out["method"], "POST");
    assert_eq!(out["body"], r#"{"jsonrpc":"2.0"}"#);
    let mut headers: Vec<&str> = out["headers"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    headers.sort_unstable();
    assert_eq!(headers, ["content-type", "mcp-protocol-version"]);
}

#[tokio::test]
async fn refuses_a_public_listener_without_a_token() {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("bind");
    let state = ApiState::new(runtime(config(None), None));
    let result = serve_with_shutdown(listener, state, std::future::ready(())).await;
    assert_eq!(
        result.expect_err("must refuse").code,
        sonde_proto::ErrorCode::NotConfigured
    );
}
