//! Browserbase v1 sessions, plus Sonde's `act`.

use crate::{
    ApiResult, ApiState, SessionMeta, SessionTimes, SigningKey, auth::api_token, error::ApiJson,
    lock, unknown::Unknown,
};
use axum::{
    Json,
    extract::{Path, RawQuery, State},
    http::StatusCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sonde_proto::{
    CreateSessionRequest, ErrorCode, PageActionRequest, PageSnapshot, ProxyConfig, Sensitive,
    SessionInfo, SessionState, SondeConfig, SondeError, SondeResult, Viewport,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Instant,
};
use tokio::sync::broadcast::error::RecvError;

/// Browserbase's limit, in characters of JSON.
const MAX_USER_METADATA: usize = 512;
/// More sessions than this are only remembered while they run.
const REMEMBERED_SESSIONS: usize = 256;
const REMEMBERED_TIMES: usize = 1024;
/// Between the clock that `expiresAt` was read from and the timer that ends the session.
const EXPIRY_SLACK: TimeDelta = TimeDelta::seconds(1);

const NO_EXTENSIONS: &str = "Browser extensions cannot be loaded. Drop it.";
const NO_RECORDINGS: &str = "Sessions are not recorded. Drop it, or watch the live view.";
const SESSION_FIXES: &[(&str, &str)] = &[
    ("extensionId", NO_EXTENSIONS),
    ("stagehand", NO_EXTENSIONS),
    (
        "proxySettings",
        "Certificates cannot be added. Use a proxy that does not intercept TLS.",
    ),
    ("region", "The browser runs on the server itself. Drop it."),
    ("labels", "Use `userMetadata`."),
];
const SETTINGS_FIXES: &[(&str, &str)] = &[
    (
        "allowedDomains",
        "Navigation is not restricted to domains. Restrict it in the agent, or drop this.",
    ),
    ("extensionId", NO_EXTENSIONS),
    ("recordSession", NO_RECORDINGS),
    ("logSession", NO_RECORDINGS),
    (
        "solveCaptchas",
        "Use POST /v1/sessions/{id}/takeover to let a human solve them.",
    ),
    ("verified", "Use `advancedStealth`."),
    ("os", "The browser runs on Linux. Drop it."),
    ("size", "Only `regular` exists. Drop it."),
];

/// A proxy URL, or `{server, username, password}` with an optional Browserbase `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProxySpec {
    Url(Sensitive),
    Parts(ProxyParts),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ProxyParts {
    /// `external`, `browserbase` or `none`.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<Sensitive>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<Sensitive>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<Sensitive>,
    /// Not supported: a session has one proxy for all domains.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_pattern: Option<String>,
    /// Not supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geolocation: Option<Map<String, Value>>,
    /// Not supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_id: Option<String>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl ProxySpec {
    /// `None` is a direct connection.
    fn resolve(&self, config: &SondeConfig) -> SondeResult<Option<ProxyConfig>> {
        let parts = match self {
            Self::Url(url) => return ProxyConfig::parse(url.expose()).map(Some),
            Self::Parts(parts) => parts,
        };
        parts.unknown.refuse(&[])?;
        if parts.domain_pattern.is_some() {
            return Err(
                SondeError::invalid("`domainPattern` is not supported for proxies").with_fix(
                    "A session uses one proxy for every domain. Create one session per proxy.",
                ),
            );
        }
        if parts.proxy_id.is_some() || parts.geolocation.as_ref().is_some_and(|g| !g.is_empty()) {
            return Err(SondeError::invalid(
                "`geolocation` and `proxyId` are not supported for proxies",
            )
            .with_fix("Pass a proxy of type `external` that exits where you need it."));
        }
        match parts.kind.as_deref() {
            // Browserbase's own proxies map to the operator's default proxy.
            Some("browserbase") => default_proxy(config).map(Some),
            Some("none") if config.default_proxy.is_some() => Err(SondeError::invalid(
                "a proxy of type `none` cannot bypass the server's default proxy",
            )
            .with_fix("Drop `proxies`, or unset the server's default_proxy.")),
            Some("none") => Ok(None),
            Some("external") | None => {
                let server = parts
                    .server
                    .as_ref()
                    .ok_or_else(|| SondeError::invalid("proxy needs a `server`"))?;
                let mut proxy = ProxyConfig::parse(server.expose())?;
                if let Some(v) = &parts.username {
                    proxy.username = Some(v.expose().into());
                }
                if let Some(v) = &parts.password {
                    proxy.password = Some(v.expose().into());
                }
                Ok(Some(proxy))
            }
            Some(_) => Err(SondeError::invalid("unknown proxy type")
                .with_fix("Use `external`, `browserbase` or `none`.")),
        }
    }
}

fn default_proxy(config: &SondeConfig) -> SondeResult<ProxyConfig> {
    let proxy = config
        .default_proxy
        .as_ref()
        .or(config.fallback_proxies.first());
    proxy.cloned().ok_or_else(|| {
        SondeError::new(ErrorCode::NotConfigured, "no default proxy is configured")
            .with_fix("Set default_proxy, or pass a proxy of type `external`.")
    })
}

/// `proxies`: `true`, `false` or a list. The first rule that fits a domain applies, so a
/// first rule without `domainPattern` decides for all of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Proxies {
    Flag(bool),
    List(Vec<ProxySpec>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserContext {
    pub id: String,
    /// A profile is always saved here. `false` is refused; without a value, which means
    /// `false` to Browserbase, the session is created with a warning.
    pub persist: Option<bool>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserSettings {
    pub context: Option<BrowserContext>,
    pub viewport: Option<Viewport>,
    pub advanced_stealth: Option<bool>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

/// Browserbase's create body; Sonde's native `snake_case` names work too.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserbaseCreateSession {
    #[serde(alias = "project_id")]
    pub project_id: Option<String>,
    #[serde(alias = "browser_settings")]
    pub browser_settings: Option<BrowserSettings>,
    /// Seconds.
    #[serde(alias = "timeout_secs")]
    pub timeout: Option<u64>,
    #[serde(alias = "keep_alive")]
    pub keep_alive: Option<bool>,
    pub proxies: Option<Proxies>,
    pub proxy: Option<ProxySpec>,
    #[serde(alias = "profile_id")]
    pub profile_id: Option<String>,
    pub viewport: Option<Viewport>,
    pub stealth: Option<bool>,
    #[serde(alias = "user_agent")]
    pub user_agent: Option<String>,
    #[serde(alias = "user_metadata")]
    pub user_metadata: Option<Value>,
    #[serde(flatten)]
    pub unknown: Unknown,
}

impl BrowserbaseCreateSession {
    fn warnings(&self) -> Vec<String> {
        let context = self
            .browser_settings
            .as_ref()
            .and_then(|s| s.context.as_ref());
        context
            .filter(|c| c.persist.is_none())
            .map(|_| {
                "Changes to the context are saved, unlike Browserbase's default. Set \
                 browserSettings.context.persist to true to confirm."
                    .into()
            })
            .into_iter()
            .collect()
    }

    pub fn to_create_request(&self, config: &SondeConfig) -> SondeResult<CreateSessionRequest> {
        let mut out = CreateSessionRequest::default();
        let settings = self.browser_settings.clone().unwrap_or_default();
        self.unknown.refuse(SESSION_FIXES)?;
        settings
            .unknown
            .without_value("size", "regular")
            .without_value("os", "linux")
            .refuse(SETTINGS_FIXES)?;
        if let Some(context) = &settings.context {
            context.unknown.refuse(&[])?;
            if context.persist == Some(false) {
                return Err(SondeError::invalid(
                    "a context with `persist: false` is not supported: changes are always saved",
                )
                .with_fix(
                    "Set browserSettings.context.persist to true, or drop the context for a \
                     temporary profile.",
                ));
            }
        }
        if let Some(metadata) = &self.user_metadata
            && metadata.to_string().chars().count() > MAX_USER_METADATA
        {
            return Err(SondeError::invalid("`userMetadata` is too large")
                .with_fix("Use at most 512 characters of JSON."));
        }
        out.profile_id = self.profile_id.clone().or(settings.context.map(|c| c.id));
        if let Some(v) = self.viewport.or(settings.viewport) {
            out.viewport = v;
        }
        if let Some(v) = self.timeout {
            out.timeout_secs = v;
        }
        if let Some(v) = self.stealth.or(settings.advanced_stealth.filter(|s| *s)) {
            out.stealth = v;
        }
        out.keep_alive = self.keep_alive.unwrap_or(false);
        out.user_agent = self.user_agent.clone();
        out.proxy = match (&self.proxy, &self.proxies) {
            (Some(spec), _) => spec.resolve(config)?,
            (None, Some(Proxies::Flag(true))) => Some(default_proxy(config)?),
            (None, Some(Proxies::List(list))) => {
                list.first().map_or(Ok(None), |s| s.resolve(config))?
            }
            _ => None,
        };
        Ok(out)
    }
}

/// Whether an ended session ran out of time is decided in [`session`].
pub const fn status_name(state: SessionState) -> &'static str {
    match state {
        SessionState::Starting => "PENDING",
        SessionState::Ready | SessionState::InTakeover | SessionState::Closing => "RUNNING",
        SessionState::Closed => "COMPLETED",
        SessionState::Crashed => "ERROR",
    }
}

/// A Browserbase session object that also carries every [`SessionInfo`] field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrowserbaseSession {
    #[serde(flatten)]
    pub info: SessionInfo,
    pub status: String,
    #[serde(rename = "projectId")]
    pub project_id: String,
    #[serde(rename = "keepAlive")]
    pub keep_alive: bool,
    /// With `api_token` set it carries a key for this one session, so the stock
    /// `connectOverCDP(session.connectUrl)` works. `cdp_ws_url` never does. A takeover
    /// ends the key; `GET /v1/sessions/{id}` has a new one afterwards.
    #[serde(rename = "connectUrl")]
    pub connect_url: Sensitive,
    #[serde(rename = "liveViewUrl")]
    pub live_view_url: String,
    #[serde(rename = "createdAt")]
    pub created_at: DateTime<Utc>,
    #[serde(rename = "updatedAt")]
    pub updated_at: DateTime<Utc>,
    /// Left out if the session ended before the gateway began to watch.
    #[serde(rename = "endedAt", default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(rename = "startedAt")]
    pub started_at: DateTime<Utc>,
    #[serde(rename = "expiresAt")]
    pub expires_at: DateTime<Utc>,
    #[serde(rename = "contextId")]
    pub context_id: Option<String>,
    #[serde(rename = "userMetadata")]
    pub user_metadata: Option<Value>,
    /// `null` with a proxy: its traffic is not measured.
    #[serde(rename = "proxyBytes")]
    pub proxy_bytes: Option<u64>,
    pub region: String,
}

/// What only the answer to a create request has.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserbaseCreated {
    #[serde(flatten)]
    pub session: BrowserbaseSession,
    /// The key in `connectUrl`; `null` if the server has no `api_token`.
    pub signing_key: Option<Sensitive>,
    /// Always `null`: there is no WebDriver endpoint.
    pub selenium_remote_url: Option<String>,
    /// Sonde extension.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn session(
    info: SessionInfo,
    meta: Option<SessionMeta>,
    times: Option<SessionTimes>,
) -> BrowserbaseSession {
    let meta = meta.unwrap_or_default();
    let times = times.unwrap_or_default();
    let timed_out = info.state == SessionState::Closed
        && !times.released
        && times
            .ended
            .is_some_and(|ended| ended + EXPIRY_SLACK >= info.expires_at);
    BrowserbaseSession {
        status: if timed_out {
            "TIMED_OUT".into()
        } else {
            status_name(info.state).into()
        },
        project_id: meta.project_id.unwrap_or_else(|| "sonde".into()),
        keep_alive: meta.keep_alive,
        connect_url: match meta.signing_key.filter(SigningKey::is_valid) {
            Some(key) => format!("{}?signingKey={}", info.cdp_ws_url, key.key.expose()).into(),
            None => info.cdp_ws_url.as_str().into(),
        },
        live_view_url: info.live_view_url.clone(),
        created_at: info.created_at,
        updated_at: times.updated.unwrap_or(info.created_at),
        ended_at: times.ended.filter(|_| info.state.is_terminal()),
        started_at: info.created_at,
        expires_at: info.expires_at,
        context_id: info.profile_id.clone(),
        user_metadata: meta.user_metadata,
        proxy_bytes: (!info.has_proxy).then_some(0),
        region: "local".into(),
        info,
    }
}

fn note(times: &mut HashMap<String, SessionTimes>, info: &SessionInfo) {
    let now = Utc::now();
    let entry = times.entry(info.id.clone()).or_default();
    entry.updated = Some(now);
    if info.state.is_terminal() {
        entry.ended.get_or_insert(now);
    }
    if times.len() > REMEMBERED_TIMES {
        let ended = times.iter().filter(|(_, t)| t.ended.is_some());
        let oldest = ended.min_by_key(|(_, t)| t.ended).map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            times.remove(&id);
        }
    }
}

/// The pool knows a session's state but not since when, so write down when it changes.
fn watch(state: &ApiState) {
    if state.watching.swap(true, Relaxed) {
        return;
    }
    let mut events = state.runtime().browser().subscribe();
    let times = Arc::clone(&state.times);
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(info) => note(&mut lock(&times), &info),
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    });
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct CreateContext {
    project_id: Option<String>,
    #[serde(flatten)]
    unknown: Unknown,
}

/// Browserbase's fields for uploading a profile are left out: that is not possible here.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextCreated {
    id: String,
    project_id: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// A context is a persistent profile. Its directory appears with the first session that
/// uses it, so making one only takes a name nobody else has.
pub(crate) async fn create_context(
    ApiJson(body): ApiJson<CreateContext>,
) -> ApiResult<(StatusCode, Json<ContextCreated>)> {
    body.unknown.refuse(&[(
        "name",
        "Contexts have an id only. Keep the name on your side.",
    )])?;
    let now = Utc::now();
    let created = ContextCreated {
        id: format!("ctx_{}", hex::encode(rand::random::<[u8; 16]>())),
        project_id: body.project_id.unwrap_or_else(|| "sonde".into()),
        created_at: now,
        updated_at: now,
    };
    Ok((StatusCode::CREATED, Json(created)))
}

/// A key for `connectUrl`, good until the next takeover. None without an `api_token`, or
/// while no agent may connect.
async fn new_key(state: &ApiState, id: &str) -> Option<SigningKey> {
    api_token(state.config())?;
    let lease = state.runtime().browser().acquire_cdp(id).await.ok()?;
    Some(SigningKey {
        key: hex::encode(rand::random::<[u8; 32]>()).into(),
        revoked: lease.revoked,
    })
}

pub(crate) async fn create(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<BrowserbaseCreateSession>,
) -> ApiResult<(StatusCode, Json<BrowserbaseCreated>)> {
    let request = body.to_create_request(state.config())?;
    let warnings = body.warnings();
    watch(&state);
    let before = Instant::now();
    let keep_alive = request.keep_alive;
    let info = state.runtime().browser().create(request).await?;
    let meta = SessionMeta {
        project_id: body.project_id,
        keep_alive,
        user_metadata: body.user_metadata,
        created: Some(Instant::now()),
        signing_key: new_key(&state, &info.id).await,
        ..SessionMeta::default()
    };
    let remembered = {
        let mut sessions = state.sessions();
        sessions.insert(info.id.clone(), meta.clone());
        sessions.len()
    };
    if remembered > REMEMBERED_SESSIONS
        && let Ok(all) = state.runtime().browser().list().await
    {
        forget_ended(&mut state.sessions(), &all, before);
    }
    let created = BrowserbaseCreated {
        signing_key: meta.signing_key.as_ref().map(|key| key.key.clone()),
        selenium_remote_url: None,
        warnings,
        session: session(info, Some(meta), None),
    };
    Ok((StatusCode::CREATED, Json(created)))
}

/// Drop what is known about sessions the pool has forgotten, and about the oldest ended
/// ones beyond [`REMEMBERED_SESSIONS`]. `all` was listed after `before`; sessions created
/// since then may be missing from it.
fn forget_ended(sessions: &mut HashMap<String, SessionMeta>, all: &[SessionInfo], before: Instant) {
    let known: HashSet<&str> = all.iter().map(|s| s.id.as_str()).collect();
    let is_new = |m: &SessionMeta| m.created.is_some_and(|created| created >= before);
    sessions.retain(|id, m| known.contains(id.as_str()) || is_new(m));
    let excess = sessions.len().saturating_sub(REMEMBERED_SESSIONS);
    let mut ended: Vec<_> = all
        .iter()
        .filter(|s| s.state.is_terminal())
        .filter_map(|s| Some((sessions.get(&s.id)?.created, &s.id)))
        .collect();
    ended.sort_unstable();
    for (_, id) in ended.into_iter().take(excess) {
        sessions.remove(id);
    }
}

/// `user_metadata['key']:'value'`, the one query Browserbase documents.
fn metadata_query(q: &str) -> SondeResult<(&str, &str)> {
    q.trim()
        .strip_prefix("user_metadata['")
        .and_then(|rest| rest.strip_suffix('\''))
        .and_then(|rest| rest.split_once("']:'"))
        .filter(|(key, value)| !key.contains('\'') && !value.contains('\''))
        .ok_or_else(|| {
            SondeError::invalid("unsupported session query")
                .with_fix("Use q=user_metadata['key']:'value' with a single key.")
        })
}

/// `?status=RUNNING` and `?q=user_metadata['key']:'value'` filter as Browserbase does.
pub(crate) async fn list(
    State(state): State<ApiState>,
    RawQuery(query): RawQuery,
) -> ApiResult<Json<Vec<BrowserbaseSession>>> {
    let query = query.unwrap_or_default();
    let param = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    };
    let status = param("status");
    let q = param("q");
    let wanted = q.as_deref().map(metadata_query).transpose()?;
    watch(&state);
    let before = Instant::now();
    let all = state.runtime().browser().list().await?;
    let times = lock(&state.times).clone();
    let mut meta = state.sessions();
    forget_ended(&mut meta, &all, before);
    let out = all
        .into_iter()
        .map(|info| {
            let m = meta.get(&info.id).cloned();
            let t = times.get(&info.id).copied();
            session(info, m, t)
        })
        .filter(|s| status.as_ref().is_none_or(|want| *want == s.status))
        .filter(|s| {
            wanted.is_none_or(|(key, value)| {
                let metadata = s.user_metadata.as_ref();
                metadata.and_then(|m| m.get(key)?.as_str()) == Some(value)
            })
        })
        .collect();
    Ok(Json(out))
}

fn with_meta(state: &ApiState, info: SessionInfo) -> Json<BrowserbaseSession> {
    let meta = state.sessions().get(&info.id).cloned();
    let times = lock(&state.times).get(&info.id).copied();
    Json(session(info, meta, times))
}

pub(crate) async fn get(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<BrowserbaseSession>> {
    watch(&state);
    let info = state.runtime().browser().get(&id).await?;
    let has_key = |meta: &SessionMeta| meta.signing_key.as_ref().is_some_and(SigningKey::is_valid);
    let lost_key = state.sessions().get(&id).is_some_and(|m| !has_key(m));
    if lost_key && info.state == SessionState::Ready {
        // A takeover is over: whoever holds the API token gets a new key.
        let new = new_key(&state, &id).await;
        if let Some(meta) = state.sessions().get_mut(&id)
            && !has_key(meta)
        {
            meta.signing_key = new;
        }
    }
    Ok(with_meta(&state, info))
}

/// Browserbase's live view links. They open the read-only view of this one session and
/// nothing else. `wsUrl` needs the API token as a header (`connectUrl` does not).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLiveUrls {
    pub debugger_url: String,
    pub debugger_fullscreen_url: String,
    /// Always empty. Tabs are only visible to an agent's CDP client, and connecting one
    /// from here could end the session, or look over the shoulder of a human in control.
    pub pages: [(); 0],
    pub ws_url: String,
}

pub(crate) async fn debug(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<SessionLiveUrls>> {
    let info = state.runtime().browser().get(&id).await?;
    if info.state.is_terminal() {
        return Err(
            SondeError::new(ErrorCode::Conflict, "the session has ended")
                .with_fix("Create a new session.")
                .into(),
        );
    }
    Ok(Json(SessionLiveUrls {
        debugger_url: info.live_view_url.clone(),
        debugger_fullscreen_url: info.live_view_url,
        pages: [],
        ws_url: info.cdp_ws_url,
    }))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct UpdateSession {
    status: Option<String>,
}

/// `{"status":"REQUEST_RELEASE"}` ends the session.
pub(crate) async fn update(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<UpdateSession>,
) -> ApiResult<Json<BrowserbaseSession>> {
    if body.status.as_deref() != Some("REQUEST_RELEASE") {
        return Err(SondeError::invalid("unsupported session update")
            .with_fix("Send {\"status\":\"REQUEST_RELEASE\"} to close the session.")
            .into());
    }
    release(State(state), Path(id)).await
}

pub(crate) async fn release(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<BrowserbaseSession>> {
    watch(&state);
    let pool = state.runtime().browser();
    let had_ended = pool.get(&id).await?.state.is_terminal();
    let info = pool.close(&id).await?;
    if !had_ended {
        let mut times = lock(&state.times);
        note(&mut times, &info);
        times.entry(id).or_default().released = true;
    }
    Ok(with_meta(&state, info))
}

/// The snapshot is untrusted page content.
pub(crate) async fn act(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<PageActionRequest>,
) -> ApiResult<Json<PageSnapshot>> {
    Ok(Json(state.runtime().browser().act(&id, body).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonde_proto::{SondeRuntime, mock::MockRuntime};
    use std::sync::Arc;

    #[tokio::test]
    async fn released_sessions_are_not_remembered_forever() {
        let state = ApiState::new(Arc::new(MockRuntime::default()));
        let body = || BrowserbaseCreateSession {
            user_metadata: Some(serde_json::json!({ "run": "7" })),
            ..BrowserbaseCreateSession::default()
        };
        let mut ids = Vec::new();
        for i in 0..REMEMBERED_SESSIONS + 20 {
            let made = create(State(state.clone()), ApiJson(body())).await;
            let (_, Json(made)) = made.expect("create");
            // The first one keeps running.
            if i > 0 {
                let id = Path(made.session.info.id.clone());
                let _ = release(State(state.clone()), id).await.expect("release");
            }
            ids.push(made.session.info.id);
        }
        let sessions = state.sessions();
        assert_eq!(sessions.len(), REMEMBERED_SESSIONS);
        assert!(sessions.contains_key(&ids[0]), "still running");
        assert!(!sessions.contains_key(&ids[1]), "the oldest that ended");
        assert!(sessions.contains_key(ids.last().expect("id")));
    }

    #[tokio::test]
    async fn sessions_report_when_and_why_they_ended() {
        let runtime = Arc::new(MockRuntime::default());
        let state = ApiState::new(runtime.clone());
        let start = |secs| {
            let body = BrowserbaseCreateSession {
                timeout: Some(secs),
                ..BrowserbaseCreateSession::default()
            };
            create(State(state.clone()), ApiJson(body))
        };
        let read = |id: &str| get(State(state.clone()), Path(id.to_owned()));
        let (_, Json(expiring)) = start(0).await.expect("create");
        let (_, Json(closed)) = start(600).await.expect("create");
        let (_, Json(released)) = start(0).await.expect("create");
        let id = |made: &BrowserbaseCreated| made.session.info.id.clone();
        let running = read(&id(&closed)).await.expect("get");
        assert_eq!(
            (running.ended_at, running.status.as_str()),
            (None, "RUNNING")
        );

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        // What the pool does when the time is up, and when another client closes it.
        for made in [&expiring, &closed] {
            runtime.browser().close(&id(made)).await.expect("close");
        }
        let _ = release(State(state.clone()), Path(id(&released))).await;
        tokio::task::yield_now().await;
        for (made, status) in [
            (&expiring, "TIMED_OUT"),
            (&closed, "COMPLETED"),
            (&released, "COMPLETED"),
        ] {
            let now = read(&id(made)).await.expect("get");
            assert_eq!(now.status, status);
            assert!(now.updated_at > now.created_at);
            assert!(now.ended_at.is_some_and(|ended| ended <= now.updated_at));
        }
        // Releasing a session that ran out of time does not rewrite what happened.
        let late = release(State(state.clone()), Path(id(&expiring))).await;
        assert_eq!(late.expect("release").status, "TIMED_OUT");
    }

    #[test]
    fn times_are_bounded_and_running_sessions_kept() {
        let mut times = HashMap::new();
        let mut info = SessionInfo {
            id: "running".into(),
            state: SessionState::Ready,
            cdp_ws_url: String::new(),
            live_view_url: String::new(),
            created_at: Utc::now(),
            expires_at: Utc::now(),
            profile_id: None,
            has_proxy: false,
        };
        note(&mut times, &info);
        info.state = SessionState::Closed;
        for i in 0..REMEMBERED_TIMES + 10 {
            info.id = format!("ended{i}");
            note(&mut times, &info);
        }
        assert_eq!(times.len(), REMEMBERED_TIMES);
        assert!(times.contains_key("running"));
    }

    #[test]
    fn metadata_queries() {
        assert_eq!(
            metadata_query("user_metadata['env']:'staging'").expect("query"),
            ("env", "staging")
        );
        for bad in [
            "",
            "env:staging",
            "status:'RUNNING'",
            "user_metadata['a']:'b",
            "user_metadata['a']:'",
            "user_metadata['a']:'b' AND user_metadata['c']:'d'",
        ] {
            assert!(metadata_query(bad).is_err(), "{bad}");
        }
    }
}
