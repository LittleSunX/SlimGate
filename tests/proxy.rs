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
use slimgate::{config::Config, proxy};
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
        slimgate::proxy::Runtime::new(config.clone(), directory.path().to_owned(), None, None)?;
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
