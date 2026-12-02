use super::*;
use axum::http::HeaderValue;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct PendingDispatch {
    started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

struct DropNotice(Arc<std::sync::atomic::AtomicBool>);

impl Drop for DropNotice {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl Dispatch for PendingDispatch {
    async fn handle(
        &self,
        _path: &str,
        _query: Option<&str>,
        _headers: HeaderMap,
        _body: Bytes,
        _cancel: CancellationToken,
    ) -> Response {
        let _notice = DropNotice(Arc::clone(&self.dropped));
        if let Some(started) = self.started.lock().unwrap().take() {
            let _ = started.send(());
        }
        std::future::pending().await
    }
}

struct MockDispatch {
    calls: AtomicUsize,
    observed_key: std::sync::Mutex<bool>,
}

#[async_trait::async_trait]
impl Dispatch for MockDispatch {
    async fn handle(
        &self,
        path: &str,
        _query: Option<&str>,
        headers: HeaderMap,
        body: Bytes,
        _cancel: CancellationToken,
    ) -> Response {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.observed_key.lock().unwrap() = headers.contains_key("x-ccport-key");
        (StatusCode::OK, format!("{path}:{}", body.len())).into_response()
    }
}

fn test_health() -> HealthInfo {
    HealthInfo {
        product: "ccport-proxy",
        api_version: 1,
        version: "test",
        instance_id: crate::InstanceId("local-test".into()),
        state: HealthState::Ready,
        capabilities: Default::default(),
    }
}

async fn request(address: std::net::SocketAddr, path: &str, headers: &[(&str, &str)]) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let method = if path == "/health" || path == "/healthz" || path == "/v1/models" {
        "GET"
    } else {
        "POST"
    };
    let mut wire = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n",
        address.port()
    );
    for (name, value) in headers {
        wire.push_str(&format!("{name}: {value}\r\n"));
    }
    wire.push_str("\r\n");
    stream.write_all(wire.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8_lossy(&response).into_owned()
}

#[tokio::test]
async fn health_is_public_low_information_and_draining_is_observable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let dispatch = Arc::new(MockDispatch {
        calls: AtomicUsize::new(0),
        observed_key: std::sync::Mutex::new(false),
    });
    let mut server = start(
        listener,
        IngressKey::generate().unwrap(),
        test_health(),
        false,
        dispatch,
    )
    .unwrap();
    let body = request(address, "/health", &[]).await;
    assert!(body.starts_with("HTTP/1.1 200"));
    assert!(body.contains("\"state\":\"ready\""));
    assert!(body.contains("\"capabilities\""));
    server.request_shutdown();
    assert_eq!(server.health().state, HealthState::Draining);
    assert!(!server.wait().await.unwrap().forced);
}

#[tokio::test]
async fn ingress_is_required_and_removed_before_dispatch() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let dispatch = Arc::new(MockDispatch {
        calls: AtomicUsize::new(0),
        observed_key: std::sync::Mutex::new(false),
    });
    let ingress = IngressKey::generate().unwrap();
    let key = ingress.expose_secret().to_owned();
    let server = start(listener, ingress, test_health(), false, dispatch.clone()).unwrap();
    assert!(
        request(address, "/v1/messages", &[("x-ccport-key", "wrong")])
            .await
            .starts_with("HTTP/1.1 401")
    );
    let response = request(address, "/v1/messages", &[("x-ccport-key", &key)]).await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 1);
    assert!(!*dispatch.observed_key.lock().unwrap());
    drop(server);
}

#[tokio::test]
async fn rejects_untrusted_host_origin_and_openai_routes_when_disabled() {
    let dispatch = Arc::new(MockDispatch {
        calls: AtomicUsize::new(0),
        observed_key: std::sync::Mutex::new(false),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ingress = IngressKey::generate().unwrap();
    let key = ingress.expose_secret().to_owned();
    let server = start(listener, ingress, test_health(), false, dispatch.clone()).unwrap();

    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(format!(
        "GET /v1/messages HTTP/1.1\r\nHost: localhost:{}\r\nConnection: close\r\nx-ccport-key: {key}\r\n\r\n",
        address.port()
    ).as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 400"));

    assert!(
        request(address, "/v1/chat/completions", &[("x-ccport-key", &key)])
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(
        request(address, "/v1/responses", &[("x-ccport-key", &key)])
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(
        request(
            address,
            "/v1/messages",
            &[("x-ccport-key", &key), ("origin", "http://127.0.0.1")]
        )
        .await
        .starts_with("HTTP/1.1 400")
    );
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 0);
    drop(server);
}

#[tokio::test]
async fn forced_shutdown_cancels_dispatch_and_drops_its_future() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let ingress = IngressKey::generate().unwrap();
    let key = ingress.expose_secret().to_owned();
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let dispatch = Arc::new(PendingDispatch {
        started: std::sync::Mutex::new(Some(started_tx)),
        dropped: Arc::clone(&dropped),
    });
    let mut server = start(listener, ingress, test_health(), false, dispatch).unwrap();
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nx-ccport-key: {key}\r\nContent-Length: 0\r\n\r\n",
        address.port()
    ).as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), started_rx)
        .await
        .unwrap()
        .unwrap();

    let status = server.shutdown(Duration::ZERO).await.unwrap();
    assert!(status.forced);
    tokio::time::timeout(Duration::from_secs(1), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn chunked_oversize_and_draining_have_expected_http_status() {
    let dispatch = Arc::new(MockDispatch {
        calls: AtomicUsize::new(0),
        observed_key: std::sync::Mutex::new(false),
    });
    let ingress = IngressKey::generate().unwrap();
    let state = AppState {
        ingress: Arc::new(ingress.clone()),
        port: 43210,
        health: Arc::new(std::sync::RwLock::new(test_health())),
        draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        forced: CancellationToken::new(),
        openai_surface: false,
        dispatch: dispatch.clone(),
    };
    let chunk = Bytes::from(vec![0_u8; 1024 * 1024]);
    let body = Body::from_stream(futures_util::stream::iter(
        (0..65).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
    ));
    let request = Request::post("/v1/messages")
        .header("host", "127.0.0.1:43210")
        .header(crate::INGRESS_HEADER, ingress.expose_secret())
        .body(body)
        .unwrap();
    let response = handle_request(State(state.clone()), request).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(dispatch.calls.load(Ordering::SeqCst), 0);
    begin_draining(&state.health, &state.draining);
    let request = Request::get("/healthz")
        .header("host", "127.0.0.1:43210")
        .body(Body::empty())
        .unwrap();
    let response = handle_request(State(state), request).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[test]
fn rejects_duplicate_hosts_and_oversized_declared_content_lengths() {
    assert!(!constant_time_equal(b"wrong", b"test-key"));
    assert!(constant_time_equal(b"test-key", b"test-key"));
    let mut headers = HeaderMap::new();
    headers.append("x-ccport-key", HeaderValue::from_static("test-key"));
    headers.append("x-ccport-key", HeaderValue::from_static("test-key"));
    assert!(!valid_ingress(&headers, b"test-key"));
    headers.clear();
    headers.append("host", HeaderValue::from_static("127.0.0.1:43210"));
    headers.append("host", HeaderValue::from_static("127.0.0.1:43210"));
    assert!(!valid_host(&headers, 43210));
    headers.clear();
    headers.insert("content-length", HeaderValue::from_static("70000000"));
    assert!(request_content_length(&headers).unwrap().unwrap() > MAX_REQUEST_BYTES as u64);
    headers.insert("content-length", HeaderValue::from_static("nope"));
    assert!(request_content_length(&headers).is_err());
    headers.append("content-length", HeaderValue::from_static("0"));
    assert!(request_content_length(&headers).is_err());
}
