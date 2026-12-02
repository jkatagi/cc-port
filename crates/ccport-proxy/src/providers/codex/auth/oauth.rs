use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::SecretString;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};
use url::Url;

use crate::{AuthAction, AuthEvent, AuthObserver, CredentialValue, ProxyError, ShutdownSignal};

use super::constants::{
    CLIENT_ID, DEVICE_POLL_SAFETY_MARGIN_MS, ISSUER, OAUTH_PORT, OAUTH_REDIRECT_URI,
};
const MAX_BODY: usize = 64 * 1024;
const FLOW_TIMEOUT: Duration = Duration::from_secs(300);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct DeviceInit {
    device_auth_id: String,
    user_code: String,
    #[serde(default)]
    interval: String,
}

#[derive(Deserialize)]
struct DevicePoll {
    authorization_code: String,
    code_verifier: String,
}

struct Endpoints {
    issuer: Url,
}

impl Endpoints {
    fn production() -> Self {
        Self {
            issuer: Url::parse(ISSUER).expect("pinned issuer URL is valid"),
        }
    }

    fn endpoint(&self, path: &str) -> Url {
        self.issuer.join(path).expect("pinned auth route is valid")
    }

    fn validate(&self) -> Result<(), ProxyError> {
        if self.issuer.scheme() != "https" || self.issuer.host_str() != Some("auth.openai.com") {
            #[cfg(not(test))]
            return Err(ProxyError::AuthenticationFailed);
            #[cfg(test)]
            if self.issuer.scheme() != "http"
                || !matches!(self.issuer.host_str(), Some("127.0.0.1" | "localhost"))
            {
                return Err(ProxyError::AuthenticationFailed);
            }
        }
        Ok(())
    }
}

/// Codex OAuth HTTP client. It does not follow redirects or use environment proxies.
fn http_client() -> Result<reqwest::Client, ProxyError> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(REQUEST_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| ProxyError::AuthenticationFailed)
}

pub(crate) async fn login(
    action: AuthAction,
    observer: Arc<dyn AuthObserver>,
    cancel: ShutdownSignal,
) -> Result<CredentialValue, ProxyError> {
    match action {
        AuthAction::CodexBrowser => browser_login(Endpoints::production(), observer, cancel).await,
        AuthAction::CodexDevice => device_login(Endpoints::production(), observer, cancel).await,
        AuthAction::GlmApiKey(_) => Err(ProxyError::AuthenticationFailed),
    }
}

async fn browser_login(
    endpoints: Endpoints,
    observer: Arc<dyn AuthObserver>,
    cancel: ShutdownSignal,
) -> Result<CredentialValue, ProxyError> {
    if cancel.is_cancelled() {
        return Err(ProxyError::AuthenticationCancelled);
    }
    endpoints.validate()?;
    let listener = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
        result = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], OAUTH_PORT))) => result.map_err(|_| ProxyError::ListenerFailure)?,
    };
    browser_flow(endpoints, observer, cancel, listener, OAUTH_REDIRECT_URI).await
}

async fn browser_flow(
    endpoints: Endpoints,
    observer: Arc<dyn AuthObserver>,
    cancel: ShutdownSignal,
    listener: TcpListener,
    redirect_uri: &str,
) -> Result<CredentialValue, ProxyError> {
    let verifier = random_token(32)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let state = random_token(32)?;
    let mut auth_url = endpoints.endpoint("/oauth/authorize");
    auth_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("state", &state)
        .append_pair("originator", "claude-code-proxy");
    observer.on_event(AuthEvent::Browser {
        url: SecretString::from(auth_url.to_string()),
    });

    let deadline = Instant::now() + FLOW_TIMEOUT;
    loop {
        let accepted = tokio::select! {
            _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(ProxyError::AuthenticationFailed),
            result = listener.accept() => result.map_err(|_| ProxyError::ListenerFailure)?,
        };
        let mut stream = accepted.0;
        let request = tokio::select! {
            _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(ProxyError::AuthenticationFailed),
            result = timeout(Duration::from_secs(5), read_request(&mut stream)) => match result {
                Ok(Ok(req)) => req,
                _ => { respond(&mut stream, 400).await; continue; }
            }
        };
        let mut request_line = request.split_ascii_whitespace();
        let target = match (
            request_line.next(),
            request_line.next(),
            request_line.next(),
            request_line.next(),
        ) {
            (Some("GET"), Some(target), Some("HTTP/1.0" | "HTTP/1.1"), None) => target,
            _ => {
                respond(&mut stream, 400).await;
                continue;
            }
        };
        let Some(query) = target.strip_prefix("/auth/callback?") else {
            respond(&mut stream, 404).await;
            continue;
        };
        // A state mismatch fails the entire flow; do not retry with another request.
        let code = match callback_code(query, &state) {
            Ok(code) => code,
            Err(()) => {
                respond(&mut stream, 400).await;
                return Err(ProxyError::AuthenticationFailed);
            }
        };
        let result = post_form(
            &endpoints,
            "oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", redirect_uri),
                ("client_id", CLIENT_ID),
                ("code_verifier", verifier.as_str()),
            ],
            &cancel,
        )
        .await
        .and_then(|response| into_credential(parse_json(&response)?, &cancel));
        respond(&mut stream, if result.is_ok() { 200 } else { 400 }).await;
        return result;
    }
}

async fn device_login(
    endpoints: Endpoints,
    observer: Arc<dyn AuthObserver>,
    cancel: ShutdownSignal,
) -> Result<CredentialValue, ProxyError> {
    device_flow(
        endpoints,
        observer,
        cancel,
        Duration::from_millis(DEVICE_POLL_SAFETY_MARGIN_MS),
    )
    .await
}

async fn device_flow(
    endpoints: Endpoints,
    observer: Arc<dyn AuthObserver>,
    cancel: ShutdownSignal,
    safety_margin: Duration,
) -> Result<CredentialValue, ProxyError> {
    endpoints.validate()?;
    let init_body = serde_json::json!({"client_id": CLIENT_ID});
    let init_bytes = post_json(
        &endpoints,
        "api/accounts/deviceauth/usercode",
        init_body,
        &cancel,
    )
    .await?
    .ok_or(ProxyError::AuthenticationFailed)?;
    let init: DeviceInit = parse_json(&init_bytes)?;
    if init.user_code.is_empty() || init.device_auth_id.is_empty() {
        return Err(ProxyError::AuthenticationFailed);
    }
    observer.on_event(AuthEvent::Device {
        verification_uri: SecretString::from("https://auth.openai.com/codex/device"),
        user_code: SecretString::from(init.user_code.clone()),
    });
    let interval = parse_interval(&init.interval) + safety_margin;
    let deadline = Instant::now() + FLOW_TIMEOUT;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
            _ = tokio::time::sleep_until(deadline) => return Err(ProxyError::AuthenticationFailed),
            _ = tokio::time::sleep(interval.min(FLOW_TIMEOUT)) => {}
        }
        let body =
            serde_json::json!({"device_auth_id": init.device_auth_id, "user_code": init.user_code});
        let Some(bytes) =
            post_json(&endpoints, "api/accounts/deviceauth/token", body, &cancel).await?
        else {
            continue;
        };
        let poll: DevicePoll = parse_json(&bytes)?;
        let exchange = post_form(
            &endpoints,
            "oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("code", &poll.authorization_code),
                (
                    "redirect_uri",
                    "https://auth.openai.com/deviceauth/callback",
                ),
                ("client_id", CLIENT_ID),
                ("code_verifier", &poll.code_verifier),
            ],
            &cancel,
        )
        .await?;
        return into_credential(parse_json(&exchange)?, &cancel);
    }
}

async fn post_json(
    endpoints: &Endpoints,
    path: &str,
    body: serde_json::Value,
    cancel: &ShutdownSignal,
) -> Result<Option<Vec<u8>>, ProxyError> {
    let request = http_client()?.post(endpoints.endpoint(path)).json(&body);
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
        result = request.send() => result.map_err(|_| ProxyError::AuthenticationFailed)?,
    };
    let status = response.status();
    let bytes = bounded_body(response, cancel).await?;
    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(ProxyError::AuthenticationFailed);
    }
    Ok(Some(bytes))
}

async fn post_form(
    endpoints: &Endpoints,
    path: &str,
    form: &[(&str, &str)],
    cancel: &ShutdownSignal,
) -> Result<Vec<u8>, ProxyError> {
    let request = http_client()?.post(endpoints.endpoint(path)).form(&form);
    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
        result = request.send() => result.map_err(|_| ProxyError::AuthenticationFailed)?,
    };
    if !response.status().is_success() {
        return Err(ProxyError::AuthenticationFailed);
    }
    bounded_body(response, cancel).await
}

async fn bounded_body(
    response: reqwest::Response,
    cancel: &ShutdownSignal,
) -> Result<Vec<u8>, ProxyError> {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Err(ProxyError::AuthenticationFailed);
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(ProxyError::AuthenticationCancelled),
            item = futures_util::StreamExt::next(&mut stream) => item,
        };
        match next {
            Some(Ok(chunk)) if body.len().saturating_add(chunk.len()) <= MAX_BODY => {
                body.extend_from_slice(&chunk)
            }
            Some(Ok(_)) | Some(Err(_)) => return Err(ProxyError::AuthenticationFailed),
            None => return Ok(body),
        }
    }
}

fn parse_json<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, ProxyError> {
    serde_json::from_slice(bytes).map_err(|_| ProxyError::AuthenticationFailed)
}

fn into_credential(tokens: Tokens, cancel: &ShutdownSignal) -> Result<CredentialValue, ProxyError> {
    if cancel.is_cancelled() {
        return Err(ProxyError::AuthenticationCancelled);
    }
    if tokens.access_token.is_empty()
        || tokens.refresh_token.is_empty()
        || tokens.expires_in == Some(0)
    {
        return Err(ProxyError::AuthenticationFailed);
    }
    let account_id = tokens
        .id_token
        .as_deref()
        .and_then(account_id_from_jwt)
        .or_else(|| account_id_from_jwt(&tokens.access_token));
    let lifetime = Duration::from_secs(tokens.expires_in.unwrap_or(3600).min(365 * 24 * 60 * 60));
    let expires_at = SystemTime::now() + lifetime;
    Ok(CredentialValue::Codex {
        access: SecretString::from(tokens.access_token),
        refresh: SecretString::from(tokens.refresh_token),
        account_id,
        expires_at,
    })
}

fn account_id_from_jwt(jwt: &str) -> Option<String> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            value
                .get("https://api.openai.com/auth")?
                .get("chatgpt_account_id")?
                .as_str()
        })
        .map(str::to_owned)
}

fn callback_code(query: &str, expected_state: &str) -> Result<String, ()> {
    let mut state = None;
    let mut code = None;
    let mut has_error = false;
    let mut duplicate_parameter = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "state" => duplicate_parameter |= state.replace(value.into_owned()).is_some(),
            "code" => duplicate_parameter |= code.replace(value.into_owned()).is_some(),
            "error" => has_error = true,
            _ => {}
        }
    }
    if state.as_deref() != Some(expected_state) || has_error || duplicate_parameter {
        return Err(());
    }
    code.filter(|value| !value.is_empty()).ok_or(())
}

fn parse_interval(value: &str) -> Duration {
    let seconds = value.parse::<u64>().ok().filter(|n| *n > 0).unwrap_or(5);
    Duration::from_secs(seconds.min(FLOW_TIMEOUT.as_secs()))
}

fn random_token(bytes: usize) -> Result<String, ProxyError> {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random).map_err(|_| ProxyError::AuthenticationFailed)?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

async fn read_request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut data = Vec::with_capacity(1024);
    let mut buf = [0u8; 512];
    while data.len() < 8192 {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if data.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    if data.len() >= 8192 {
        return Err(std::io::Error::other("request too large"));
    }
    Ok(String::from_utf8_lossy(&data)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned())
}

async fn respond(stream: &mut TcpStream, status: u16) {
    let (reason, body) = match status {
        200 => ("OK", "Authorization complete. You may close this window."),
        400 => ("Bad Request", "Authentication failed."),
        _ => ("Not Found", "Not found."),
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

    #[test]
    fn parses_upstream_interval_safely() {
        assert_eq!(parse_interval("2"), Duration::from_secs(2));
        assert_eq!(parse_interval("999999"), FLOW_TIMEOUT);
        assert_eq!(parse_interval("bad"), Duration::from_secs(5));
    }

    #[test]
    fn account_claims_are_extracted_without_exposing_tokens() {
        let payload = URL_SAFE_NO_PAD.encode(br#"{"chatgpt_account_id":"acct_dummy"}"#);
        assert_eq!(
            account_id_from_jwt(&format!("x.{payload}.x")),
            Some("acct_dummy".into())
        );
    }

    struct Observer;
    impl AuthObserver for Observer {
        fn on_event(&self, _event: AuthEvent) {}
    }

    fn test_endpoints(url: &str) -> Endpoints {
        Endpoints {
            issuer: Url::parse(url).unwrap(),
        }
    }

    #[test]
    fn rejects_invalid_browser_state_and_duplicate_state() {
        assert!(callback_code("code=code_dummy&state=wrong", "expected").is_err());
        assert!(
            callback_code("code=code_dummy&state=expected&state=expected", "expected").is_err()
        );
        assert!(callback_code("code=code_dummy&state=expected", "expected").is_ok());
    }

    #[tokio::test]
    async fn browser_login_observes_cancellation_before_network_or_listener_work() {
        let cancel = ShutdownSignal::new();
        cancel.cancel();
        let result = browser_login(Endpoints::production(), Arc::new(Observer), cancel).await;
        assert!(matches!(result, Err(ProxyError::AuthenticationCancelled)));
    }

    #[tokio::test]
    async fn browser_callback_round_trips_state_pkce_and_code_locally() {
        use axum::{Json, Router, routing::post};
        use secrecy::ExposeSecret;
        use tokio::sync::mpsc;

        struct BrowserObserver(mpsc::UnboundedSender<AuthEvent>);
        impl AuthObserver for BrowserObserver {
            fn on_event(&self, event: AuthEvent) {
                self.0.send(event).unwrap();
            }
        }
        let (forms, mut form_rx) = mpsc::unbounded_channel();
        let issuer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoints = test_endpoints(&format!("http://{}", issuer.local_addr().unwrap()));
        let issuer_task = tokio::spawn(async move {
            let app = Router::new().route("/oauth/token", post(move |body: String| {
                let forms = forms.clone();
                async move {
                    forms.send(body).unwrap();
                    Json(serde_json::json!({"access_token":"fixture-access", "refresh_token":"fixture-refresh", "expires_in":3600}))
                }
            }));
            axum::serve(issuer, app).await.unwrap();
        });
        let callback = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = format!("http://{}/auth/callback", callback.local_addr().unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let flow_redirect = redirect.clone();
        let flow = tokio::spawn(async move {
            browser_flow(
                endpoints,
                Arc::new(BrowserObserver(tx)),
                ShutdownSignal::new(),
                callback,
                &flow_redirect,
            )
            .await
        });
        let AuthEvent::Browser { url } = timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("Unexpected authentication event");
        };
        let url = Url::parse(url.expose_secret()).unwrap();
        let params: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        let callback_url = format!("{redirect}?code=fixture-code&state={}", params["state"]);
        let result = http_client()
            .unwrap()
            .get(callback_url)
            .send()
            .await
            .unwrap();
        assert!(result.status().is_success());
        assert!(matches!(
            flow.await.unwrap().unwrap(),
            CredentialValue::Codex { .. }
        ));
        let form = form_rx.recv().await.unwrap();
        let form: std::collections::BTreeMap<_, _> = url::form_urlencoded::parse(form.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(form["code"], "fixture-code");
        assert_eq!(
            params["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()))
        );
        issuer_task.abort();
    }

    #[tokio::test]
    async fn device_flow_handles_pending_and_exchanges_dummy_tokens() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let poll_count = polls.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut request = [0u8; 4096];
                let n = stream.read(&mut request).await.unwrap_or(0);
                let line = String::from_utf8_lossy(&request[..n])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let (status, body) = if line.contains("/usercode") {
                    (
                        "200 OK",
                        r#"{"device_auth_id":"id_dummy","user_code":"CODE-DUMMY","interval":"1"}"#,
                    )
                } else if line.contains("/deviceauth/token")
                    && poll_count.fetch_add(1, Ordering::SeqCst) == 0
                {
                    ("403 Forbidden", r#"{"error":"pending"}"#)
                } else if line.contains("/deviceauth/token") {
                    (
                        "200 OK",
                        r#"{"authorization_code":"auth_dummy","code_verifier":"verifier_dummy"}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"access_token":"access_dummy","refresh_token":"refresh_dummy","expires_in":3600}"#,
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = timeout(
                    Duration::from_secs(1),
                    stream.write_all(response.as_bytes()),
                )
                .await;
                if line.contains("/oauth/token") {
                    break;
                }
            }
        });
        let endpoints = test_endpoints(&format!("http://{addr}"));
        let result = device_flow(
            endpoints,
            Arc::new(Observer),
            ShutdownSignal::new(),
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(matches!(result, CredentialValue::Codex { .. }));
        server.await.unwrap();
    }
}
