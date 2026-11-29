//! Coordinator HTTP client: session lifecycle and uploads.
//!
//! Cloud coordinator endpoints:
//! * `POST   /sessions`              — create a session
//! * `GET    /sessions/{id}`         — poll until the runtime accepted it
//! * `DELETE /sessions/{id}`         — terminate (creator only)
//! * `POST   /sessions/{id}/uploads` — create a presigned upload
//!
//! Local HTTP runtime endpoints (when `CoordinatorConfig::local = true`):
//! * `POST   /start_session`         — start session (returns full capabilities immediately)
//! * `GET    /session`               — read session descriptor (no id)
//! * `POST   /stop_session`          — stop session

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::backoff::PollConfig;
use crate::error::CoreError;
use crate::http::{check_status, AuthRequest, HttpRequest, HttpResponse, Method};
use crate::protocol::session::{
    ClientInfo, CreateSessionRequest, GenerationMode, ModelConfig, SessionResponse,
    TransportDeclaration, GENERATION_KEY,
};
use crate::protocol::upload::{CreateUploadRequest, CreateUploadResponse};
use crate::protocol::{API_ACCEPT_VERSION_HEADER, API_VERSION_HEADER, REACTOR_API_VERSION};
use crate::{SharedAuth, SharedHttp, SharedPlatform};

/// Configuration of a [`CoordinatorClient`].
#[derive(Debug, Clone)]
pub struct CoordinatorConfig {
    /// Coordinator base URL, e.g. `https://api.reactor.inc` (trailing slash ok).
    pub api_url: String,
    pub model: ModelConfig,
    pub client_info: ClientInfo,
    /// Free-form model arguments forwarded on session creation.
    pub extra_args: Option<Value>,
    /// Generation mode to request. [`GenerationMode::Streamed`] sends nothing,
    /// exactly as before the mode existed; [`GenerationMode::Stepped`] asks for
    /// it under [`GENERATION_KEY`].
    pub generation: GenerationMode,
    pub poll: PollConfig,
    /// When true, use the local HTTP runtime API (`/start_session`, `/session`,
    /// `/stop_session`) instead of the cloud coordinator API.
    pub local: bool,
}

/// Stateless-per-session coordinator API client.
pub struct CoordinatorClient {
    http: SharedHttp,
    auth: SharedAuth,
    platform: SharedPlatform,
    config: CoordinatorConfig,
    local_session: Mutex<Option<SessionResponse>>,
}

impl CoordinatorClient {
    pub fn new(
        http: SharedHttp,
        auth: SharedAuth,
        platform: SharedPlatform,
        mut config: CoordinatorConfig,
    ) -> Self {
        config.api_url = config.api_url.trim_end_matches('/').to_string();
        Self {
            http,
            auth,
            platform,
            config,
            local_session: Mutex::new(None),
        }
    }

    pub fn api_url(&self) -> &str {
        &self.config.api_url
    }

    pub fn client_info(&self) -> &ClientInfo {
        &self.config.client_info
    }

    pub fn transport_base_url(&self, session_id: &str) -> String {
        format!(
            "{}/sessions/{session_id}/transport/webrtc",
            self.config.api_url
        )
    }

    async fn headers(
        &self,
        json_body: bool,
        session_id: Option<&str>,
    ) -> Result<Vec<(String, String)>, CoreError> {
        let mut headers = vec![
            (
                API_VERSION_HEADER.to_string(),
                REACTOR_API_VERSION.to_string(),
            ),
            (
                API_ACCEPT_VERSION_HEADER.to_string(),
                REACTOR_API_VERSION.to_string(),
            ),
        ];
        if json_body {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        let request = AuthRequest {
            session_id: session_id.map(str::to_string),
        };
        if let Some(jwt) = self.auth.jwt(&request).await? {
            headers.push(("Authorization".to_string(), format!("Bearer {jwt}")));
        }
        Ok(headers)
    }

    fn local_headers(&self, json_body: bool) -> Vec<(String, String)> {
        let mut headers = vec![
            (
                API_VERSION_HEADER.to_string(),
                REACTOR_API_VERSION.to_string(),
            ),
            (
                API_ACCEPT_VERSION_HEADER.to_string(),
                REACTOR_API_VERSION.to_string(),
            ),
        ];
        if json_body {
            headers.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        headers
    }

    pub async fn create_session(&self) -> Result<SessionResponse, CoreError> {
        if self.config.local {
            return self.local_start_session().await;
        }
        let body = CreateSessionRequest {
            model: self.config.model.clone(),
            client_info: self.config.client_info.clone(),
            supported_transports: vec![TransportDeclaration::webrtc()],
            extra_args: self.config.extra_args.clone(),
            extra_configs: self.extra_configs(),
        };
        let response = self
            .http
            .request(HttpRequest {
                method: Method::Post,
                url: format!("{}/sessions", self.config.api_url),
                headers: self.headers(true, None).await?,
                body: Some(serde_json::to_vec(&body).map_err(CoreError::decode)?),
            })
            .await?;
        check_status(&response, "create session")?;
        warn_if_deprecated(&self.config.model.name, &response);
        response.json()
    }

    /// The platform's `extra_configs` for this session: the requested
    /// generation mode, when it is not the default. The coordinator forwards
    /// `extra_configs` to the runtime as a string map, so the value is the
    /// mode's wire name.
    fn extra_configs(&self) -> Option<Value> {
        match self.config.generation {
            GenerationMode::Streamed => None,
            mode => Some(serde_json::json!({ GENERATION_KEY: mode.as_str() })),
        }
    }

    async fn local_start_session(&self) -> Result<SessionResponse, CoreError> {
        let mut body = serde_json::Map::new();
        if let Some(extra_args) = &self.config.extra_args {
            body.insert("extra_args".to_string(), extra_args.clone());
        }
        if self.config.generation != GenerationMode::Streamed {
            body.insert(
                GENERATION_KEY.to_string(),
                Value::String(self.config.generation.as_str().to_string()),
            );
        }
        let response = self
            .http
            .request(HttpRequest {
                method: Method::Post,
                url: format!("{}/start_session", self.config.api_url),
                headers: self.local_headers(true),
                body: Some(serde_json::to_vec(&Value::Object(body)).map_err(CoreError::decode)?),
            })
            .await?;
        check_status(&response, "start session")?;
        let session: SessionResponse = response.json()?;
        *self.local_session.lock().unwrap() = Some(session.clone());
        Ok(session)
    }

    /// Read the session a local runtime is serving, to join one this client did not
    /// create.
    ///
    /// `GET /session` takes no id because a local runtime holds exactly one. The
    /// requested id is still checked against what comes back: adopting a different
    /// session than the caller asked for would be worse than refusing, and the id is
    /// how they said which.
    async fn local_get_session(&self, session_id: &str) -> Result<SessionResponse, CoreError> {
        let response = self
            .http
            .request(HttpRequest {
                method: Method::Get,
                url: format!("{}/session", self.config.api_url),
                headers: self.local_headers(false),
                body: None,
            })
            .await?;
        check_status(&response, "get local session")?;
        let session: SessionResponse = response.json()?;

        if session.session_id != session_id {
            return Err(CoreError::InvalidState(format!(
                "local runtime is serving session {}, not the requested {session_id}",
                session.session_id
            )));
        }
        if session.state.is_terminal() {
            return Err(terminal_session(&session));
        }

        *self.local_session.lock().unwrap() = Some(session.clone());
        Ok(session)
    }

    pub async fn get_session(&self, session_id: &str) -> Result<SessionResponse, CoreError> {
        let response = self
            .http
            .request(HttpRequest {
                method: Method::Get,
                url: format!("{}/sessions/{session_id}", self.config.api_url),
                headers: self.headers(false, Some(session_id)).await?,
                body: None,
            })
            .await?;
        check_status(&response, "get session")?;
        response.json()
    }

    pub async fn poll_session_ready(&self, session_id: &str) -> Result<SessionResponse, CoreError> {
        if self.config.local {
            // The session this client started, when it started one.
            if let Some(session) = self.local_session.lock().unwrap().clone() {
                return Ok(session);
            }
            // Otherwise adopt the one the runtime is already serving. A local runtime
            // holds a single session and `GET /session` describes it, which is how a
            // second process joins one it did not create — previously this returned
            // "no cached local session" and made joining impossible outside the
            // creating process.
            return self.local_get_session(session_id).await;
        }
        let mut backoff = self.config.poll.backoff();
        for attempt in 1..=self.config.poll.max_attempts {
            let session = self.get_session(session_id).await?;
            if session.state.is_terminal() {
                return Err(terminal_session(&session));
            }
            if session.is_ready() {
                log::debug!("session {session_id} ready after {attempt} poll(s)");
                return Ok(session);
            }
            self.platform.sleep(backoff.next_delay()).await;
        }
        Err(CoreError::Timeout(format!(
            "session {session_id} not ready after {} polls",
            self.config.poll.max_attempts
        )))
    }

    pub async fn terminate_session(&self, session_id: &str) -> Result<(), CoreError> {
        if self.config.local {
            let _ = self
                .http
                .request(HttpRequest {
                    method: Method::Post,
                    url: format!("{}/stop_session", self.config.api_url),
                    headers: self.local_headers(false),
                    body: None,
                })
                .await;
            *self.local_session.lock().unwrap() = None;
            return Ok(());
        }
        let response = self
            .http
            .request(HttpRequest {
                method: Method::Delete,
                url: format!("{}/sessions/{session_id}", self.config.api_url),
                headers: self.headers(false, Some(session_id)).await?,
                body: None,
            })
            .await?;
        if response.status == 404 {
            return Ok(());
        }
        check_status(&response, "terminate session")
    }

    pub async fn create_upload(
        &self,
        session_id: &str,
        request: &CreateUploadRequest,
    ) -> Result<CreateUploadResponse, CoreError> {
        let response = self
            .http
            .request(HttpRequest {
                method: Method::Post,
                url: format!("{}/sessions/{session_id}/uploads", self.config.api_url),
                headers: self.headers(true, Some(session_id)).await?,
                body: Some(serde_json::to_vec(request).map_err(CoreError::decode)?),
            })
            .await?;
        check_status(&response, "create upload")?;
        response.json()
    }
}

const DEFAULT_DEPRECATION_URL: &str = "https://docs.reactor.inc/deprecations";

/// Log a deprecated model once per process, however many sessions it opens.
fn warn_if_deprecated(model: &str, response: &HttpResponse) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let mut warned = WARNED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(warning) = deprecation_warning(&mut warned, model, response) {
        log::warn!("{warning}");
    }
}

/// The warning for a create-session response carrying `Deprecation`, unless
/// `warned` already holds `model`. The link is the `Link` header's
/// `rel="deprecation"` target, or the deprecations page when there is none.
fn deprecation_warning(
    warned: &mut HashSet<String>,
    model: &str,
    response: &HttpResponse,
) -> Option<String> {
    response.header("deprecation")?;
    if !warned.insert(model.to_string()) {
        return None;
    }
    let url = response
        .header("link")
        .and_then(deprecation_link)
        .unwrap_or(DEFAULT_DEPRECATION_URL);
    Some(format!(
        "Model '{model}' is deprecated and will be retired. See {url}"
    ))
}

/// The target of the `rel="deprecation"` entry in a `Link` header value
/// (RFC 8288), e.g. `<https://docs.reactor.inc/deprecations>; rel="deprecation"`.
fn deprecation_link(link: &str) -> Option<&str> {
    link.split(',').find_map(|entry| {
        let (target, params) = entry.trim().strip_prefix('<')?.split_once('>')?;
        params
            .split(';')
            .filter_map(|param| param.trim().strip_prefix("rel="))
            .any(|rel| {
                rel.trim_matches('"')
                    .split_ascii_whitespace()
                    .any(|r| r.eq_ignore_ascii_case("deprecation"))
            })
            .then_some(target)
    })
}

/// The error for a session found in a terminal state. It names the state and,
/// when the platform recorded one, why the session ended: for example
/// `Closed (START_REFUSED): <the runtime's account of the refusal>`. Without
/// it, a start the runtime refused reads the same as any other early close.
fn terminal_session(session: &SessionResponse) -> CoreError {
    let mut detail = format!("{:?}", session.state);
    if let Some(end) = &session.ended {
        let reason = end.reason.as_deref().filter(|r| !r.is_empty());
        let message = end.message.as_deref().filter(|m| !m.is_empty());
        if let Some(reason) = reason {
            detail.push_str(&format!(" ({reason})"));
        }
        if let Some(message) = message {
            detail.push_str(&format!(": {message}"));
        }
    }
    CoreError::TerminalSession(detail)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::http::testing::{NoSleep, NotFoundHttp, RecordingAuth};
    use crate::http::{HttpClient, HttpResponse};

    fn config(local: bool, generation: GenerationMode) -> CoordinatorConfig {
        CoordinatorConfig {
            api_url: "https://api.reactor.inc".into(),
            model: ModelConfig {
                name: "reactor/helios".into(),
                version: None,
            },
            client_info: ClientInfo {
                sdk_version: "0.0.0".into(),
                sdk_type: "test".into(),
            },
            extra_args: Some(serde_json::json!({"seed": 1})),
            generation,
            poll: PollConfig::session(),
            local,
        }
    }

    fn client(auth: Arc<RecordingAuth>) -> CoordinatorClient {
        CoordinatorClient::new(
            Arc::new(NotFoundHttp),
            auth,
            Arc::new(NoSleep),
            config(false, GenerationMode::Streamed),
        )
    }

    /// The host's resolver can only bind a replacement token to the right
    /// session if every call names the session it is for, and creation
    /// names none.
    #[tokio::test]
    async fn each_call_tells_the_auth_provider_which_session_it_is_for() {
        let auth = Arc::new(RecordingAuth::default());
        let client = client(auth.clone());

        let _ = client.create_session().await;
        client.terminate_session("sid-1").await.unwrap();
        let _ = client.get_session("sid-2").await;
        let upload = CreateUploadRequest {
            name: "frame.png".into(),
            size: 1,
            mime_type: "image/png".into(),
        };
        let _ = client.create_upload("sid-3", &upload).await;

        let requests = auth.requests.lock().unwrap().clone();
        assert_eq!(
            requests,
            vec![
                AuthRequest::default(),
                AuthRequest::for_session("sid-1"),
                AuthRequest::for_session("sid-2"),
                AuthRequest::for_session("sid-3"),
            ]
        );
    }

    /// Answers every request with a minimal session and keeps each body.
    #[derive(Default)]
    struct BodyHttp {
        bodies: Mutex<Vec<(String, Value)>>,
    }

    #[async_trait::async_trait]
    impl HttpClient for BodyHttp {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, CoreError> {
            let body = req
                .body
                .as_deref()
                .map(|b| serde_json::from_slice(b).unwrap())
                .unwrap_or(Value::Null);
            self.bodies.lock().unwrap().push((req.url, body));
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: br#"{"session_id": "sess_1", "state": "CREATED"}"#.to_vec(),
            })
        }
    }

    fn body_client(
        http: Arc<BodyHttp>,
        local: bool,
        generation: GenerationMode,
    ) -> CoordinatorClient {
        CoordinatorClient::new(
            http,
            Arc::new(RecordingAuth::default()),
            Arc::new(NoSleep),
            config(local, generation),
        )
    }

    fn only_body(http: &BodyHttp) -> (String, Value) {
        let bodies = http.bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        bodies[0].clone()
    }

    #[tokio::test]
    async fn a_stepped_session_asks_the_platform_in_extra_configs() {
        let http = Arc::new(BodyHttp::default());
        body_client(http.clone(), false, GenerationMode::Stepped)
            .create_session()
            .await
            .unwrap();
        let (url, body) = only_body(&http);
        assert!(url.ends_with("/sessions"));
        assert_eq!(
            body["extra_configs"],
            serde_json::json!({"generation": "stepped"})
        );
        assert_eq!(body["extra_args"], serde_json::json!({"seed": 1}));
    }

    #[tokio::test]
    async fn a_streamed_session_sends_no_extra_configs() {
        let http = Arc::new(BodyHttp::default());
        body_client(http.clone(), false, GenerationMode::Streamed)
            .create_session()
            .await
            .unwrap();
        let (_, body) = only_body(&http);
        assert!(body.get("extra_configs").is_none());
    }

    #[tokio::test]
    async fn a_stepped_local_session_names_the_mode_at_the_top_of_the_body() {
        let http = Arc::new(BodyHttp::default());
        body_client(http.clone(), true, GenerationMode::Stepped)
            .create_session()
            .await
            .unwrap();
        let (url, body) = only_body(&http);
        assert!(url.ends_with("/start_session"));
        assert_eq!(
            body,
            serde_json::json!({"extra_args": {"seed": 1}, "generation": "stepped"})
        );
    }

    #[tokio::test]
    async fn a_streamed_local_session_body_is_unchanged() {
        let http = Arc::new(BodyHttp::default());
        body_client(http.clone(), true, GenerationMode::Streamed)
            .create_session()
            .await
            .unwrap();
        let (_, body) = only_body(&http);
        assert_eq!(body, serde_json::json!({"extra_args": {"seed": 1}}));
    }

    /// Answers every request with the same session body.
    struct SessionHttp(&'static str);

    #[async_trait::async_trait]
    impl HttpClient for SessionHttp {
        async fn request(&self, _req: HttpRequest) -> Result<HttpResponse, CoreError> {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: self.0.as_bytes().to_vec(),
            })
        }
    }

    async fn poll_error(session: &'static str) -> CoreError {
        CoordinatorClient::new(
            Arc::new(SessionHttp(session)),
            Arc::new(RecordingAuth::default()),
            Arc::new(NoSleep),
            config(false, GenerationMode::Stepped),
        )
        .poll_session_ready("sess_1")
        .await
        .unwrap_err()
    }

    /// A start the runtime refused closes the session before it is ready. The
    /// error carries the reason the platform recorded, so the caller can see
    /// why, for example that the model cannot run stepped.
    #[tokio::test]
    async fn a_session_closed_before_ready_says_why_it_ended() {
        let err = poll_error(
            r#"{"session_id": "sess_1", "state": "CLOSED", "ended": {
                "at": "2026-10-29T14:54:44Z",
                "reason": "START_REFUSED",
                "message": "generation 'stepped' needs a model that runs the default step loop"
            }}"#,
        )
        .await;
        assert_eq!(err.code(), crate::error::codes::SESSION_TERMINAL);
        assert_eq!(
            err.to_string(),
            "session entered terminal state Closed (START_REFUSED): \
             generation 'stepped' needs a model that runs the default step loop"
        );
    }

    #[tokio::test]
    async fn a_session_closed_with_a_reason_and_no_message_names_the_reason() {
        let err = poll_error(
            r#"{"session_id": "sess_1", "state": "CLOSED", "ended": {"reason": "TIMED_OUT"}}"#,
        )
        .await;
        assert_eq!(
            err.to_string(),
            "session entered terminal state Closed (TIMED_OUT)"
        );
    }

    /// A Coordinator that does not record why a session ended sends no
    /// `ended`. The error then names the state alone, as before.
    #[tokio::test]
    async fn a_session_closed_without_an_end_names_the_state_alone() {
        let err = poll_error(r#"{"session_id": "sess_1", "state": "CLOSED"}"#).await;
        assert_eq!(err.to_string(), "session entered terminal state Closed");
    }

    fn deprecated(headers: &[(&str, &str)]) -> HttpResponse {
        HttpResponse {
            status: 201,
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: Vec::new(),
        }
    }

    #[test]
    fn a_deprecated_model_warns_once_with_the_linked_page() {
        let mut warned = HashSet::new();
        let response = deprecated(&[
            ("Deprecation", "true"),
            (
                "Link",
                r#"<https://docs.reactor.inc/deprecations#lingbot>; rel="deprecation""#,
            ),
        ]);
        assert_eq!(
            deprecation_warning(&mut warned, "reactor/lingbot", &response).as_deref(),
            Some(
                "Model 'reactor/lingbot' is deprecated and will be retired. \
                 See https://docs.reactor.inc/deprecations#lingbot"
            )
        );
        assert_eq!(
            deprecation_warning(&mut warned, "reactor/lingbot", &response),
            None
        );
        assert!(deprecation_warning(&mut warned, "reactor/helios", &response).is_some());
    }

    #[test]
    fn a_deprecation_without_a_usable_link_points_at_the_deprecations_page() {
        for link in [None, Some(r#"<https://example.com/next>; rel="next""#)] {
            let mut headers = vec![("deprecation", "true")];
            headers.extend(link.map(|l| ("link", l)));
            let warning = deprecation_warning(
                &mut HashSet::new(),
                "reactor/lingbot",
                &deprecated(&headers),
            )
            .unwrap();
            assert!(warning.ends_with(&format!("See {DEFAULT_DEPRECATION_URL}")));
        }
    }

    #[test]
    fn a_response_without_deprecation_does_not_warn() {
        let mut warned = HashSet::new();
        let response = deprecated(&[(
            "Link",
            r#"<https://docs.reactor.inc/deprecations>; rel="deprecation""#,
        )]);
        assert_eq!(
            deprecation_warning(&mut warned, "reactor/helios", &response),
            None
        );
        assert!(
            warned.is_empty(),
            "an undeprecated model must not use up its warning"
        );
    }

    #[test]
    fn the_deprecation_entry_is_found_among_several_links() {
        assert_eq!(
            deprecation_link(
                r#"<https://a.example/next>; rel="next", <https://d.example/x>; rel=deprecation"#
            ),
            Some("https://d.example/x")
        );
    }

    struct GoneHttp;

    #[async_trait::async_trait]
    impl HttpClient for GoneHttp {
        async fn request(&self, _req: HttpRequest) -> Result<HttpResponse, CoreError> {
            Ok(HttpResponse {
                status: 410,
                headers: vec![],
                body: br#"{"error": "model reactor/lingbot has been retired; see https://docs.reactor.inc/deprecations"}"#.to_vec(),
            })
        }
    }

    /// A retired model is refused with 410, and the coordinator's explanation
    /// must reach the caller rather than a bare status.
    #[tokio::test]
    async fn a_retired_model_reports_the_coordinators_message() {
        let err = CoordinatorClient::new(
            Arc::new(GoneHttp),
            Arc::new(RecordingAuth::default()),
            Arc::new(NoSleep),
            config(false, GenerationMode::Streamed),
        )
        .create_session()
        .await
        .unwrap_err();
        assert_eq!(err.status(), Some(410));
        assert_eq!(err.code(), crate::error::codes::BAD_REQUEST);
        assert!(!err.recoverable());
        assert!(err
            .to_string()
            .contains("model reactor/lingbot has been retired"));
    }
}
