//! `screenshot` through a browser session of its own.

use sonde_proto::{
    CreateSessionRequest, PageAction, PageActionRequest, ScrapeRequest, SondeError, SondeResult,
    SondeRuntime, Viewport,
};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};

/// Sessions end by themselves this long after the request should have.
const SPARE_SECS: u64 = 30;

/// Whether a session can load the page the way the request wants it.
pub(crate) fn check(request: &ScrapeRequest) -> SondeResult<()> {
    let refused = if !request.options.headers.0.is_empty() {
        "headers"
    } else if request.options.solve_challenges {
        "solveChallenges"
    } else {
        return Ok(());
    };
    Err(
        SondeError::invalid(format!("`screenshot` cannot be combined with `{refused}`"))
            .with_fix("Ask for the screenshot in a request of its own."),
    )
}

/// Loads the page and returns a PNG as a `data:` URL.
pub(crate) async fn take(
    runtime: Arc<dyn SondeRuntime>,
    request: &ScrapeRequest,
    viewport: Viewport,
) -> SondeResult<String> {
    let url = request.url.clone();
    let wait = Duration::from_millis(request.options.wait_ms);
    let limit_ms = request.options.timeout_ms;
    let limit = Duration::from_millis(limit_ms);
    let session = CreateSessionRequest {
        viewport,
        proxy: request.options.proxy.clone(),
        timeout_secs: limit.as_secs() + SPARE_SECS,
        ..CreateSessionRequest::default()
    };
    // A task, so that the session is closed even if the client hangs up meanwhile.
    let task = tokio::spawn(async move {
        let pool = runtime.browser();
        let id = pool.create(session).await?.id;
        let shoot = async {
            let action = |action, screenshot| PageActionRequest { action, screenshot };
            let open = action(PageAction::Navigate { url }, wait.is_zero());
            let mut page = pool.act(&id, open).await?;
            if !wait.is_zero() {
                sleep(wait).await;
                page = pool.act(&id, action(PageAction::Snapshot, true)).await?;
            }
            let png = page.screenshot_png_base64;
            png.ok_or_else(|| SondeError::internal("the browser returned no screenshot"))
        };
        let shot = timeout(limit, shoot).await;
        if let Err(error) = pool.close(&id).await {
            tracing::warn!(session = %id, %error, "screenshot session not closed");
        }
        shot.map_err(|_| SondeError::timeout("screenshot", limit_ms))?
    });
    let png = task
        .await
        .map_err(|_| SondeError::internal("the screenshot task failed"))??;
    Ok(format!("data:image/png;base64,{png}"))
}
