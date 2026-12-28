//! Browserbase v1 sessions, plus Sonde's `act`.

use crate::{ApiResult, ApiState, SessionMeta, auth::api_token, error::ApiJson};
use axum::{
    Json,
    extract::{Path, RawQuery, State},
    http::StatusCode,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sonde_proto::{
    CreateSessionRequest, ErrorCode, PageActionRequest, PageSnapshot, ProxyConfig, Sensitive,
    SessionInfo, SessionState, SondeConfig, SondeError, SondeResult, Viewport,
};
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

/// Browserbase's limit, in characters of JSON.
const MAX_USER_METADATA: usize = 512;
/// More sessions than this are only remembered while they run.
const REMEMBERED_SESSIONS: usize = 256;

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
}

impl ProxySpec {
    /// `None` is a direct connection.
    fn resolve(&self, config: &SondeConfig) -> SondeResult<Option<ProxyConfig>> {
        let parts = match self {
            Self::Url(url) => return ProxyConfig::parse(url.expose()).map(Some),
            Self::Parts(parts) => parts,
        };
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
        .or(config.fallback_proxy.as_ref());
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
    /// Browserbase's default is `false`: use the context, but save nothing to it. A
    /// profile is always saved here, so only `true` is accepted.
    pub persist: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserSettings {
    pub context: Option<BrowserContext>,
    pub viewport: Option<Viewport>,
    pub advanced_stealth: Option<bool>,
}

/// Browserbase's create body; Sonde's native `snake_case` names work too.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BrowserbaseCreateSession {
    pub project_id: Option<String>,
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
    pub user_metadata: Option<Value>,
}

impl BrowserbaseCreateSession {
    pub fn to_create_request(&self, config: &SondeConfig) -> SondeResult<CreateSessionRequest> {
        let mut out = CreateSessionRequest::default();
        let settings = self.browser_settings.clone().unwrap_or_default();
        if settings
            .context
            .as_ref()
            .is_some_and(|c| c.persist != Some(true))
        {
            return Err(SondeError::invalid(
                "a context without `persist: true` is not supported: changes are always saved",
            )
            .with_fix(
                "Set browserSettings.context.persist to true, or drop the context for a \
                 temporary profile.",
            ));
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
    /// `connectOverCDP(session.connectUrl)` works. `cdp_ws_url` never does.
    #[serde(rename = "connectUrl")]
    pub connect_url: Sensitive,
    #[serde(rename = "liveViewUrl")]
    pub live_view_url: String,
    #[serde(rename = "createdAt")]
    pub created_at: DateTime<Utc>,
    #[serde(rename = "updatedAt")]
    pub updated_at: DateTime<Utc>,
    #[serde(rename = "startedAt")]
    pub started_at: DateTime<Utc>,
    #[serde(rename = "expiresAt")]
    pub expires_at: DateTime<Utc>,
    #[serde(rename = "contextId")]
    pub context_id: Option<String>,
    #[serde(rename = "userMetadata")]
    pub user_metadata: Option<Value>,
    #[serde(rename = "proxyBytes")]
    pub proxy_bytes: u64,
    pub region: String,
}

fn session(info: SessionInfo, meta: Option<SessionMeta>) -> BrowserbaseSession {
    let meta = meta.unwrap_or_default();
    BrowserbaseSession {
        status: status_name(info.state).into(),
        project_id: meta.project_id.unwrap_or_else(|| "sonde".into()),
        keep_alive: meta.keep_alive,
        connect_url: match &meta.signing_key {
            Some(key) => format!("{}?signingKey={}", info.cdp_ws_url, key.expose()).into(),
            None => info.cdp_ws_url.as_str().into(),
        },
        live_view_url: info.live_view_url.clone(),
        created_at: info.created_at,
        updated_at: info.created_at,
        started_at: info.created_at,
        expires_at: info.expires_at,
        context_id: info.profile_id.clone(),
        user_metadata: meta.user_metadata,
        proxy_bytes: 0,
        region: "local".into(),
        info,
    }
}

pub(crate) async fn create(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson<BrowserbaseCreateSession>,
) -> ApiResult<(StatusCode, Json<BrowserbaseSession>)> {
    let request = body.to_create_request(state.config())?;
    let before = Instant::now();
    let keep_alive = request.keep_alive;
    let info = state.runtime().browser().create(request).await?;
    let meta = SessionMeta {
        project_id: body.project_id,
        keep_alive,
        user_metadata: body.user_metadata,
        created: Some(Instant::now()),
        signing_key: api_token(state.config())
            .map(|_| hex::encode(rand::random::<[u8; 32]>()).into()),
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
    Ok((StatusCode::CREATED, Json(session(info, Some(meta)))))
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
    let before = Instant::now();
    let all = state.runtime().browser().list().await?;
    let mut meta = state.sessions();
    forget_ended(&mut meta, &all, before);
    let out = all
        .into_iter()
        .map(|info| {
            let m = meta.get(&info.id).cloned();
            session(info, m)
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
    Json(session(info, meta))
}

pub(crate) async fn get(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> ApiResult<Json<BrowserbaseSession>> {
    let info = state.runtime().browser().get(&id).await?;
    Ok(with_meta(&state, info))
}

/// Browserbase's live view links. None of them opens anything by itself: the live view
/// asks for the API token, and `wsUrl` needs it as a header (`connectUrl` does not).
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
    let info = state.runtime().browser().close(&id).await?;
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
    use sonde_proto::mock::MockRuntime;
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
                let id = Path(made.info.id.clone());
                let _ = release(State(state.clone()), id).await.expect("release");
            }
            ids.push(made.info.id);
        }
        let sessions = state.sessions();
        assert_eq!(sessions.len(), REMEMBERED_SESSIONS);
        assert!(sessions.contains_key(&ids[0]), "still running");
        assert!(!sessions.contains_key(&ids[1]), "the oldest that ended");
        assert!(sessions.contains_key(ids.last().expect("id")));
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
