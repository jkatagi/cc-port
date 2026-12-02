use std::{
    collections::BTreeSet,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use url::Url;

use super::oidc::OidcVerifier;
use crate::{AuthEvent, AuthObserver, ProxyError, ShutdownSignal};

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE_PATH: &str = "/api/accounts/authorize";
const TOKEN_PATH: &str = "/api/accounts/oauth/token";
const RESOURCE: &str = "https://api.openai.com/v1";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const MAX_BODY: usize = 256 * 1024;
const FLOW_TIMEOUT: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(crate) struct SiwcOAuth {
    issuer: Url,
    client: reqwest::Client,
    verifier: Arc<tokio::sync::Mutex<Option<(Url, OidcVerifier)>>>,
}
#[derive(Clone)]
pub(crate) struct LoginGrant {
    pub client_id: String,
    pub sub: String,
    pub tokens: TokenGrant,
}
#[derive(Clone)]
pub(crate) struct TokenGrant {
    pub access: SecretString,
    pub refresh: Option<SecretString>,
    pub expires_at: SystemTime,
    pub granted_scopes: Option<BTreeSet<String>>,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum RefreshError {
    InvalidOrRevoked,
    Transient,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
    revocation_endpoint: String,
}
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

impl SiwcOAuth {
    pub(crate) fn new() -> Result<Self, ProxyError> {
        Self::with_issuer(ISSUER)
    }
    #[cfg(test)]
    pub(crate) fn for_test(issuer: &str) -> Result<Self, ProxyError> {
        Self::with_issuer(issuer)
    }
    fn with_issuer(issuer: &str) -> Result<Self, ProxyError> {
        let issuer = Url::parse(issuer).map_err(|_| ProxyError::AuthenticationFailed)?;
        validate_origin(&issuer)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(REQUEST_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| ProxyError::AuthenticationFailed)?;
        Ok(Self {
            issuer,
            client,
            verifier: Arc::new(tokio::sync::Mutex::new(None)),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn login(
        &self,
        host_id: &str,
        registered_client: Option<&str>,
        observer: Arc<dyn AuthObserver>,
        cancel: ShutdownSignal,
    ) -> Result<LoginGrant, ProxyError> {
        self.login_with_options(
            host_id,
            registered_client,
            &crate::SiwcLoginOptions::default(),
            observer,
            cancel,
        )
        .await
    }

    pub(crate) async fn login_with_options(
        &self,
        host_id: &str,
        registered_client: Option<&str>,
        options: &crate::SiwcLoginOptions,
        observer: Arc<dyn AuthObserver>,
        cancel: ShutdownSignal,
    ) -> Result<LoginGrant, ProxyError> {
        if cancel.is_cancelled() {
            return Err(ProxyError::AuthenticationCancelled);
        }
        if !valid_host_id(host_id) || registered_client.is_some_and(|id| !valid_client_id(id)) {
            return Err(ProxyError::InvalidConfiguration(
                "invalid_siwc_registration",
            ));
        }
        if options.callback_port == Some(0) {
            return Err(ProxyError::InvalidConfiguration("invalid_callback_port"));
        }
        let bind_port = options.callback_port.unwrap_or(0);
        let listener = tokio::select! {
            _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
            result = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], bind_port))) => {
                result.map_err(|_| ProxyError::ListenerFailure)?
            }
        };
        let bound_addr = listener
            .local_addr()
            .map_err(|_| ProxyError::ListenerFailure)?;
        let bound_port = bound_addr.port();
        let redirect_uri = format!("http://{bound_addr}/auth/callback");
        let verifier = random_token(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random_token(32)?;
        let nonce = random_token(32)?;
        let mut authorize = self.endpoint(AUTHORIZE_PATH)?;
        {
            let mut query = authorize.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair(
                    "client_id",
                    registered_client.unwrap_or("dynamic_agent_client"),
                )
                .append_pair("ext_agent_host_id", host_id)
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("scope", SCOPES)
                .append_pair("resource", RESOURCE)
                .append_pair("code_challenge_method", "S256")
                .append_pair("code_challenge", &challenge)
                .append_pair("state", &state)
                .append_pair("nonce", &nonce);
            if registered_client.is_none() {
                query.append_pair("agent_name_hint", "cc-port");
            }
        }
        observer.on_event(AuthEvent::Browser {
            url: SecretString::from(authorize.to_string()),
        });
        let callback = if let Some(reader) = &options.manual_callback {
            drop(listener);
            let deadline = Instant::now() + FLOW_TIMEOUT;
            let raw = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
                _ = tokio::time::sleep_until(deadline) => {
                    observer.on_event(AuthEvent::Progress {
                        code: "callback_timeout",
                    });
                    return Err(ProxyError::AuthenticationFailed);
                }
                result = reader.read_callback_url(cancel.clone()) => match result {
                    Ok(url) => url,
                    Err(ProxyError::AuthenticationCancelled) => {
                        return Err(ProxyError::AuthenticationCancelled);
                    }
                    Err(err) => {
                        observer.on_event(AuthEvent::Progress {
                            code: "manual_callback_read_failed",
                        });
                        return Err(err);
                    }
                },
            };
            match parse_manual_callback(raw.expose_secret(), bound_port, &state) {
                Ok(cb) => cb,
                Err(()) => {
                    observer.on_event(AuthEvent::Progress {
                        code: "manual_callback_invalid",
                    });
                    return Err(ProxyError::AuthenticationFailed);
                }
            }
        } else {
            match await_callback(&listener, &state, cancel.clone()).await {
                Ok(cb) => cb,
                Err(ProxyError::AuthenticationCancelled) => {
                    return Err(ProxyError::AuthenticationCancelled);
                }
                Err(err) => {
                    observer.on_event(AuthEvent::Progress {
                        code: "callback_failed",
                    });
                    return Err(err);
                }
            }
        };
        let client_id = match (registered_client, callback.client_id.as_deref()) {
            (Some(expected), Some(actual)) if expected != actual => {
                observer.on_event(AuthEvent::Progress {
                    code: "client_id_mismatch",
                });
                return Err(ProxyError::AuthenticationFailed);
            }
            (Some(expected), _) => expected.to_owned(),
            (None, Some(actual)) if valid_client_id(actual) => actual.to_owned(),
            _ => {
                observer.on_event(AuthEvent::Progress {
                    code: "client_id_missing",
                });
                return Err(ProxyError::AuthenticationFailed);
            }
        };
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("code", callback.code.as_str()),
            ("code_verifier", verifier.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("resource", RESOURCE),
        ];
        let response = match self.post_token(&form, &cancel).await {
            Ok(bytes) => bytes,
            Err(ProxyError::AuthenticationCancelled) => {
                return Err(ProxyError::AuthenticationCancelled);
            }
            Err(err) => {
                observer.on_event(AuthEvent::Progress {
                    code: "token_exchange_failed",
                });
                return Err(err);
            }
        };
        let tokens = match self.parse_token(response) {
            Ok(tokens) => tokens,
            Err(err) => {
                observer.on_event(AuthEvent::Progress {
                    code: "token_parse_failed",
                });
                return Err(err);
            }
        };
        let Some(id_token) = tokens.id_token.as_deref() else {
            observer.on_event(AuthEvent::Progress {
                code: "id_token_missing",
            });
            return Err(ProxyError::AuthenticationFailed);
        };
        let discovery = match self.discovery(&cancel).await {
            Ok(discovery) => discovery,
            Err(ProxyError::AuthenticationCancelled) => {
                return Err(ProxyError::AuthenticationCancelled);
            }
            Err(err) => {
                observer.on_event(AuthEvent::Progress {
                    code: "oidc_discovery_failed",
                });
                return Err(err);
            }
        };
        let jwks_uri =
            Url::parse(&discovery.jwks_uri).map_err(|_| ProxyError::AuthenticationFailed)?;
        let verifier = {
            let mut cached = self.verifier.lock().await;
            if cached.as_ref().is_none_or(|(url, _)| url != &jwks_uri) {
                let verifier =
                    OidcVerifier::new(&discovery.issuer, jwks_uri.clone(), self.client.clone())?;
                *cached = Some((jwks_uri, verifier));
            }
            cached
                .as_ref()
                .ok_or(ProxyError::AuthenticationFailed)?
                .1
                .clone()
        };
        let verified = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
            result = verifier.verify_with_stage(id_token, &client_id, &nonce) => match result {
                Ok(verified) => verified,
                Err(stage) => {
                    observer.on_event(AuthEvent::Progress { code: stage });
                    return Err(ProxyError::AuthenticationFailed);
                }
            },
        };
        Ok(LoginGrant {
            client_id,
            sub: verified.sub,
            tokens: tokens.into_grant(None)?,
        })
    }

    pub(crate) async fn refresh(
        &self,
        client_id: &str,
        refresh: &SecretString,
    ) -> Result<TokenGrant, RefreshError> {
        if !valid_client_id(client_id) || refresh.expose_secret().is_empty() {
            return Err(RefreshError::InvalidOrRevoked);
        }
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh.expose_secret()),
            ("resource", RESOURCE),
        ];
        let response = self
            .client
            .post(
                self.endpoint(TOKEN_PATH)
                    .map_err(|_| RefreshError::Transient)?,
            )
            .form(&form)
            .send()
            .await
            .map_err(|_| RefreshError::Transient)?;
        let status = response.status();
        let body = bounded_response(response)
            .await
            .map_err(|_| RefreshError::Transient)?;
        if status.is_success() {
            return self
                .parse_token(body)
                .and_then(|tokens| tokens.into_grant(Some(refresh.clone())))
                .map_err(|_| RefreshError::Transient);
        }
        let error: OAuthError = serde_json::from_slice(&body).unwrap_or_default();
        if matches!(status.as_u16(), 400 | 401)
            && matches!(
                error.error.as_deref(),
                Some(
                    "invalid_grant"
                        | "invalid_refresh_token"
                        | "token_expired"
                        | "refresh_token_expired"
                        | "refresh_token_invalidated"
                        | "refresh_token_reused"
                )
            )
        {
            Err(RefreshError::InvalidOrRevoked)
        } else {
            Err(RefreshError::Transient)
        }
    }

    pub(crate) async fn revoke(&self, client_id: &str, refresh: &SecretString) -> bool {
        if !valid_client_id(client_id) || refresh.expose_secret().is_empty() {
            return false;
        }
        let discovery = match self.discovery(&ShutdownSignal::new()).await {
            Ok(value) => value,
            Err(_) => return false,
        };
        let endpoint = match Url::parse(&discovery.revocation_endpoint) {
            Ok(url) if allowed_endpoint(&self.issuer, &url) => url,
            _ => return false,
        };
        let form = [
            ("token", refresh.expose_secret()),
            ("token_type_hint", "refresh_token"),
            ("client_id", client_id),
        ];
        for attempt in 0..3 {
            let request = self.client.post(endpoint.clone()).form(&form);
            match timeout(REQUEST_TIMEOUT, request.send()).await {
                Ok(Ok(response)) if response.status().as_u16() == 200 => return true,
                Ok(Ok(response)) if response.status().is_client_error() => return false,
                _ if attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await
                }
                _ => {}
            }
        }
        false
    }

    fn endpoint(&self, path: &str) -> Result<Url, ProxyError> {
        let url = self
            .issuer
            .join(path)
            .map_err(|_| ProxyError::AuthenticationFailed)?;
        validate_origin(&url)?;
        Ok(url)
    }
    async fn post_token(
        &self,
        form: &[(&str, &str)],
        cancel: &ShutdownSignal,
    ) -> Result<Vec<u8>, ProxyError> {
        let req = self.client.post(self.endpoint(TOKEN_PATH)?).form(form);
        let response = tokio::select! { _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), result = req.send() => result.map_err(|_| ProxyError::AuthenticationFailed)? };
        if !response.status().is_success() {
            return Err(ProxyError::AuthenticationFailed);
        }
        tokio::select! { _ = cancel.cancelled() => Err(ProxyError::AuthenticationCancelled), result = bounded_response(response) => result }
    }
    async fn discovery(&self, cancel: &ShutdownSignal) -> Result<Discovery, ProxyError> {
        let request = self
            .client
            .get(self.endpoint("/.well-known/openid-configuration")?);
        let response = tokio::select! { _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), result = request.send() => result.map_err(|_| ProxyError::AuthenticationFailed)? };
        if !response.status().is_success() {
            return Err(ProxyError::AuthenticationFailed);
        }
        let bytes = tokio::select! { _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), result = bounded_response(response) => result? };
        let data: Discovery =
            serde_json::from_slice(&bytes).map_err(|_| ProxyError::AuthenticationFailed)?;
        if data.issuer != self.issuer.origin().ascii_serialization() {
            return Err(ProxyError::AuthenticationFailed);
        }
        for endpoint in [&data.jwks_uri, &data.revocation_endpoint] {
            let url = Url::parse(endpoint).map_err(|_| ProxyError::AuthenticationFailed)?;
            if !allowed_endpoint(&self.issuer, &url) {
                return Err(ProxyError::AuthenticationFailed);
            }
        }
        Ok(data)
    }
    fn parse_token(&self, body: Vec<u8>) -> Result<TokenResponse, ProxyError> {
        let tokens: TokenResponse =
            serde_json::from_slice(&body).map_err(|_| ProxyError::AuthenticationFailed)?;
        if tokens.access_token.is_empty()
            || tokens.expires_in == 0
            || tokens.expires_in > 365 * 24 * 60 * 60
            || tokens
                .token_type
                .as_deref()
                .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(ProxyError::AuthenticationFailed);
        }
        Ok(tokens)
    }
}
impl TokenResponse {
    fn into_grant(self, previous_refresh: Option<SecretString>) -> Result<TokenGrant, ProxyError> {
        let refresh = self
            .refresh_token
            .filter(|token| !token.is_empty())
            .map(SecretString::from)
            .or(previous_refresh);
        let granted_scopes = self
            .scope
            .map(|scope| scope.split_ascii_whitespace().map(str::to_owned).collect());
        let expires_at = SystemTime::now()
            .checked_add(Duration::from_secs(self.expires_in))
            .ok_or(ProxyError::AuthenticationFailed)?;
        Ok(TokenGrant {
            access: SecretString::from(self.access_token),
            refresh,
            expires_at,
            granted_scopes,
        })
    }
}
#[derive(Default, Deserialize)]
struct OAuthError {
    error: Option<String>,
}
struct Callback {
    code: String,
    client_id: Option<String>,
}

async fn await_callback(
    listener: &TcpListener,
    state: &str,
    cancel: ShutdownSignal,
) -> Result<Callback, ProxyError> {
    let deadline = Instant::now() + FLOW_TIMEOUT;
    loop {
        let (mut stream, _) = tokio::select! { _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), _ = tokio::time::sleep_until(deadline) => return Err(ProxyError::AuthenticationFailed), result = listener.accept() => result.map_err(|_| ProxyError::ListenerFailure)? };
        let request = tokio::select! { _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled), _ = tokio::time::sleep_until(deadline) => return Err(ProxyError::AuthenticationFailed), result = timeout(Duration::from_secs(5), read_request(&mut stream)) => match result { Ok(Ok(line)) => line, _ => { respond(&mut stream, 400).await; continue; } } };
        let mut parts = request.split_ascii_whitespace();
        let (Some("GET"), Some(target), Some("HTTP/1.0" | "HTTP/1.1"), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            respond(&mut stream, 400).await;
            continue;
        };
        let Some(query) = target.strip_prefix("/auth/callback?") else {
            respond(&mut stream, 404).await;
            continue;
        };
        match parse_callback(query, state) {
            Ok(callback) => {
                respond(&mut stream, 200).await;
                return Ok(callback);
            }
            Err(()) => {
                respond(&mut stream, 400).await;
                return Err(ProxyError::AuthenticationFailed);
            }
        }
    }
}
fn parse_manual_callback(
    input: &str,
    expected_port: u16,
    expected_state: &str,
) -> Result<Callback, ()> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return Err(());
    }
    let parsed = Url::parse(trimmed).map_err(|_| ())?;
    if parsed.scheme() != "http"
        || parsed.host_str() != Some("127.0.0.1")
        || parsed.port() != Some(expected_port)
        || parsed.path() != "/auth/callback"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(());
    }
    let query = parsed.query().ok_or(())?;
    parse_callback(query, expected_state)
}

fn parse_callback(query: &str, expected_state: &str) -> Result<Callback, ()> {
    let (mut code, mut state, mut client_id, mut error) = (None, None, None, false);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "client_id" => &mut client_id,
            "error" => {
                error = true;
                continue;
            }
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return Err(());
        }
    }
    if error
        || state.as_deref() != Some(expected_state)
        || client_id.as_deref().is_some_and(|id| !valid_client_id(id))
    {
        return Err(());
    }
    Ok(Callback {
        code: code.filter(|v| !v.is_empty()).ok_or(())?,
        client_id,
    })
}
fn valid_host_id(value: &str) -> bool {
    value.strip_prefix("urn:uuid:").is_some_and(|id| {
        uuid::Uuid::parse_str(id).is_ok_and(|v| v.get_version() == Some(uuid::Version::Random))
    })
}
fn valid_client_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && value != "dynamic_agent_client"
}
fn validate_origin(url: &Url) -> Result<(), ProxyError> {
    let valid = url.scheme() == "https"
        && url.host_str() == Some("auth.openai.com")
        && url.port_or_known_default() == Some(443);
    #[cfg(test)]
    let valid = valid
        || (url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost")));
    if valid {
        Ok(())
    } else {
        Err(ProxyError::AuthenticationFailed)
    }
}
fn allowed_endpoint(issuer: &Url, endpoint: &Url) -> bool {
    if !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.fragment().is_some()
    {
        return false;
    }
    if issuer.scheme() == "https" {
        endpoint.scheme() == "https"
            && endpoint.host_str() == Some("auth.openai.com")
            && endpoint.port_or_known_default() == Some(443)
    } else {
        endpoint.scheme() == "http"
            && endpoint.host_str() == issuer.host_str()
            && endpoint.port() == issuer.port()
    }
}
fn random_token(size: usize) -> Result<String, ProxyError> {
    let mut bytes = vec![0; size];
    getrandom::fill(&mut bytes).map_err(|_| ProxyError::EntropyUnavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
async fn bounded_response(response: reqwest::Response) -> Result<Vec<u8>, ProxyError> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Err(ProxyError::AuthenticationFailed);
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|_| ProxyError::AuthenticationFailed)?;
        if body.len().saturating_add(chunk.len()) > MAX_BODY {
            return Err(ProxyError::AuthenticationFailed);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
async fn read_request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut data = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    while data.len() < 8192 {
        let count = stream.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..count]);
        if data.windows(2).any(|w| w == b"\r\n") || data.contains(&b'\n') {
            break;
        }
    }
    let Some(end) = data
        .windows(2)
        .position(|w| w == b"\r\n")
        .or_else(|| data.iter().position(|b| *b == b'\n'))
    else {
        return Err(std::io::Error::other("request line too large"));
    };
    Ok(String::from_utf8_lossy(&data[..end]).into_owned())
}
async fn respond(stream: &mut TcpStream, status: u16) {
    let (reason, body) = if status == 200 {
        (
            "OK",
            "Authorization response received. Return to ccport to finish signing in.",
        )
    } else if status == 400 {
        ("Bad Request", "Authentication failed.")
    } else {
        ("Not Found", "Not found.")
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = timeout(
        Duration::from_secs(1),
        stream.write_all(response.as_bytes()),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn refresh_and_revoke_use_mock_endpoints_and_expected_wire_fields() {
        use axum::{
            Form, Json, Router,
            routing::{get, post},
        };
        use std::collections::HashMap;
        use tokio::sync::mpsc;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let (forms_tx, mut forms_rx) = mpsc::unbounded_channel();
        let token_forms = forms_tx.clone();
        let revoke_forms = forms_tx.clone();
        let discovery_issuer = issuer.clone();
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(move || {
                let issuer = discovery_issuer.clone();
                async move { Json(serde_json::json!({"issuer":issuer,"jwks_uri":format!("{issuer}/keys"),"revocation_endpoint":format!("{issuer}/revoke")})) }
            }))
            .route("/api/accounts/oauth/token", post(move |Form(form): Form<HashMap<String, String>>| {
                token_forms.send(form.clone()).unwrap();
                async move { Json(serde_json::json!({"access_token":"fixture-access","refresh_token":"rotated-refresh","expires_in":3600,"scope":"resource.invoke chatgpt.tokens.use.direct"})) }
            }))
            .route("/revoke", post(move |Form(form): Form<HashMap<String, String>>| {
                revoke_forms.send(form).unwrap();
                async { (axum::http::StatusCode::OK, "") }
            }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let oauth = SiwcOAuth::for_test(&issuer).unwrap();
        let refresh = SecretString::from("fixture-refresh");
        let grant = oauth.refresh("oaiapp_fixture", &refresh).await.unwrap();
        assert_eq!(grant.granted_scopes.unwrap().len(), 2);
        let form = forms_rx.recv().await.unwrap();
        assert_eq!(
            form.get("grant_type").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            form.get("client_id").map(String::as_str),
            Some("oaiapp_fixture")
        );
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("fixture-refresh")
        );
        assert!(!form.contains_key("scope"));
        assert!(oauth.revoke("oaiapp_fixture", &refresh).await);
        let revoke = forms_rx.recv().await.unwrap();
        assert_eq!(
            revoke.get("token_type_hint").map(String::as_str),
            Some("refresh_token")
        );
        assert_eq!(
            revoke.get("token").map(String::as_str),
            Some("fixture-refresh")
        );
        task.abort();
    }

    #[tokio::test]
    async fn browser_login_and_reauthorization_use_the_issued_client_and_verify_nonce() {
        use super::super::oidc::tests::{signed_token, signing_key};
        use axum::{
            Form, Json, Router,
            routing::{get, post},
        };
        use serde_json::json;
        use std::{collections::BTreeMap, sync::Mutex};
        use tokio::sync::mpsc;

        struct Observer(mpsc::UnboundedSender<SecretString>);
        impl AuthObserver for Observer {
            fn on_event(&self, event: AuthEvent) {
                if let AuthEvent::Browser { url } = event {
                    self.0.send(url).unwrap();
                }
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery_issuer = issuer.clone();
        let token_issuer = issuer.clone();
        let expected = Arc::new(Mutex::new(None::<BTreeMap<String, String>>));
        let expected_form = expected.clone();
        let app = Router::new()
            .route("/.well-known/openid-configuration", get(move || { let issuer = discovery_issuer.clone(); async move {
                Json(json!({"issuer":issuer,"jwks_uri":format!("{issuer}/jwks"),"revocation_endpoint":format!("{issuer}/revoke")}))
            }}))
            .route("/jwks", get(|| async { include_str!("fixtures/siwc-test-jwks-2026-12-02.json") }))
            .route(TOKEN_PATH, post(move |Form(form): Form<BTreeMap<String,String>>| {
                let issuer = token_issuer.clone();
                let authorize = expected_form.lock().unwrap().take().unwrap();
                async move {
                    assert_eq!(form["grant_type"], "authorization_code");
                    assert_eq!(form["client_id"], "oaiapp_mock_issued");
                    assert_eq!(form["code"], "fixture-code");
                    assert_eq!(form["redirect_uri"], authorize["redirect_uri"]);
                    assert_eq!(form["resource"], RESOURCE);
                    assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())), authorize["code_challenge"]);
                    assert_ne!(form["code_verifier"], authorize["state"]);
                    assert!(!form.contains_key("client_secret"));
                    let exp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() + 300;
                    let claims = json!({"iss":issuer,"aud":form["client_id"],"exp":exp,"nonce":authorize["nonce"],"sub":"mock-subject"});
                    let token = signed_token(&signing_key(), "siwc-test-key", &claims);
                    Json(json!({"access_token":"fixture-access","refresh_token":"fixture-refresh","id_token":token,"expires_in":3600,"scope":"openid profile resource.invoke"}))
                }
            }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let oauth = SiwcOAuth::for_test(&issuer).unwrap();
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let host = "urn:uuid:9c2d6d7a-34a4-4f34-a204-74b7e8502912";
        let mut previous = None;
        for registered in [None, Some("oaiapp_mock_issued")] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let oauth_client = oauth.clone();
            let flow = tokio::spawn(async move {
                oauth_client
                    .login(
                        host,
                        registered,
                        Arc::new(Observer(tx)),
                        ShutdownSignal::new(),
                    )
                    .await
            });
            let observed = timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let url = Url::parse(observed.expose_secret()).unwrap();
            assert_eq!(url.path(), AUTHORIZE_PATH);
            let fields: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
            assert_eq!(
                fields["client_id"],
                registered.unwrap_or("dynamic_agent_client")
            );
            assert_eq!(
                fields.get("agent_name_hint").map(String::as_str),
                registered.is_none().then_some("cc-port")
            );
            assert_eq!(fields["ext_agent_host_id"], host);
            assert_eq!(fields["resource"], RESOURCE);
            assert_eq!(fields["response_type"], "code");
            assert_eq!(fields["code_challenge_method"], "S256");
            assert_eq!(fields["scope"], SCOPES);
            assert_ne!(fields["nonce"], fields["state"]);
            assert_ne!(Some(&fields["state"]), previous.as_ref());
            previous = Some(fields["state"].clone());
            let mut callback = Url::parse(&fields["redirect_uri"]).unwrap();
            assert_eq!(callback.host_str(), Some("127.0.0.1"));
            assert_eq!(callback.path(), "/auth/callback");
            callback
                .query_pairs_mut()
                .append_pair("code", "fixture-code")
                .append_pair("state", &fields["state"]);
            if registered.is_none() {
                callback
                    .query_pairs_mut()
                    .append_pair("client_id", "oaiapp_mock_issued");
            }
            *expected.lock().unwrap() = Some(fields);
            assert!(
                http.get(callback)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .is_success()
            );
            let result = timeout(Duration::from_secs(3), flow)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.client_id, "oaiapp_mock_issued");
            assert_eq!(result.sub, "mock-subject");
            assert!(
                !result
                    .tokens
                    .granted_scopes
                    .unwrap()
                    .contains("chatgpt.tokens.use.direct")
            );
        }
        task.abort();
    }

    #[test]
    fn callback_requires_state_rejects_repeats_and_handles_client_id() {
        assert!(parse_callback("code=c&state=s&client_id=issued", "s").is_ok());
        assert!(parse_callback("code=c&state=s&state=s", "s").is_err());
        assert!(parse_callback("code=c&state=no", "s").is_err());
        assert!(parse_callback("code=c&state=s&error=denied", "s").is_err());
        assert!(parse_callback("code=c&state=s&client_id=dynamic_agent_client", "s").is_err());
    }

    #[test]
    fn manual_callback_validates_loopback_origin_port_path_and_state() {
        let valid = "  http://127.0.0.1:1455/auth/callback?code=c1&state=s1&client_id=oaiapp_1 \n";
        let cb = parse_manual_callback(valid, 1455, "s1").unwrap();
        assert_eq!(cb.code, "c1");
        assert_eq!(cb.client_id.as_deref(), Some("oaiapp_1"));

        for invalid in [
            "",
            "https://127.0.0.1:1455/auth/callback?code=c1&state=s1",
            "http://localhost:1455/auth/callback?code=c1&state=s1",
            "http://127.0.0.1:1456/auth/callback?code=c1&state=s1",
            "http://127.0.0.1:1455/wrong?code=c1&state=s1",
            "http://user@127.0.0.1:1455/auth/callback?code=c1&state=s1",
            "http://127.0.0.1:1455/auth/callback?code=c1&state=s1#frag",
            "http://127.0.0.1:1455/auth/callback?code=c1&state=wrong",
            "http://127.0.0.1:1455/auth/callback?error=access_denied&state=s1",
        ] {
            assert!(
                parse_manual_callback(invalid, 1455, "s1").is_err(),
                "{invalid}"
            );
        }
    }

    #[tokio::test]
    async fn callback_port_and_manual_callback_work_end_to_end() {
        use axum::{
            Form, Json, Router,
            routing::{get, post},
        };
        use std::{collections::HashMap, sync::Mutex};

        struct ChannelObserver(tokio::sync::mpsc::UnboundedSender<String>);
        impl AuthObserver for ChannelObserver {
            fn on_event(&self, event: AuthEvent) {
                if let AuthEvent::Browser { url } = event {
                    let _ = self.0.send(url.expose_secret().to_owned());
                }
            }
        }
        struct ChannelManualReader(
            tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<String>>>,
        );
        impl crate::ManualCallbackReader for ChannelManualReader {
            fn read_callback_url(
                &self,
                _cancel: ShutdownSignal,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<SecretString, ProxyError>> + Send + '_>,
            > {
                Box::pin(async move {
                    let rx = self
                        .0
                        .lock()
                        .await
                        .take()
                        .ok_or(ProxyError::AuthenticationFailed)?;
                    rx.await
                        .map(SecretString::from)
                        .map_err(|_| ProxyError::AuthenticationFailed)
                })
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let jwks = include_str!("fixtures/siwc-test-jwks-2026-12-02.json");
        let expected: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let token_expected = expected.clone();
        let token_issuer = issuer.clone();
        let disc_issuer = issuer.clone();
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let disc = disc_issuer.clone();
                    async move {
                        Json(serde_json::json!({
                            "issuer": disc,
                            "jwks_uri": format!("{disc}/jwks"),
                            "revocation_endpoint": format!("{disc}/revoke"),
                        }))
                    }
                }),
            )
            .route(
                "/jwks",
                get(move || async move { Json(serde_json::from_str::<serde_json::Value>(jwks).unwrap()) }),
            )
            .route(
                "/api/accounts/oauth/token",
                post(move |Form(form): Form<HashMap<String, String>>| {
                    let expected = token_expected.clone();
                    let iss = token_issuer.clone();
                    async move {
                        let (redirect_uri, nonce) = expected.lock().unwrap().clone().unwrap();
                        assert_eq!(form.get("redirect_uri").map(String::as_str), Some(redirect_uri.as_str()));
                        assert_eq!(form.get("client_id").map(String::as_str), Some("oaiapp_manual"));
                        let key = crate::providers::openai::oidc::tests::signing_key();
                        let claims = serde_json::json!({
                            "iss": iss,
                            "aud": ["oaiapp_manual"],
                            "exp": SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() + 120,
                            "nonce": nonce,
                            "sub": "manual-subject"
                        });
                        let id_token = crate::providers::openai::oidc::tests::signed_token(
                            &key,
                            "siwc-test-key",
                            &claims,
                        );
                        Json(serde_json::json!({
                            "access_token": "manual-access",
                            "refresh_token": "manual-refresh",
                            "id_token": id_token,
                            "token_type": "Bearer",
                            "expires_in": 3600,
                            "scope": "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
                        }))
                    }
                }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let oauth = SiwcOAuth::for_test(&issuer).unwrap();
        let host_id = "urn:uuid:9c2d6d7a-34a4-4f34-a204-74b7e8502912";

        // Reject port 0.
        let (tx0, _rx0) = tokio::sync::mpsc::unbounded_channel();
        let bad = oauth
            .login_with_options(
                host_id,
                None,
                &crate::SiwcLoginOptions {
                    callback_port: Some(0),
                    manual_callback: None,
                },
                Arc::new(ChannelObserver(tx0)),
                ShutdownSignal::new(),
            )
            .await;
        assert!(matches!(
            bad,
            Err(ProxyError::InvalidConfiguration("invalid_callback_port"))
        ));

        // Pick a free ephemeral port, release it, then pass it as explicit --callback-port with --manual-callback.
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixed_port = probe.local_addr().unwrap().port();
        drop(probe);

        let (url_tx, mut url_rx) = tokio::sync::mpsc::unbounded_channel();
        let (manual_tx, manual_rx) = tokio::sync::oneshot::channel();
        let options = crate::SiwcLoginOptions {
            callback_port: Some(fixed_port),
            manual_callback: Some(Arc::new(ChannelManualReader(tokio::sync::Mutex::new(
                Some(manual_rx),
            )))),
        };
        let oauth_clone = oauth.clone();
        let flow = tokio::spawn(async move {
            oauth_clone
                .login_with_options(
                    host_id,
                    None,
                    &options,
                    Arc::new(ChannelObserver(url_tx)),
                    ShutdownSignal::new(),
                )
                .await
        });
        let authorize = Url::parse(&url_rx.recv().await.unwrap()).unwrap();
        let params: HashMap<_, _> = authorize.query_pairs().into_owned().collect();
        let expected_redirect = format!("http://127.0.0.1:{fixed_port}/auth/callback");
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some(expected_redirect.as_str())
        );
        *expected.lock().unwrap() = Some((expected_redirect.clone(), params["nonce"].clone()));
        let pasted = format!(
            "{expected_redirect}?code=manual-code&state={}&client_id=oaiapp_manual",
            params["state"]
        );
        manual_tx.send(pasted).unwrap();
        let grant = timeout(Duration::from_secs(3), flow)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(grant.client_id, "oaiapp_manual");
        assert_eq!(grant.sub, "manual-subject");
        task.abort();
    }
    #[test]
    fn only_uuid_v4_host_ids_and_issued_client_ids_are_accepted() {
        assert!(valid_host_id(
            "urn:uuid:9c2d6d7a-34a4-4f34-a204-74b7e8502912"
        ));
        assert!(!valid_host_id(
            "urn:uuid:9c2d6d7a-34a4-1f34-a204-74b7e8502912"
        ));
        assert!(valid_client_id("oaiapp_test-123"));
        assert!(!valid_client_id("dynamic_agent_client"));
    }
    #[test]
    fn production_endpoints_are_fixed_to_auth_origin() {
        let oauth = SiwcOAuth::new().unwrap();
        assert_eq!(
            oauth.endpoint(TOKEN_PATH).unwrap().as_str(),
            "https://auth.openai.com/api/accounts/oauth/token"
        );
        assert!(validate_origin(&Url::parse("https://evil.invalid").unwrap()).is_err());
    }
    #[tokio::test]
    async fn test_constructor_accepts_loopback_only() {
        assert!(SiwcOAuth::for_test("http://127.0.0.1:43001").is_ok());
        assert!(SiwcOAuth::for_test("http://example.invalid").is_err());
    }
}
