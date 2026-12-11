use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use axum::routing::post;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use slim::{config::Config, proxy};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::sleep;

const ANTHROPIC_EVENT: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n";
const OPENAI_EVENT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n";
const OPENAI_STREAM: &str =
    "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\ndata: [DONE]\n\n";

#[tokio::test]
async fn models_and_large_requests_use_versioned_endpoints_and_explicit_client_auth()
-> anyhow::Result<()> {
    let upstream = serve(Router::new()
        .route("/v1beta/openai/models", axum::routing::get(|uri: Uri, headers: HeaderMap| async move {
            axum::Json(json!({
                "authorization": headers.get("authorization").and_then(|value| value.to_str().ok()),
                "api_key": headers.get("x-api-key").and_then(|value| value.to_str().ok()),
                "content_type": headers.get("content-type").and_then(|value| value.to_str().ok()),
                "query": uri.query(),
            }))
        }))
        .route("/v1beta/openai/chat/completions", post(|bytes: Bytes| async move {
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            axum::Json(json!({"model":request["model"],"length":request["padding"].as_str().unwrap().len()}))
        }))).await;
    let mut config = Config::from_yaml(&format!(
        "providers: [{{ name: primary, protocol: openai, base_url: '{}', forward_client_auth: true, model_map: {{gpt-test: mapped}} }}]\nroutes: [{{match_model: 'gpt-*', providers: [primary]}}]",
        upstream.url("/v1beta/openai")
    ))?;
    let directory = tempfile::tempdir()?;
    let runtime =
        slim::proxy::Runtime::new(config.clone(), directory.path().to_owned(), None, None)?;
    let proxy = serve(runtime.app()).await;
    let client = client();
    for (auth, expected) in [(true, Some("Bearer demo-key")), (false, None)] {
        config.providers[0].forward_client_auth = auth;
        runtime.reload(config.clone());
        let request = client
            .get(proxy.url("/v1/models?limit=2"))
            .bearer_auth("demo-key")
            .header("x-api-key", "gateway-key");
        let content_type = (!auth).then_some("application/custom+json");
        let request = match content_type {
            Some(value) => request.header("content-type", value),
            None => request,
        };
        let body = request.send().await?.error_for_status()?.bytes().await?;
        let value: Value = serde_json::from_slice(&body)?;
        assert_eq!(value["authorization"].as_str(), expected);
        assert_eq!(value["api_key"].as_str(), auth.then_some("gateway-key"));
        assert_eq!(value["content_type"].as_str(), content_type);
        assert_eq!(value["query"], "limit=2");
    }
    let result = client
        .post(proxy.url("/v1/chat/completions"))
        .body(json!({"model":"gpt-test","padding":"x".repeat(128 * 1024)}).to_string())
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    assert_eq!(
        serde_json::from_slice::<Value>(&result)?,
        json!({"model":"mapped","length":128 * 1024})
    );
    Ok(())
}

#[tokio::test]
async fn model_discovery_selects_one_protocol_before_upstream_retries() -> anyhow::Result<()> {
    let openai =
        serve(Router::new().route("/v1/models", axum::routing::get(|| async { "openai" }))).await;
    let primary = serve(Router::new().route(
        "/v1/models",
        axum::routing::get(|| async { StatusCode::BAD_GATEWAY }),
    ))
    .await;
    let fallback = serve(Router::new().route(
        "/v1/models",
        axum::routing::get(|uri: Uri, headers: HeaderMap| async move {
            axum::Json(json!({
                "query": uri.query(),
                "anthropic_version": headers.get("anthropic-version").and_then(|value| value.to_str().ok()),
                "api_key": headers.get("x-api-key").and_then(|value| value.to_str().ok()),
                "content_type": headers.get("content-type").and_then(|value| value.to_str().ok()),
            }))
        }),
    ))
    .await;
    let mut config = Config::from_yaml(&format!(
        r#"
providers:
  - {{ name: openai, protocol: openai, base_url: '{}' }}
  - {{ name: primary, protocol: anthropic, base_url: '{}' }}
  - {{ name: fallback, protocol: anthropic, base_url: '{}', tier: 2, forward_client_auth: true }}
routes:
  - {{ match_model: 'gpt-*', providers: [openai] }}
  - {{ match_model: 'claude-*', providers: [primary, fallback] }}
"#,
        openai.url("/v1"),
        primary.url(""),
        fallback.url("/v1")
    ))?;
    let directory = tempfile::tempdir()?;
    let runtime = proxy::Runtime::new(config.clone(), directory.path().to_owned(), None, None)?;
    let proxy = serve(runtime.app()).await;
    let client = client();
    let list_url = proxy.url("/v1/models?limit=3&after_id=claude-test");

    let default = client.get(&list_url).send().await?.error_for_status()?;
    assert_eq!(default.text().await?, "openai");
    let openai_hint = client
        .get(&list_url)
        .header("openai-organization", "organization")
        .header("x-api-key", "gateway-key")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(openai_hint.text().await?, "openai");

    for (hint, value, version, key) in [
        ("anthropic-version", "2023-06-01", Some("2023-06-01"), None),
        ("x-api-key", "client-key", None, Some("client-key")),
    ] {
        let body = client
            .get(&list_url)
            .header(hint, value)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        let body: Value = serde_json::from_slice(&body)?;
        assert_eq!(body["query"], "limit=3&after_id=claude-test");
        assert_eq!(body["anthropic_version"].as_str(), version);
        assert_eq!(body["api_key"].as_str(), key);
        assert!(body["content_type"].is_null());
    }

    let mut anthropic_only = config.clone();
    anthropic_only
        .providers
        .retain(|provider| provider.name != "openai");
    anthropic_only.routes.remove(0);
    runtime.reload(anthropic_only);
    let response = client.get(&list_url).send().await?.error_for_status()?;
    let body: Value = serde_json::from_slice(&response.bytes().await?)?;
    assert_eq!(body["query"], "limit=3&after_id=claude-test");

    config
        .providers
        .retain(|provider| provider.name != "fallback");
    config.routes.clear();
    runtime.reload(config);
    let failure = client
        .get(&list_url)
        .header("anthropic-version", "2023-06-01")
        .send()
        .await?;
    assert_eq!(failure.status(), StatusCode::BAD_GATEWAY);
    Ok(())
}

#[tokio::test]
async fn anthropic_overload_in_first_sse_event_is_retried() -> anyhow::Result<()> {
    let primary = serve(Router::new().route("/v1/messages", post(|| async {
        sse("event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}\n\n")
    }))).await;
    let fallback =
        serve(Router::new().route("/v1/messages", post(|| async { sse(ANTHROPIC_EVENT) }))).await;
    let config = Config::from_yaml(&format!(
        "providers: [{{name: main, protocol: anthropic, base_url: '{}'}}, {{name: backup, protocol: anthropic, base_url: '{}', tier: 2}}]",
        primary.url(""),
        fallback.url("")
    ))?;
    let proxy = serve(proxy::app(config)?).await;
    let response = client()
        .post(proxy.url("/v1/messages"))
        .body(r#"{"model":"claude-test","stream":true}"#)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await?, ANTHROPIC_EVENT);
    Ok(())
}

struct TestServer {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(app: Router) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    TestServer { address, task }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

#[tokio::test]
async fn rejects_excess_large_uploads_before_reading_their_body() -> anyhow::Result<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
        sync::Semaphore,
        time::timeout,
    };
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let upstream = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let entered = entered.clone();
            let release = release.clone();
            move |body: Bytes| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    if body.len() > 64 * 1024 {
                        entered.add_permits(1);
                        release.acquire().await.unwrap().forget();
                    }
                    "{}"
                }
            }
        }),
    ))
    .await;
    let config = Config::from_yaml(&format!(
        "providers: [{{name: test, protocol: openai, base_url: '{}'}}]",
        upstream.url("")
    ))?;
    let proxy = serve(proxy::app(config)?).await;
    let client = client();
    let url = proxy.url("/v1/chat/completions");
    let mut uploads = Vec::new();
    for _ in 0..4 {
        let req = client
            .post(&url)
            .body(json!({"model":"test","padding":"x".repeat(70_000)}).to_string());
        uploads.push(tokio::spawn(
            async move { req.send().await?.error_for_status() },
        ));
    }
    timeout(Duration::from_secs(4), entered.acquire_many(4))
        .await??
        .forget();
    for framing in ["Content-Length: 1048576", "Transfer-Encoding: chunked"] {
        let mut socket = TcpStream::connect(proxy.address).await?;
        socket
            .write_all(
                format!(
                    "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\n{framing}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let mut status = String::new();
        timeout(
            Duration::from_secs(2),
            BufReader::new(socket).read_line(&mut status),
        )
        .await??;
        assert!(status.starts_with("HTTP/1.1 503"), "{status}");
    }
    client
        .post(&url)
        .body(r#"{"model":"test"}"#)
        .send()
        .await?
        .error_for_status()?;
    release.add_permits(4);
    for upload in uploads {
        upload.await??;
    }
    release.add_permits(1);
    client
        .post(url)
        .body(json!({"model":"test","p":"x".repeat(70_000)}).to_string())
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

#[tokio::test]
async fn releases_large_slot_for_small_chunked_requests_while_waiting_on_upstream()
-> anyhow::Result<()> {
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
        sync::Semaphore,
        time::timeout,
    };
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let upstream = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let entered = entered.clone();
            let release = release.clone();
            move |body: Bytes| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    if body.windows(11).any(|window| window == b"\"hold\":true") {
                        entered.add_permits(1);
                        release.acquire().await.unwrap().forget();
                    }
                    "{}"
                }
            }
        }),
    ))
    .await;
    let config = Config::from_yaml(&format!(
        "providers: [{{name: test, protocol: openai, base_url: '{}'}}]",
        upstream.url("")
    ))?;
    let proxy = serve(proxy::app(config)?).await;
    let payload = r#"{"model":"test","hold":true}"#;
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{payload}\r\n0\r\n\r\n",
        payload.len()
    );
    let mut held = Vec::new();
    for _ in 0..4 {
        let address = proxy.address;
        let request = request.clone();
        held.push(tokio::spawn(async move {
            let mut socket = TcpStream::connect(address).await?;
            socket.write_all(request.as_bytes()).await?;
            let mut status = String::new();
            BufReader::new(socket).read_line(&mut status).await?;
            anyhow::Ok(status)
        }));
    }
    timeout(Duration::from_secs(4), entered.acquire_many(4))
        .await??
        .forget();
    client()
        .post(proxy.url("/v1/chat/completions"))
        .body(json!({"model":"test","padding":"x".repeat(70_000)}).to_string())
        .send()
        .await?
        .error_for_status()?;
    release.add_permits(4);
    for task in held {
        let status = timeout(Duration::from_secs(4), task).await???;
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    }
    Ok(())
}

fn sse(body: impl Into<Body>) -> Response {
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(body.into())
        .unwrap()
}

fn openai_request(client: &reqwest::Client, proxy: &TestServer) -> reqwest::RequestBuilder {
    client
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(json!({"model": "gpt-test", "messages": [], "stream": true}).to_string())
}

async fn openai_proxy(
    primary: &TestServer,
    backup: &TestServer,
    timeout: &str,
) -> anyhow::Result<TestServer> {
    let primary = primary.url("/v1");
    let backup = backup.url("");
    let config = Config::from_yaml(&format!(
        r#"
server:
  first_byte_timeout: {timeout}
providers:
  - name: primary
    protocol: openai
    base_url: {primary}
    api_key: configured-openai-key
    tier: 1
  - name: backup
    protocol: openai
    base_url: {backup}
    tier: 2
routes:
  - match_model: 'gpt-*'
    strategy: swrr_with_fallback
    providers: [primary, backup]
"#
    ))?;
    Ok(serve(proxy::app(config)?).await)
}

struct ObservedRequest {
    uri: String,
    headers: HeaderMap,
    body: Value,
}

#[tokio::test]
async fn anthropic_rate_limit_falls_back_and_cools_down() -> anyhow::Result<()> {
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let primary = serve(Router::new().route(
        "/v1/messages",
        post({
            let primary_calls = primary_calls.clone();
            move || async move {
                primary_calls.fetch_add(1, Ordering::SeqCst);
                (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")])
            }
        }),
    ))
    .await;

    let request_log = Arc::new(Mutex::new(Vec::new()));
    let backup = serve(Router::new().route(
        "/relay/v1/messages",
        post({
            let request_log = request_log.clone();
            move |request: Request| async move {
                let (parts, body) = request.into_parts();
                let body = to_bytes(body, 16 * 1024).await.unwrap();
                request_log.lock().unwrap().push(ObservedRequest {
                    uri: parts.uri.to_string(),
                    headers: parts.headers,
                    body: serde_json::from_slice(&body).unwrap(),
                });
                sse(ANTHROPIC_EVENT)
            }
        }),
    ))
    .await;

    let config = Config::from_yaml(&format!(
        r#"
providers:
  - name: primary
    protocol: anthropic
    base_url: {}
    tier: 1
  - name: backup
    protocol: anthropic
    base_url: {}
    api_key: configured-anthropic-key
    tier: 2
    model_map:
      claude-test: relay/claude-test
routes:
  - match_model: 'claude-*'
    strategy: swrr_with_fallback
    providers: [primary, backup]
"#,
        primary.url(""),
        backup.url("/relay")
    ))?;
    let proxy = serve(proxy::app(config)?).await;
    let client = client();
    let body = json!({
        "model": "claude-test",
        "max_tokens": 32,
        "stream": true,
        "messages": [{"role": "user", "content": "hello"}],
    });
    for _ in 0..2 {
        let response = client
            .post(proxy.url("/v1/messages?beta=true&tag=a%2Fb"))
            .header("content-type", "application/json")
            .header("x-api-key", "client-key")
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "test-beta")
            .body(body.to_string())
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.bytes().await?.as_ref(), ANTHROPIC_EVENT.as_bytes());
    }

    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    let request_log = request_log.lock().unwrap();
    assert_eq!(request_log.len(), 2);
    let mut expected_body = body;
    expected_body["model"] = json!("relay/claude-test");
    for request in request_log.iter() {
        assert_eq!(request.uri, "/relay/v1/messages?beta=true&tag=a%2Fb");
        assert_eq!(request.headers["x-api-key"], "configured-anthropic-key");
        assert_eq!(request.headers["anthropic-version"], "2023-06-01");
        assert_eq!(request.headers["anthropic-beta"], "test-beta");
        assert_eq!(request.body, expected_body);
    }
    Ok(())
}

#[tokio::test]
async fn openai_retries_server_error_and_heartbeat_only_stream() -> anyhow::Result<()> {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let primary = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let calls = calls.clone();
            move || async move {
                calls.lock().unwrap().push("primary");
                StatusCode::BAD_GATEWAY
            }
        }),
    ))
    .await;
    let heartbeat = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let calls = calls.clone();
            move || async move {
                calls.lock().unwrap().push("heartbeat");
                sse(": ping\r\n\r\nevent: ping\ndata: {}\n\n")
            }
        }),
    ))
    .await;
    let backup = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let calls = calls.clone();
            move || async move {
                calls.lock().unwrap().push("backup");
                sse(OPENAI_STREAM)
            }
        }),
    ))
    .await;
    let config = Config::from_yaml(&format!(
        r#"
providers:
  - name: primary
    protocol: openai
    base_url: {}
    tier: 1
  - name: heartbeat
    protocol: openai
    base_url: {}
    tier: 2
  - name: backup
    protocol: openai
    base_url: {}
    tier: 3
routes:
  - match_model: 'gpt-*'
    strategy: swrr_with_fallback
    providers: [primary, heartbeat, backup]
"#,
        primary.url(""),
        heartbeat.url(""),
        backup.url("")
    ))?;
    let proxy = serve(proxy::app(config)?).await;
    let response = openai_request(&client(), &proxy).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await?.as_ref(), OPENAI_STREAM.as_bytes());
    assert_eq!(*calls.lock().unwrap(), ["primary", "heartbeat", "backup"]);
    Ok(())
}

#[tokio::test]
async fn first_byte_deadline_includes_headers_and_sse_heartbeats() -> anyhow::Result<()> {
    let primary = serve(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sleep(Duration::from_millis(300)).await;
            let heartbeat =
                stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b": waiting\n\n")) });
            let data = stream::once(async {
                sleep(Duration::from_millis(300)).await;
                Ok::<_, io::Error>(Bytes::from_static(b"data: slow upstream\n\n"))
            });
            sse(Body::from_stream(heartbeat.chain(data)))
        }),
    ))
    .await;
    let backup = serve(Router::new().route(
        "/v1/chat/completions",
        post(|| async { sse(OPENAI_STREAM) }),
    ))
    .await;
    let proxy = openai_proxy(&primary, &backup, "500ms").await?;
    let response = openai_request(&client(), &proxy).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await?.as_ref(), OPENAI_STREAM.as_bytes());
    Ok(())
}

#[tokio::test]
async fn valid_sse_data_commits_stream_even_if_upstream_later_disconnects() -> anyhow::Result<()> {
    let release = Arc::new(Notify::new());
    let primary = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let release = release.clone();
            move || async move {
                let (data_prefix, data_remainder) = OPENAI_EVENT.as_bytes().split_at(3);
                let first = stream::iter([
                    Ok::<_, io::Error>(Bytes::from_static(b": start\r\n\r\n")),
                    Ok(Bytes::from_static(data_prefix)),
                    Ok(Bytes::from_static(data_remainder)),
                ]);
                let disconnect = stream::once(async move {
                    release.notified().await;
                    Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "mock disconnect",
                    ))
                });
                sse(Body::from_stream(first.chain(disconnect)))
            }
        }),
    ))
    .await;
    let backup_calls = Arc::new(AtomicUsize::new(0));
    let backup = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let backup_calls = backup_calls.clone();
            move || async move {
                backup_calls.fetch_add(1, Ordering::SeqCst);
                sse(OPENAI_STREAM)
            }
        }),
    ))
    .await;
    let proxy = openai_proxy(&primary, &backup, "2s").await?;
    let mut response = openai_request(&client(), &proxy).send().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let expected = format!(": start\r\n\r\n{OPENAI_EVENT}");
    let mut received = Vec::new();
    while received.len() < expected.len() {
        received.extend_from_slice(
            &response
                .chunk()
                .await?
                .expect("stream ended before first event"),
        );
    }
    assert_eq!(received, expected.as_bytes());
    release.notify_one();
    assert!(response.chunk().await.is_err());
    assert_eq!(backup_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn openai_preserves_json_and_non_retryable_errors() -> anyhow::Result<()> {
    const REQUEST: &str = "{ \"model\": \"gpt-test\", \"messages\": [], \"stream\": false }";
    const SUCCESS: &str = "{ \"choices\": [], \"usage\": { \"total_tokens\": 7 } }";
    const ERROR: &str = "{\"error\":\"invalid request\"}";
    let primary = serve(Router::new().route(
        "/v1/chat/completions",
        post(|request: Request| async move {
            let (parts, body) = request.into_parts();
            assert_eq!(
                parts.headers["authorization"],
                "Bearer configured-openai-key"
            );
            let body = to_bytes(body, 16 * 1024).await.unwrap();
            let (status, content) = if body.as_ref() == REQUEST.as_bytes() {
                (StatusCode::OK, SUCCESS)
            } else {
                (StatusCode::UNPROCESSABLE_ENTITY, ERROR)
            };
            (
                status,
                [
                    ("content-type", "application/json"),
                    ("x-request-id", "test-id"),
                ],
                content,
            )
        }),
    ))
    .await;
    let backup_calls = Arc::new(AtomicUsize::new(0));
    let backup = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let backup_calls = backup_calls.clone();
            move || async move {
                backup_calls.fetch_add(1, Ordering::SeqCst);
                sse(OPENAI_STREAM)
            }
        }),
    ))
    .await;
    let proxy = openai_proxy(&primary, &backup, "2s").await?;
    let client = client();
    let response = client
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(REQUEST)
        .bearer_auth("client-openai-key")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await?.as_ref(), SUCCESS.as_bytes());

    let response = openai_request(&client, &proxy)
        .bearer_auth("client-openai-key")
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.headers()["x-request-id"], "test-id");
    assert_eq!(response.bytes().await?.as_ref(), ERROR.as_bytes());
    assert_eq!(backup_calls.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn anthropic_messages_bridges_to_openai_on_429_and_direct_stream() -> anyhow::Result<()> {
    use axum::response::IntoResponse;

    let primary_calls = Arc::new(AtomicUsize::new(0));
    let primary = serve(Router::new().route(
        "/v1/messages",
        post({
            let primary_calls = primary_calls.clone();
            move || async move {
                primary_calls.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "60"), ("content-type", "application/json")],
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"busy"}}"#,
                )
            }
        }),
    ))
    .await;

    let captured = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let openai_fallback = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let captured = captured.clone();
            move |request: Request| async move {
                let (parts, body) = request.into_parts();
                assert_eq!(parts.headers["authorization"], "Bearer backup-openai-key");
                assert!(!parts.headers.contains_key("anthropic-version"));
                let bytes = to_bytes(body, 64 * 1024).await.unwrap();
                let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let is_stream = parsed["stream"].as_bool().unwrap_or(false);
                captured.lock().await.push(parsed);
                if is_stream {
                    let payload = concat!(
                        "data: {\"id\":\"chatcmpl-bridge-1\",\"choices\":[{\"delta\":{\"content\":\"Bridged \"}}]}\n\n",
                        "data: {\"id\":\"chatcmpl-bridge-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_42\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: {\"id\":\"chatcmpl-bridge-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":500,\"completion_tokens\":25,\"prompt_cache_hit_tokens\":200}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    sse(payload)
                } else {
                    (
                        StatusCode::OK,
                        [("content-type", "application/json")],
                        serde_json::json!({
                            "id": "chatcmpl-sync-1",
                            "choices": [{
                                "finish_reason": "stop",
                                "message": { "role": "assistant", "content": "Sync OK" }
                            }],
                            "usage": { "prompt_tokens": 120, "completion_tokens": 10 }
                        })
                        .to_string(),
                    )
                        .into_response()
                }
            }
        }),
    ))
    .await;

    let yaml = format!(
        "
providers:
  - name: anthropic-main
    protocol: anthropic
    base_url: '{}'
    api_key: 'main-key'
    tier: 1
  - name: deepseek-fallback
    protocol: openai
    base_url: '{}'
    api_key: 'backup-openai-key'
    tier: 2
    model_map:
      claude-sonnet-4-6: deepseek-v4-pro
    pricing:
      deepseek-v4-pro: {{ input: 1.32, cached_input: 0.044, output: 3.96 }}
routes:
  - match_model: 'claude-*'
    providers: [anthropic-main, deepseek-fallback]
",
        primary.url(""),
        openai_fallback.url("")
    );

    let data = tempfile::tempdir()?;
    let db_path = data.path().join("telemetry.sqlite3");
    let (telemetry, writer) = slim::telemetry::Telemetry::start(&db_path)?;
    let runtime = slim::proxy::Runtime::new(
        Config::from_yaml(&yaml)?,
        data.path().to_owned(),
        Some(telemetry.clone()),
        Some("bridge-session".into()),
    )?;
    let proxy = serve(runtime.app()).await;

    // 1) Streaming Anthropic request hits 429 on Tier 1 and seamlessly bridges to Tier 2 OpenAI SSE.
    let stream_req = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 256,
        "stream": true,
        "system": "Be concise",
        "tools": [{
            "name": "Read",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}
        }],
        "messages": [{"role": "user", "content": "Inspect a.rs"}]
    });
    let resp = client()
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("x-api-key", "client-claude-key")
        .body(stream_req.to_string())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body_text = resp.text().await?;
    assert!(body_text.contains("event: message_start"), "{body_text}");
    assert!(body_text.contains("\"text\":\"Bridged \""), "{body_text}");
    assert!(body_text.contains("\"type\":\"tool_use\""), "{body_text}");
    assert!(
        body_text.contains("\"stop_reason\":\"tool_use\""),
        "{body_text}"
    );
    assert!(body_text.contains("event: message_stop"), "{body_text}");
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);

    // 2) Non-streaming request while Tier 1 is cooling down goes straight to Tier 2 OpenAI JSON.
    let sync_req = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 128,
        "stream": false,
        "messages": [{"role": "user", "content": "Say hi"}]
    });
    let resp = client()
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(sync_req.to_string())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let sync_json: serde_json::Value = serde_json::from_slice(&resp.bytes().await?)?;
    assert_eq!(sync_json["type"], "message");
    assert_eq!(sync_json["model"], "claude-sonnet-4-6");
    assert_eq!(sync_json["content"][0]["text"], "Sync OK");
    assert_eq!(sync_json["stop_reason"], "end_turn");

    // Verify mapped model and stream_options reached OpenAI upstream.
    let sent = captured.lock().await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["model"], "deepseek-v4-pro");
    assert_eq!(sent[0]["stream_options"]["include_usage"], true);

    // Verify SpendTracker recorded real OpenAI cost from bridged requests.
    assert!(telemetry.daily_spend_usd() > 0.0);
    assert!(telemetry.session_spend_usd("bridge-session") > 0.0);

    telemetry.shutdown().await;
    tokio::task::spawn_blocking(move || writer.join().unwrap()).await?;

    // 3) OpenAI-only proxy handles /v1/messages/count_tokens locally without 503.
    let openai_only_yaml = format!(
        "providers: [{{ name: ds, protocol: openai, base_url: '{}', api_key: 'backup-openai-key' }}]",
        openai_fallback.url("")
    );
    let openai_only_proxy = serve(slim::proxy::app(Config::from_yaml(&openai_only_yaml)?)?).await;
    let count_resp = client()
        .post(openai_only_proxy.url("/v1/messages/count_tokens"))
        .header("content-type", "application/json")
        .body(sync_req.to_string())
        .send()
        .await?;
    assert_eq!(count_resp.status(), StatusCode::OK);
    let count_json: serde_json::Value = serde_json::from_slice(&count_resp.bytes().await?)?;
    assert!(count_json["input_tokens"].as_u64().unwrap() > 0);
    Ok(())
}

#[tokio::test]
async fn budget_guardrails_support_warn_fallback_tier_and_block() -> anyhow::Result<()> {
    let tier1_calls = Arc::new(AtomicUsize::new(0));
    let tier2_calls = Arc::new(AtomicUsize::new(0));

    let tier1 = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let tier1_calls = tier1_calls.clone();
            move || async move {
                tier1_calls.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    serde_json::json!({
                        "id": "chatcmpl-t1",
                        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "from-tier1"}}],
                        "usage": {"prompt_tokens": 100_000, "completion_tokens": 10_000}
                    })
                    .to_string(),
                )
            }
        }),
    ))
    .await;

    let tier2 = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let tier2_calls = tier2_calls.clone();
            move || async move {
                tier2_calls.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    serde_json::json!({
                        "id": "chatcmpl-t2",
                        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "from-tier2"}}],
                        "usage": {"prompt_tokens": 1000, "completion_tokens": 100}
                    })
                    .to_string(),
                )
            }
        }),
    ))
    .await;

    let make_config = |budget_yaml: &str| -> anyhow::Result<Config> {
        Ok(Config::from_yaml(&format!(
            "
providers:
  - name: main
    protocol: openai
    base_url: '{}'
    tier: 1
    pricing:
      gpt-test: {{ input: 10.0, cached_input: 1.0, output: 20.0 }}
  - name: cheap
    protocol: openai
    base_url: '{}'
    tier: 2
    pricing:
      gpt-test: {{ input: 0.2, cached_input: 0.02, output: 0.5 }}
budget:
  {budget_yaml}
",
            tier1.url(""),
            tier2.url("")
        ))?)
    };

    // 1) fallback_tier: first call spends $1.20 on tier 1 (> $0.50 daily limit), second call routes to tier 2!
    let data = tempfile::tempdir()?;
    let (telemetry, writer) =
        slim::telemetry::Telemetry::start(&data.path().join("telemetry.sqlite3"))?;
    let runtime = slim::proxy::Runtime::new(
        make_config("daily_usd: 0.50\n  action: fallback_tier\n  fallback_min_tier: 2")?,
        data.path().to_owned(),
        Some(telemetry.clone()),
        None,
    )?;
    let proxy = serve(runtime.app()).await;
    let payload =
        serde_json::json!({"model": "gpt-test", "stream": false, "messages": []}).to_string();

    let r1 = client()
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-session-id", "s1")
        .body(payload.clone())
        .send()
        .await?;
    assert_eq!(r1.status(), StatusCode::OK);
    assert!(r1.text().await?.contains("from-tier1"));
    assert_eq!(tier1_calls.load(Ordering::SeqCst), 1);

    let r2 = client()
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-session-id", "s1")
        .body(payload.clone())
        .send()
        .await?;
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(r2.headers()["x-slim-budget-action"], "fallback_tier");
    assert!(r2.text().await?.contains("from-tier2"));
    assert_eq!(tier2_calls.load(Ordering::SeqCst), 1);

    // 2) Hot-reload to action: block with session_usd: 0.50 -> session s1 is blocked (429), session s2 passes!
    runtime.reload(make_config("session_usd: 0.50\n  action: block")?);
    let blocked = client()
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-session-id", "s1")
        .body(payload.clone())
        .send()
        .await?;
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(blocked.headers()["x-slim-budget-action"], "block");
    assert_eq!(tier1_calls.load(Ordering::SeqCst), 1);

    let other_session = client()
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-session-id", "s2")
        .body(payload.clone())
        .send()
        .await?;
    assert_eq!(other_session.status(), StatusCode::OK);
    assert_eq!(tier1_calls.load(Ordering::SeqCst), 2);

    // 3) Hot-reload to action: warn -> session s1 proceeds with warning header!
    runtime.reload(make_config("session_usd: 0.50\n  action: warn")?);
    let warned = client()
        .post(proxy.url("/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-session-id", "s1")
        .body(payload)
        .send()
        .await?;
    assert_eq!(warned.status(), StatusCode::OK);
    assert_eq!(warned.headers()["x-slim-budget-action"], "warn");
    assert!(warned.headers().contains_key("x-slim-budget-status"));

    telemetry.shutdown().await;
    tokio::task::spawn_blocking(move || writer.join().unwrap()).await?;
    Ok(())
}

#[tokio::test]
async fn gemini_native_endpoints_failover_compress_strip_query_key_and_record_usage_and_blobs()
-> anyhow::Result<()> {
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let primary = serve(Router::new().route(
        "/v1beta/models/{model_action}",
        post({
            let primary_calls = primary_calls.clone();
            move || async move {
                primary_calls.fetch_add(1, Ordering::SeqCst);
                (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")])
            }
        }),
    ))
    .await;

    let observed = Arc::new(Mutex::new(Vec::<ObservedRequest>::new()));
    let backup = serve(
        Router::new()
            .route(
                "/v1beta/models",
                axum::routing::get(|uri: Uri, headers: HeaderMap| async move {
                    axum::Json(json!({
                        "models": [{"name": "models/gemini-2.5-pro"}],
                        "query": uri.query(),
                        "goog_key": headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
                    }))
                }),
            )
            .route(
                "/v1beta/models/{model_action}",
                post({
                    let observed = observed.clone();
                    move |request: Request| async move {
                        let (parts, body) = request.into_parts();
                        let bytes = to_bytes(body, 64 * 1024).await.unwrap();
                        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
                        let uri_str = parts.uri.to_string();
                        observed.lock().unwrap().push(ObservedRequest {
                            uri: uri_str.clone(),
                            headers: parts.headers,
                            body: parsed,
                        });
                        if uri_str.contains(":countTokens") {
                            Response::builder()
                                .header("content-type", "application/json")
                                .body(Body::from(r#"{"totalTokens":321}"#))
                                .unwrap()
                        } else {
                            let stream_body = concat!(
                                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hello \"}]}}],\"modelVersion\":\"gemini-2.5-flash\"}\r\n\r\n",
                                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Gemini\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1200,\"cachedContentTokenCount\":800,\"candidatesTokenCount\":150,\"thoughtsTokenCount\":40},\"modelVersion\":\"gemini-2.5-flash\"}\r\n\r\n"
                            );
                            sse(stream_body)
                        }
                    }
                }),
            ),
    )
    .await;

    let yaml = format!(
        "
compression:
  enabled: true
  structured_min_chars: 200
  min_chars: 256
  save_overflow_blobs: true
  rules: [head_tail_truncate]
providers:
  - name: gemini-primary
    protocol: gemini
    base_url: '{}'
    api_key: primary-gemini-key
    tier: 1
  - name: gemini-backup
    protocol: gemini
    base_url: '{}'
    api_key: backup-gemini-key
    tier: 2
    model_map:
      gemini-2.5-pro: gemini-2.5-flash
    pricing:
      gemini-2.5-flash: {{ input: 0.30, cached_input: 0.075, output: 2.50 }}
routes:
  - match_model: 'gemini-*'
    providers: [gemini-primary, gemini-backup]
",
        primary.url(""),
        backup.url("")
    );

    let data = tempfile::tempdir()?;
    let db_path = data.path().join("telemetry.sqlite3");
    let (telemetry, writer) = slim::telemetry::Telemetry::start(&db_path)?;
    let runtime = slim::proxy::Runtime::new(
        Config::from_yaml(&yaml)?,
        data.path().to_owned(),
        Some(telemetry.clone()),
        Some("gemini-sess".into()),
    )?;
    let proxy = serve(runtime.app()).await;
    let client = client();

    let huge = format!("start\n{}end\n", "noisy gemini tool output\n".repeat(80));
    let payload = json!({
        "contents": [
            {
                "role": "model",
                "parts": [{
                    "functionCall": { "name": "run_shell_command", "args": { "command": "cargo test" } }
                }]
            },
            {
                "role": "user",
                "parts": [{
                    "functionResponse": { "name": "run_shell_command", "response": { "output": huge } }
                }]
            }
        ]
    });

    // 1) Stream request fails over from 429 primary to backup, maps model, strips ?key=, compresses output.
    let resp =
        client
            .post(proxy.url(
                "/v1beta/models/gemini-2.5-pro:streamGenerateContent?key=client-secret&alt=sse",
            ))
            .header("content-type", "application/json")
            .body(payload.to_string())
            .send()
            .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let sse_text = resp.text().await?;
    assert!(sse_text.contains("\"finishReason\":\"STOP\""), "{sse_text}");
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);

    // 2) countTokens forwards cleanly without counting as inference.
    let count = client
        .post(proxy.url("/v1beta/models/gemini-2.5-pro:countTokens"))
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await?;
    assert_eq!(count.status(), StatusCode::OK);
    let count_json: Value = serde_json::from_slice(&count.bytes().await?)?;
    assert_eq!(count_json["totalTokens"], 321);

    // 3) GET /v1beta/models lists models from Gemini upstream.
    let models = client
        .get(proxy.url("/v1beta/models?key=client-secret&pageSize=5"))
        .send()
        .await?;
    assert_eq!(models.status(), StatusCode::OK);
    let models_json: Value = serde_json::from_slice(&models.bytes().await?)?;
    assert_eq!(models_json["goog_key"], "backup-gemini-key");
    assert_eq!(models_json["query"], "pageSize=5");

    // 4) Unsupported Gemini action returns 404.
    let unknown = client
        .post(proxy.url("/v1beta/models/gemini-2.5-pro:embedContent"))
        .body("{}")
        .send()
        .await?;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    {
        let log = observed.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(
            log[0].uri,
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );
        assert_eq!(log[0].headers["x-goog-api-key"], "backup-gemini-key");
        let sent_output =
            log[0].body["contents"][1]["parts"][0]["functionResponse"]["response"]["output"]
                .as_str()
                .unwrap();
        assert!(sent_output.len() < huge.len(), "{sent_output}");
        assert!(sent_output.contains("Slim omitted"), "{sent_output}");
        assert_eq!(log[1].uri, "/v1beta/models/gemini-2.5-flash:countTokens");
    }

    telemetry.shutdown().await;
    tokio::task::spawn_blocking(move || writer.join().unwrap()).await?;

    let db = rusqlite::Connection::open(db_path)?;
    let (protocol, model, input_tokens, output_tokens, cache_read, cost, blobs): (
        String,
        String,
        i64,
        i64,
        i64,
        Option<f64>,
        Option<String>,
    ) = db.query_row(
        "SELECT protocol, model, input_tokens, output_tokens, cache_read_input_tokens, cost_usd, blob_paths
         FROM requests WHERE failed = 0",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    assert_eq!(protocol, "gemini");
    assert_eq!(model, "gemini-2.5-flash");
    assert_eq!((input_tokens, output_tokens, cache_read), (1200, 190, 800));
    assert!(cost.unwrap() > 0.0);
    let parsed_blobs: Vec<String> = serde_json::from_str(&blobs.unwrap())?;
    assert_eq!(parsed_blobs.len(), 1);
    assert!(std::path::Path::new(&parsed_blobs[0]).is_file());
    Ok(())
}

#[tokio::test]
async fn provider_extra_headers_and_bridged_reasoning_passthrough() -> anyhow::Result<()> {
    let observed_headers = Arc::new(Mutex::new(HeaderMap::new()));
    let observed_body = Arc::new(Mutex::new(Value::Null));
    let upstream = serve(Router::new().route(
        "/v1/chat/completions",
        post({
            let observed_headers = observed_headers.clone();
            let observed_body = observed_body.clone();
            move |request: Request| async move {
                let (parts, body) = request.into_parts();
                *observed_headers.lock().unwrap() = parts.headers;
                let bytes = to_bytes(body, 64 * 1024).await.unwrap();
                *observed_body.lock().unwrap() = serde_json::from_slice(&bytes).unwrap();
                sse(concat!(
                    "data: {\"id\":\"or-99\",\"choices\":[{\"delta\":{\"reasoning\":\"Inspecting code...\"}}]}\n\n",
                    "data: {\"id\":\"or-99\",\"choices\":[{\"delta\":{\"content\":\"Ready.\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"id\":\"or-99\",\"choices\":[],\"usage\":{\"prompt_tokens\":80,\"completion_tokens\":20}}\n\n",
                    "data: [DONE]\n\n"
                ))
            }
        }),
    ))
    .await;

    let yaml = format!(
        "
providers:
  - name: openrouter
    protocol: openai
    base_url: '{}'
    api_key: 'or-api-key'
    extra_headers:
      HTTP-Referer: 'https://slim.dev'
      X-Title: 'Slim Proxy'
      X-Tenant-Id: 'team-alpha'
    model_map:
      claude-sonnet-4-6: deepseek/deepseek-r1
routes:
  - match_model: 'claude-*'
    providers: [openrouter]
",
        upstream.url("")
    );

    let data = tempfile::tempdir()?;
    let runtime = slim::proxy::Runtime::new(
        Config::from_yaml(&yaml)?,
        data.path().to_owned(),
        None,
        None,
    )?;
    let proxy = serve(runtime.app()).await;

    let req = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 512,
        "stream": true,
        "thinking": { "type": "enabled", "budget_tokens": 6000 },
        "messages": [
            { "role": "user", "content": "Hello" },
            { "role": "assistant", "content": [
                { "type": "thinking", "thinking": "Prior thought" },
                { "type": "text", "text": "Hi" }
            ]},
            { "role": "user", "content": "Continue" }
        ]
    });
    let resp = client()
        .post(proxy.url("/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("x-api-key", "client-key")
        .body(req.to_string())
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    let body_text = resp.text().await?;
    assert!(body_text.contains("\"type\":\"thinking\""), "{body_text}");
    assert!(
        body_text.contains("\"thinking\":\"Inspecting code...\""),
        "{body_text}"
    );
    assert!(body_text.contains("\"text\":\"Ready.\""), "{body_text}");

    let headers = observed_headers.lock().unwrap().clone();
    assert_eq!(headers["authorization"], "Bearer or-api-key");
    assert_eq!(headers["http-referer"], "https://slim.dev");
    assert_eq!(headers["x-title"], "Slim Proxy");
    assert_eq!(headers["x-tenant-id"], "team-alpha");

    let sent = observed_body.lock().unwrap().clone();
    assert_eq!(sent["model"], "deepseek/deepseek-r1");
    assert_eq!(sent["reasoning_effort"], "medium");
    assert_eq!(sent["messages"][1]["reasoning_content"], "Prior thought");
    Ok(())
}
