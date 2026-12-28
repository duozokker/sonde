//! Solving a captcha that stands in the way of a render.

use crate::page::Tab;
use serde_json::json;
use sonde_proto::{
    CaptchaSolveRequest, CaptchaSolver, ChallengeKind, ErrorCode, Fetcher, HeaderList, PageAction,
    SondeError, SondeResult, Url,
};
use std::sync::Arc;
use tokio::time::{Instant, timeout_at};

const PLACE: &str = include_str!("challenge.js");

pub(crate) struct ChallengeSolver {
    /// Classifies the rendered page.
    pub fetcher: Arc<dyn Fetcher>,
    pub captcha: Arc<dyn CaptchaSolver>,
}

/// Solves at most one captcha and hands it to the page. `false`: there was none this
/// solver can do, or its site key is not in the page; the page's verdict still tells.
pub(crate) async fn solve(
    solver: Option<&ChallengeSolver>,
    tab: &Tab,
    status: u16,
    headers: &HeaderList,
    page: &serde_json::Value,
    deadline: Instant,
) -> SondeResult<bool> {
    let Some(solver) = solver else {
        return Err(SondeError::new(
            ErrorCode::NotConfigured,
            "no captcha solver is configured",
        ));
    };
    let html = page["html"].as_str().unwrap_or_default();
    let found = solver.fetcher.classify(status, headers, html.as_bytes());
    if !solver.captcha.supports(found.kind) {
        return Ok(false);
    }
    let (Some(site_key), Some(mut page_url)) = (
        found.site_key,
        page["url"].as_str().and_then(|u| Url::parse(u).ok()),
    ) else {
        return Ok(false);
    };
    // Providers need the site, not what a query may carry.
    page_url.set_query(None);
    page_url.set_fragment(None);

    // Before paying for it.
    if place(tab, found.kind, None).await?.is_none() {
        return Err(failed("the page has no place for a captcha solution"));
    }
    let request = CaptchaSolveRequest {
        kind: found.kind,
        page_url,
        site_key,
        action: found.action,
        cdata: None,
        page_data: None,
        user_agent: None,
        // Its credentials are none of the provider's business.
        proxy: None,
    };
    let solved = timeout_at(deadline, solver.captcha.solve(request))
        .await
        .map_err(|_| {
            SondeError::new(ErrorCode::Timeout, "the captcha was not solved in time")
                .with_fix("Raise timeout_ms to 120000, or request a human takeover.")
        })??;
    match place(tab, found.kind, Some(solved.token.expose())).await? {
        Some(how) => tracing::debug!(kind = ?found.kind, how, "captcha solution handed over"),
        None => return Err(failed("the captcha disappeared while it was being solved")),
    }
    Ok(true)
}

/// Returns how the token was (or would be) handed over, after the page has settled.
async fn place(
    tab: &Tab,
    kind: ChallengeKind,
    token: Option<&str>,
) -> SondeResult<Option<&'static str>> {
    let expression = format!("({PLACE})({}, {})", json!(kind), json!(token));
    let how = tab.perform(&PageAction::Evaluate { expression }).await;
    // Submitting can replace the page before the answer arrives.
    let how = match how {
        Err(e) if token.is_some() && crate::page::is_lost_context(&e) => return Ok(Some("submit")),
        other => other?,
    };
    Ok(["callback", "submit", "fill"]
        .into_iter()
        .find(|h| how.as_ref().is_some_and(|v| v == h)))
}

fn failed(message: &str) -> SondeError {
    SondeError::new(ErrorCode::CaptchaFailed, message)
        .with_fix("Open a browser session, or request a human takeover.")
}
