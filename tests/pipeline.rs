use std::{
    fs, io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use axum::{
    Router,
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::post,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use slim::{config::Config, proxy::Runtime, telemetry::Telemetry};
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle, time};

const SESSION_ID: &str = "pipeline-session";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

#[tokio::test]
async fn streaming_outcomes_and_custom_prices_reach_sqlite() -> anyhow::Result<()> {
    use futures_util::{StreamExt, stream};
    let upstream = Server::start(Router::new().route("/v1/chat/completions", post(|body: Bytes| async move {
        let req: Value = serde_json::from_slice(&body).unwrap();
        let initial = stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b"data: {}\n\n")) });
        let tail = match req["model"].as_str().unwrap() {
            "cancel" => stream::pending().boxed(),
            "error" => stream::iter([Ok(Bytes::from_static(b"event: error\ndata: {}\n\n"))]).boxed(),
            "partial" => stream::empty().boxed(),
            _ => stream::iter([Ok(Bytes::from_static(b"data: {\"usage\":{\"prompt_tokens\":100,\"prompt_cache_hit_tokens\":80,\"completion_tokens\":10}}\n\ndata: [DONE]\n\n"))]).boxed(),
        };
        Response::builder().header(header::CONTENT_TYPE,"text/event-stream")
            .body(Body::from_stream(initial.chain(tail))).unwrap()
    }))).await?;
    let config = Config::from_yaml(&format!(
        "providers: [{{name: test, protocol: openai, base_url: 'http://{}', pricing: {{done: {{input: 1, cached_input: 0.1, output: 2}}}}}}]",
        upstream.address
    ))?;
    let directory = tempfile::tempdir()?;
    let db = directory.path().join("telemetry.sqlite3");
    let (telemetry, writer) = Telemetry::start(&db)?;
    let proxy = Server::start(
        Runtime::new(
            config,
            directory.path().into(),
            Some(telemetry.clone()),
            None,
        )?
        .app(),
    )
    .await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    for model in ["done", "error", "partial", "cancel"] {
        let mut response = client
            .post(format!("http://{}/v1/chat/completions", proxy.address))
            .body(json!({"model":model,"stream":true}).to_string())
            .send()
            .await?
            .error_for_status()?;
        if model == "cancel" {
            assert!(response.chunk().await?.is_some());
        } else {
            response.bytes().await?;
        }
    }
    drop(client);
    proxy.stop().await?;
    telemetry.shutdown().await;
    writer.join().unwrap();
    let db = Connection::open(db)?;
    let mut query =
        db.prepare("SELECT model, failed, cancelled, cost_usd FROM requests ORDER BY model")?;
    let rows = query
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, Option<f64>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0], ("cancel".into(), false, true, None));
    assert_eq!(
        rows[1],
        ("done".into(), false, false, Some(48.0 / 1_000_000.0))
    );
    assert_eq!(rows[2], ("error".into(), true, false, None));
    assert_eq!(rows[3], ("partial".into(), true, false, None));
    Ok(())
}
const DELTA: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n";
const COMPLETE: &str = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5.4\",\"usage\":{\"input_tokens\":2000,\"input_tokens_details\":{\"cached_tokens\":1500},\"output_tokens\":45}}}\n\n";

#[tokio::test]
async fn count_tokens_compresses_the_same_request_without_counting_as_inference()
-> anyhow::Result<()> {
    let captures = Arc::new(Mutex::new(Vec::new()));
    let handler = {
        let captures = captures.clone();
        move |uri: axum::extract::OriginalUri, body: Bytes| {
            let captures = captures.clone();
            async move {
                captures.lock().unwrap().push(body);
                if uri.path().ends_with("count_tokens") {
                    axum::Json(json!({"input_tokens": 80}))
                } else {
                    axum::Json(json!({"usage":{"input_tokens":80,"output_tokens":3}}))
                }
            }
        }
    };
    let upstream = Server::start(
        Router::new()
            .route("/v1/messages/count_tokens", post(handler.clone()))
            .route("/v1/messages", post(handler)),
    )
    .await?;
    let config = Config::from_yaml(&format!(
        "providers: [{{name: main, protocol: anthropic, base_url: 'http://{}'}}]\ncompression: {{min_chars: 200, rules: [head_tail_truncate]}}",
        upstream.address
    ))?;
    let data = tempfile::tempdir()?;
    let db = data.path().join("telemetry.sqlite3");
    let (telemetry, writer) = Telemetry::start(&db)?;
    let runtime = Runtime::new(
        config,
        data.path().to_owned(),
        Some(telemetry.clone()),
        None,
    )?;
    let proxy = Server::start(runtime.app()).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;
    let body = json!({"model":"claude-sonnet-4-6","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"tool","content":"large and useful developer results\n".repeat(100)}]}]}).to_string();
    for path in ["/v1/messages/count_tokens", "/v1/messages"] {
        client
            .post(format!("http://{}{path}", proxy.address))
            .body(body.clone())
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
    }
    proxy.stop().await?;
    telemetry.shutdown().await;
    writer.join().unwrap();
    {
        let captures = captures.lock().unwrap();
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0], captures[1]);
        assert!(captures[0].len() < body.len());
    }
    let database = Connection::open(db)?;
    let (requests, tokens): (i64, i64) = database.query_row(
        "SELECT COUNT(*), SUM(estimated_tokens_saved) FROM requests",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(requests, 1);
    assert!(tokens > 0);
    upstream.stop().await?;
    Ok(())
}

struct Server {
    address: SocketAddr,
    stop: oneshot::Sender<()>,
    task: JoinHandle<io::Result<()>>,
}

impl Server {
    async fn start(router: Router) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
        });
        Ok(Self {
            address,
            stop,
            task,
        })
    }

    async fn stop(self) -> anyhow::Result<()> {
        let _ = self.stop.send(());
        time::timeout(SHUTDOWN_TIMEOUT, self.task)
            .await
            .context("timed out waiting for test HTTP server to stop")???;
        Ok(())
    }
}

#[tokio::test]
async fn responses_replay_compressed_history_and_record_session_usage_across_reload()
-> anyhow::Result<()> {
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let primary = Server::start(Router::new().route(
        "/v1/responses",
        post({
            let calls = primary_calls.clone();
            move || async move {
                calls.fetch_add(1, Ordering::Relaxed);
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, "300")],
                )
            }
        }),
    ))
    .await?;
    let received = Arc::new(Mutex::new(Vec::new()));
    let backup = Server::start(Router::new().route(
        "/v1/responses",
        post({
            let received = received.clone();
            move |headers: HeaderMap, body: Bytes| async move {
                received
                    .lock()
                    .unwrap()
                    .push((body, headers.contains_key("x-session-id")));
                let stream = futures_util::stream::iter([
                    Ok::<_, io::Error>(Bytes::from_static(DELTA.as_bytes())),
                    Ok(Bytes::from_static(COMPLETE.as_bytes())),
                ]);
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap()
            }
        }),
    ))
    .await?;

    let mut config = Config::from_yaml(&format!(
        r#"
compression:
  enabled: true
  min_chars: 256
  save_overflow_blobs: true
  rules: [head_tail_truncate]
providers:
  - name: primary
    protocol: openai
    base_url: http://{}
  - name: backup
    protocol: openai
    base_url: http://{}/v1
    tier: 2
"#,
        primary.address, backup.address
    ))?;
    let directory = tempfile::tempdir()?;
    let database_path = directory.path().join("telemetry.sqlite3");
    let (telemetry, writer) = Telemetry::start(&database_path)?;
    let runtime = Runtime::new(
        config.clone(),
        directory.path().to_path_buf(),
        Some(telemetry),
        None,
    )?;
    let proxy = Server::start(runtime.app()).await?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()?;

    let original = format!(
        "original head\n{}original tail\n",
        "large console output\n".repeat(300)
    );
    let initial_request = json!({
        "model": "gpt-5.4",
        "stream": true,
        "input": [
            {"type": "message", "role": "user", "content": "inspect the tool output"},
            {"type": "function_call_output", "call_id": "call_1", "output": original}
        ]
    });
    let request_body = initial_request.to_string();
    let expected_stream = format!("{DELTA}{COMPLETE}");
    for index in 0..3 {
        if index == 2 {
            config.compression.enabled = false;
            runtime.reload(config.clone());
        }
        let response = client
            .post(format!("http://{}/v1/responses", proxy.address))
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-session-id", SESSION_ID)
            .body(request_body.clone())
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        assert_eq!(response.bytes().await?.as_ref(), expected_stream.as_bytes());
    }

    assert_eq!(
        primary_calls.load(Ordering::Relaxed),
        1,
        "reload must preserve cooldown"
    );
    let compressed_bytes = {
        let seen = received.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|(_, exposed_session)| !*exposed_session));
        assert_eq!(
            seen[0].0, seen[1].0,
            "historical tool results must remain byte-stable"
        );
        assert_eq!(
            seen[2].0.as_ref(),
            request_body.as_bytes(),
            "reload must apply the new setting"
        );
        let compressed: Value = serde_json::from_slice(&seen[0].0)?;
        assert_eq!(compressed["input"][0], initial_request["input"][0]);
        assert_eq!(
            compressed["input"][1]["call_id"],
            initial_request["input"][1]["call_id"]
        );
        let output = compressed["input"][1]["output"].as_str().unwrap();
        assert!(output.starts_with("original head") && output.ends_with("original tail\n"));
        assert!(output.contains("Slim omitted"));
        assert!(output.len() < original.len());

        let blobs =
            fs::read_dir(directory.path().join("blobs"))?.collect::<io::Result<Vec<_>>>()?;
        assert_eq!(blobs.len(), 1);
        assert!(output.contains(&blobs[0].path().display().to_string()));
        assert_eq!(fs::read_to_string(blobs[0].path())?, original);
        output.len() as i64
    };

    drop(client);
    proxy.stop().await?;
    drop(runtime);
    time::timeout(SHUTDOWN_TIMEOUT, async {
        while !writer.is_finished() {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("timed out waiting for telemetry writer thread to exit")?;
    writer
        .join()
        .expect("telemetry writer should flush and stop");
    primary.stop().await?;
    backup.stop().await?;

    let database = Connection::open(database_path)?;
    let mut query = database.prepare(
        "SELECT provider, session_id, status, failed, provider_health,
                bytes_before, bytes_after, estimated_tokens_saved, input_tokens, output_tokens,
                cache_read_input_tokens, cost_usd, blob_paths
         FROM requests ORDER BY id",
    )?;
    let mut rows = query.query([])?;
    let first = rows
        .next()?
        .expect("the rate-limited attempt should be recorded");
    assert_eq!(first.get::<_, String>(0)?, "primary");
    assert_eq!(first.get::<_, String>(1)?, SESSION_ID);
    assert_eq!(first.get::<_, u16>(2)?, 429);
    assert!(first.get::<_, bool>(3)?);
    assert_eq!(first.get::<_, String>(4)?, "cooldown");
    assert_eq!(first.get::<_, Option<i64>>(5)?, None);
    assert_eq!(first.get::<_, Option<i64>>(8)?, None);

    for index in 0..3 {
        let success = rows
            .next()?
            .expect("the successful attempt should be recorded");
        assert_eq!(success.get::<_, String>(0)?, "backup");
        assert_eq!(success.get::<_, String>(1)?, SESSION_ID);
        assert_eq!(success.get::<_, u16>(2)?, 200);
        assert!(!success.get::<_, bool>(3)?);
        if index < 2 {
            assert_eq!(success.get::<_, i64>(5)?, original.len() as i64);
            assert_eq!(success.get::<_, i64>(6)?, compressed_bytes);
            assert!(success.get::<_, i64>(7)? > 0);
            let recorded_blobs = success.get::<_, Option<String>>(12)?.unwrap();
            let paths: Vec<String> = serde_json::from_str(&recorded_blobs)?;
            assert_eq!(paths.len(), 1);
            assert!(std::path::Path::new(&paths[0]).is_file());
        } else {
            assert_eq!(success.get::<_, Option<i64>>(5)?, None);
            assert_eq!(success.get::<_, Option<i64>>(7)?, None);
            assert_eq!(success.get::<_, Option<String>>(12)?, None);
        }
        assert_eq!(success.get::<_, i64>(8)?, 2000);
        assert_eq!(success.get::<_, i64>(9)?, 45);
        assert_eq!(success.get::<_, i64>(10)?, 1500);
        assert_eq!(
            success.get::<_, Option<f64>>(11)?,
            None,
            "a local relay has no known price"
        );
    }
    assert!(rows.next()?.is_none());
    Ok(())
}
