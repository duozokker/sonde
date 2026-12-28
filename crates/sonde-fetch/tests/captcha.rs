mod common;

use common::{Reply, Seen, Server};
use sonde_fetch::{TwoCaptchaSolver, TwoCaptchaTiming};
use sonde_proto::{CaptchaSolveRequest, CaptchaSolver, ChallengeKind, ErrorCode, Url};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const KEY: &str = "test-key-123";

fn solver(server: &Server) -> TwoCaptchaSolver {
    TwoCaptchaSolver::new(Some(KEY.into()))
        .unwrap()
        .with_base_url(&server.url("/"))
        .with_timing(TwoCaptchaTiming {
            first_poll: Duration::from_millis(1),
            poll_interval: Duration::from_millis(1),
            timeout: Duration::from_secs(5),
        })
}

fn turnstile() -> CaptchaSolveRequest {
    CaptchaSolveRequest {
        kind: ChallengeKind::CloudflareTurnstile,
        page_url: Url::parse("https://a.test/login").unwrap(),
        site_key: "0x4AAA".into(),
        action: None,
        cdata: None,
        page_data: None,
        user_agent: None,
        proxy: None,
    }
}

fn created() -> Reply {
    Reply::new(200, r#"{"errorId":0,"taskId":72345678901}"#)
}

/// Accepts every task and answers polls with `poll(n)`, counting from zero.
async fn provider(poll: impl Fn(usize) -> Reply + Send + Sync + 'static) -> Server {
    let polls = AtomicUsize::new(0);
    Server::start(move |seen: &Seen| match seen.target.as_str() {
        "/createTask" => created(),
        "/getTaskResult" => poll(polls.fetch_add(1, Ordering::SeqCst)),
        other => panic!("unexpected call to {other}"),
    })
    .await
}

#[tokio::test]
async fn creates_a_task_and_polls_until_ready() {
    let server = provider(|n| match n {
        0 | 1 => Reply::new(200, r#"{"errorId":0,"status":"processing"}"#),
        _ => Reply::new(
            200,
            r#"{"errorId":0,"status":"ready","solution":{"token":"tok","userAgent":"UA"}}"#,
        ),
    })
    .await;
    let got = solver(&server).solve(turnstile()).await.unwrap();
    assert_eq!(got.token.expose(), "tok");
    assert_eq!(got.user_agent.as_deref(), Some("UA"));
    assert_eq!(got.provider, "2captcha");

    let seen = server.seen();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|s| s.json()["clientKey"] == KEY));
    let task = &seen[0].json()["task"];
    assert_eq!(task["type"], "TurnstileTaskProxyless");
    assert_eq!(task["websiteURL"], "https://a.test/login");
    assert_eq!(task["websiteKey"], "0x4AAA");
    assert_eq!(seen[1].json()["taskId"], 72345678901_u64);
}

#[tokio::test]
async fn recaptcha_answers_use_their_own_field() {
    let server = provider(|_| {
        Reply::new(
            200,
            r#"{"errorId":0,"status":"ready","solution":{"gRecaptchaResponse":"03A"}}"#,
        )
    })
    .await;
    let mut req = turnstile();
    req.kind = ChallengeKind::ReCaptcha;
    let got = solver(&server).solve(req).await.unwrap();
    assert_eq!(got.token.expose(), "03A");
}

#[tokio::test]
async fn a_missing_key_fails_with_a_fix_and_no_traffic() {
    let server = provider(|_| created()).await;
    for key in [None, Some("  ".into())] {
        let solver = TwoCaptchaSolver::new(key)
            .unwrap()
            .with_base_url(&server.url("/"));
        let error = solver.solve(turnstile()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotConfigured);
        assert!(error.fix.unwrap().contains("SONDE_TWOCAPTCHA_KEY"));
    }
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn provider_errors_map_to_codes() {
    for (code, want) in [
        ("ERROR_CAPTCHA_UNSOLVABLE", ErrorCode::CaptchaFailed),
        ("ERROR_ZERO_BALANCE", ErrorCode::NotConfigured),
        ("ERROR_KEY_DOES_NOT_EXIST", ErrorCode::NotConfigured),
    ] {
        let server =
            provider(move |_| Reply::new(200, format!(r#"{{"errorId":1,"errorCode":"{code}"}}"#)))
                .await;
        let error = solver(&server).solve(turnstile()).await.unwrap_err();
        assert_eq!(error.code, want);
        assert!(error.message.contains(code) && error.fix.is_some());
        assert!(!format!("{error:?}").contains(KEY));
    }
}

#[tokio::test]
async fn brief_poll_failures_are_tolerated_but_not_forever() {
    let ready = r#"{"errorId":0,"status":"ready","solution":{"token":"t"}}"#;
    let server = provider(move |n| match n {
        0..3 => Reply::new(502, "bad gateway"),
        _ => Reply::new(200, ready),
    })
    .await;
    assert!(solver(&server).solve(turnstile()).await.is_ok());

    let server = provider(|_| Reply::new(502, "bad gateway")).await;
    let error = solver(&server).solve(turnstile()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::UpstreamFailed);
}

#[tokio::test]
async fn gives_up_at_the_deadline() {
    let server = provider(|_| Reply::new(200, r#"{"errorId":0,"status":"processing"}"#)).await;
    let solver = solver(&server).with_timing(TwoCaptchaTiming {
        first_poll: Duration::ZERO,
        poll_interval: Duration::from_millis(10),
        timeout: Duration::from_millis(150),
    });
    let error = solver.solve(turnstile()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Timeout);
}

#[tokio::test]
async fn only_token_captchas_are_supported() {
    let solver = TwoCaptchaSolver::new(None).unwrap();
    for (kind, supported) in [
        (ChallengeKind::CloudflareTurnstile, true),
        (ChallengeKind::HCaptcha, true),
        (ChallengeKind::ReCaptcha, true),
        (ChallengeKind::CloudflareInterstitial, false),
        (ChallengeKind::DataDome, false),
        (ChallengeKind::RateLimited, false),
    ] {
        assert_eq!(solver.supports(kind), supported);
    }
}
