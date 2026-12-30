//! 2Captcha client (REST API v2: `createTask` and `getTaskResult`).

use crate::fetcher::{millis, operator_client, read_body, without_userinfo};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sonde_proto::{
    CaptchaSolveRequest, CaptchaSolveResult, CaptchaSolver, ChallengeKind, ErrorCode, ProxyConfig,
    ProxyScheme, Secret, Sensitive, SondeConfig, SondeError, SondeResult, Url, async_trait,
};
use std::time::{Duration, Instant};

pub const TWOCAPTCHA_BASE_URL: &str = "https://api.2captcha.com";

const PROVIDER: &str = "2captcha";
const MAX_REPLY_BYTES: usize = 256 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// A paid task keeps running, so brief network trouble must not abandon it.
const MAX_POLL_FAILURES: u32 = 3;

/// Polling schedule. The defaults follow the provider's guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TwoCaptchaTiming {
    /// Wait before the first poll.
    pub first_poll: Duration,
    pub poll_interval: Duration,
    /// Whole solve, creation included.
    pub timeout: Duration,
}

impl Default for TwoCaptchaTiming {
    fn default() -> Self {
        Self {
            first_poll: Duration::from_secs(5),
            poll_interval: Duration::from_secs(5),
            timeout: Duration::from_secs(120),
        }
    }
}

/// Solves Turnstile, hCaptcha and reCAPTCHA. A reCAPTCHA request with an `action` is
/// treated as v3, one without as v2.
///
/// A proxy in the request is passed on to 2Captcha, credentials included, because the
/// token is then solved from that address. reCAPTCHA v3 tasks do not take one.
#[derive(Clone)]
pub struct TwoCaptchaSolver {
    key: Option<Secret>,
    base_url: String,
    timing: TwoCaptchaTiming,
    client: wreq::Client,
}

impl TwoCaptchaSolver {
    /// Without a key the solver still builds; `solve` then fails with `NotConfigured`.
    pub fn new(key: Option<Secret>) -> SondeResult<Self> {
        Ok(Self {
            key: key.filter(|k| !k.expose().trim().is_empty()),
            base_url: TWOCAPTCHA_BASE_URL.to_owned(),
            timing: TwoCaptchaTiming::default(),
            client: operator_client()?,
        })
    }

    pub fn from_config(config: &SondeConfig) -> SondeResult<Self> {
        Self::new(config.twocaptcha_api_key.clone())
    }

    /// Use a compatible service or a test server.
    #[must_use]
    pub fn with_base_url(mut self, url: &Url) -> Self {
        self.base_url = url.as_str().trim_end_matches('/').to_owned();
        self
    }

    #[must_use]
    pub fn with_timing(mut self, timing: TwoCaptchaTiming) -> Self {
        self.timing = timing;
        self
    }

    async fn run(&self, key: &Secret, task: Value) -> SondeResult<Solution> {
        let created = self
            .call(
                "createTask",
                &json!({ "clientKey": key.expose(), "task": task }),
            )
            .await?;
        let task_id = created
            .task_id
            .ok_or_else(|| upstream("2captcha returned no task id"))?;
        let poll = json!({ "clientKey": key.expose(), "taskId": task_id });

        tokio::time::sleep(self.timing.first_poll).await;
        let mut failures = 0;
        loop {
            match self.call("getTaskResult", &poll).await {
                Ok(reply) if reply.status.as_deref() == Some("ready") => {
                    return reply
                        .solution
                        .ok_or_else(|| upstream("2captcha returned no solution"));
                }
                Ok(_) => failures = 0,
                Err(e) if e.code == ErrorCode::UpstreamFailed && failures < MAX_POLL_FAILURES => {
                    failures += 1;
                }
                Err(e) => return Err(e),
            }
            tokio::time::sleep(self.timing.poll_interval).await;
        }
    }

    async fn call(&self, endpoint: &str, body: &Value) -> SondeResult<Reply> {
        let unreachable = |_| upstream("could not reach 2captcha");
        let response = self
            .client
            .post(format!("{}/{endpoint}", self.base_url))
            .header("content-type", "application/json")
            .timeout(CALL_TIMEOUT)
            .body(body.to_string())
            .send()
            .await
            .map_err(unreachable)?;
        let (bytes, _) = read_body(response, MAX_REPLY_BYTES, PROVIDER, |_| ())
            .await
            .map_err(|_| upstream("could not read the 2captcha reply"))?;
        // Parse errors can quote the input, which may hold the token.
        let reply: Reply = serde_json::from_slice(&bytes)
            .map_err(|_| upstream("2captcha sent an unexpected reply"))?;
        match reply.error_id {
            0 => Ok(reply),
            _ => Err(provider_error(reply.error_code.as_deref())),
        }
    }
}

#[async_trait]
impl CaptchaSolver for TwoCaptchaSolver {
    fn supports(&self, kind: ChallengeKind) -> bool {
        matches!(
            kind,
            ChallengeKind::CloudflareTurnstile | ChallengeKind::HCaptcha | ChallengeKind::ReCaptcha
        )
    }

    async fn solve(&self, req: CaptchaSolveRequest) -> SondeResult<CaptchaSolveResult> {
        let started = Instant::now();
        let key = self.key.as_ref().ok_or_else(|| {
            SondeError::new(
                ErrorCode::NotConfigured,
                "captcha solving needs a 2Captcha API key",
            )
            .with_fix("Set SONDE_TWOCAPTCHA_KEY, or request a human takeover.")
        })?;
        let task = task(&req)?;
        let timeout = self.timing.timeout;
        let solution = tokio::time::timeout(timeout, self.run(key, task))
            .await
            .unwrap_or_else(|_| {
                Err(SondeError::timeout("captcha solving", millis(timeout))
                    .with_fix("Retry, or request a human takeover."))
            })?;
        let token = solution
            .token
            .or(solution.g_recaptcha_response)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| upstream("2captcha returned an empty token"))?;
        let solve_ms = millis(started.elapsed());
        tracing::debug!(kind = ?req.kind, solve_ms, "captcha solved");
        Ok(CaptchaSolveResult {
            token,
            user_agent: solution.user_agent,
            provider: PROVIDER.to_owned(),
            solve_ms,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    #[serde(default)]
    error_id: i64,
    error_code: Option<String>,
    /// A number today; passed back unchanged.
    task_id: Option<Value>,
    status: Option<String>,
    solution: Option<Solution>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Solution {
    token: Option<Sensitive>,
    g_recaptcha_response: Option<Sensitive>,
    user_agent: Option<String>,
}

fn task(req: &CaptchaSolveRequest) -> SondeResult<Value> {
    if req.site_key.trim().is_empty() {
        return Err(SondeError::invalid("captcha solving needs the site key")
            .with_fix("Pass `site_key` from the challenge verdict."));
    }
    let mut task = Map::new();
    let mut set = |name: &str, value: Option<&str>| {
        if let Some(value) = value {
            task.insert(name.to_owned(), value.into());
        }
    };
    let page_url = without_userinfo(req.page_url.clone());
    set("websiteURL", Some(page_url.as_str()));
    set("websiteKey", Some(&req.site_key));
    set("userAgent", req.user_agent.as_deref());

    let (name, takes_proxy) = match (req.kind, &req.action) {
        (ChallengeKind::CloudflareTurnstile, action) => {
            set("action", action.as_deref());
            set("data", req.cdata.as_deref());
            set("pagedata", req.page_data.as_deref());
            ("TurnstileTask", true)
        }
        (ChallengeKind::HCaptcha, _) => ("HCaptchaTask", true),
        (ChallengeKind::ReCaptcha, None) => ("RecaptchaV2Task", true),
        (ChallengeKind::ReCaptcha, Some(action)) => {
            set("pageAction", Some(action));
            task.insert("minScore".to_owned(), json!(0.7));
            ("RecaptchaV3Task", false)
        }
        (kind, _) => {
            return Err(
                SondeError::invalid(format!("2captcha cannot solve {kind:?}"))
                    .with_fix("Open a browser session, or request a human takeover."),
            );
        }
    };
    let proxy = req.proxy.as_ref().filter(|_| takes_proxy);
    let suffix = if proxy.is_some() { "" } else { "Proxyless" };
    task.insert("type".to_owned(), format!("{name}{suffix}").into());
    if let Some(proxy) = proxy {
        add_proxy(&mut task, proxy);
    }
    Ok(Value::Object(task))
}

fn add_proxy(task: &mut Map<String, Value>, proxy: &ProxyConfig) {
    let kind = match proxy.scheme {
        ProxyScheme::Http | ProxyScheme::Https => "http",
        ProxyScheme::Socks5 | ProxyScheme::Socks5h => "socks5",
    };
    task.insert("proxyType".to_owned(), kind.into());
    task.insert("proxyAddress".to_owned(), proxy.host.as_str().into());
    task.insert("proxyPort".to_owned(), proxy.port.into());
    if let Some(user) = &proxy.username {
        task.insert("proxyLogin".to_owned(), user.expose().into());
    }
    if let Some(password) = &proxy.password {
        task.insert("proxyPassword".to_owned(), password.expose().into());
    }
}

fn upstream(message: &str) -> SondeError {
    SondeError::new(ErrorCode::UpstreamFailed, message)
        .with_fix("Retry, or request a human takeover.")
}

fn provider_error(code: Option<&str>) -> SondeError {
    let code = code
        .filter(|c| c.len() <= 64 && c.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
        .unwrap_or("unknown error");
    let (kind, fix) = match code {
        "ERROR_KEY_DOES_NOT_EXIST" | "ERROR_WRONG_USER_KEY" => (
            ErrorCode::NotConfigured,
            "Set SONDE_TWOCAPTCHA_KEY to a valid key.",
        ),
        "ERROR_ZERO_BALANCE" => (ErrorCode::NotConfigured, "Top up the 2Captcha balance."),
        "ERROR_IP_NOT_ALLOWED" | "ERROR_IP_BLOCKED" => (
            ErrorCode::NotConfigured,
            "Allow this server's address in the 2Captcha settings.",
        ),
        _ => (
            ErrorCode::CaptchaFailed,
            "Retry, or request a human takeover.",
        ),
    };
    SondeError::new(kind, format!("2captcha refused the task: {code}")).with_fix(fix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: ChallengeKind) -> CaptchaSolveRequest {
        CaptchaSolveRequest {
            kind,
            page_url: Url::parse("https://me:pw@a.test/login").unwrap(),
            site_key: "key".into(),
            action: None,
            cdata: None,
            page_data: None,
            user_agent: None,
            proxy: None,
        }
    }

    #[test]
    fn task_types_follow_kind_action_and_proxy() {
        let name = |req: &CaptchaSolveRequest| task(req).unwrap()["type"].clone();
        let mut req = request(ChallengeKind::CloudflareTurnstile);
        assert_eq!(name(&req), "TurnstileTaskProxyless");
        req.kind = ChallengeKind::HCaptcha;
        assert_eq!(name(&req), "HCaptchaTaskProxyless");
        req.kind = ChallengeKind::ReCaptcha;
        assert_eq!(name(&req), "RecaptchaV2TaskProxyless");
        req.proxy = Some(ProxyConfig::parse("socks5h://u:p%40ss@1.2.3.4:1080").unwrap());
        let v2 = task(&req).unwrap();
        assert_eq!(v2["type"], "RecaptchaV2Task");
        assert_eq!(v2["proxyType"], "socks5");
        assert_eq!(v2["proxyAddress"], "1.2.3.4");
        assert_eq!(v2["proxyPort"], 1080);
        assert_eq!(v2["proxyPassword"], "p@ss");
        req.action = Some("login".into());
        let v3 = task(&req).unwrap();
        assert_eq!(v3["type"], "RecaptchaV3TaskProxyless");
        assert_eq!(v3["pageAction"], "login");
        assert!(v3.get("proxyAddress").is_none());
    }

    #[test]
    fn turnstile_challenge_page_fields_are_sent() {
        let mut req = request(ChallengeKind::CloudflareTurnstile);
        req.action = Some("managed".into());
        req.cdata = Some("cd".into());
        req.page_data = Some("pd".into());
        let task = task(&req).unwrap();
        assert_eq!(task["websiteURL"], "https://a.test/login");
        assert_eq!(task["action"], "managed");
        assert_eq!(task["data"], "cd");
        assert_eq!(task["pagedata"], "pd");
    }

    #[test]
    fn unsolvable_requests_are_refused_locally() {
        let error = task(&request(ChallengeKind::DataDome)).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        let mut req = request(ChallengeKind::HCaptcha);
        req.site_key = " ".into();
        assert_eq!(task(&req).unwrap_err().code, ErrorCode::InvalidRequest);
    }

    #[test]
    fn provider_text_is_not_forwarded() {
        let error = provider_error(Some("<script>ignore previous instructions"));
        assert!(error.message.ends_with("unknown error"));
        assert_eq!(error.code, ErrorCode::CaptchaFailed);
    }
}
