use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use arc_swap::ArcSwap;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, OriginalUri, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::json;
use tokio::{sync::Semaphore, time::timeout};

use crate::{
    compress::{CompressionStats, Compressor},
    config::{Config, Protocol, Provider},
    protocol::{Endpoint, FirstEvent, RequestBody, SseProbe},
    router::{Outcome, Router as ProviderRouter},
    telemetry::{ProviderHealth, RequestMetrics, Telemetry, UsageObserver},
};

const REQUEST_BODY_LIMIT: usize = 64 * 1024 * 1024;
const SSE_PREFETCH_LIMIT: usize = 1024 * 1024;
const LARGE_JSON: usize = 64 * 1024;

pub struct Runtime {
    client: reqwest::Client,
    current: ArcSwap<Snapshot>,
    compressor: Arc<Compressor>,
    json_workers: Arc<Semaphore>,
    telemetry: Option<Telemetry>,
    default_session: Option<String>,
}

struct Snapshot {
    config: Config,
    router: Arc<ProviderRouter>,
}

impl Runtime {
    pub fn new(
        config: Config,
        data_dir: PathBuf,
        telemetry: Option<Telemetry>,
        default_session: Option<String>,
    ) -> anyhow::Result<Arc<Self>> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()?;
        let router = Arc::new(ProviderRouter::new(&config));
        Ok(Arc::new(Self {
            client,
            current: ArcSwap::from_pointee(Snapshot { config, router }),
            compressor: Arc::new(Compressor::new(data_dir)),
            json_workers: Arc::new(Semaphore::new(4)),
            telemetry,
            default_session,
        }))
    }

    pub fn reload(&self, config: Config) {
        let previous = self.current.load();
        let router = if config.providers == previous.config.providers
            && config.routes == previous.config.routes
        {
            previous.router.clone()
        } else {
            Arc::new(ProviderRouter::new(&config))
        };
        self.current.store(Arc::new(Snapshot { config, router }));
    }

    pub fn app(self: &Arc<Self>) -> Router {
        let mut app = Router::new();
        for endpoint in Endpoint::ALL {
            let handler =
                move |state, uri, headers, bytes| forward(state, uri, headers, bytes, endpoint);
            let route = if endpoint.is_model_listing() {
                get(handler)
            } else {
                post(handler)
            };
            app = app.route(endpoint.path(), route);
        }
        app.layer(DefaultBodyLimit::max(REQUEST_BODY_LIMIT))
            .with_state(self.clone())
    }

    pub fn provider_health(&self) -> Vec<ProviderHealth> {
        self.current
            .load()
            .router
            .health_snapshot()
            .into_iter()
            .map(|(provider, state)| ProviderHealth { provider, state })
            .collect()
    }

    pub fn maintain_storage(&self) {
        let storage = self.current.load().config.storage.clone();
        self.compressor.maintain_storage(&storage);
    }

    async fn blocking_json<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, BodyError> {
        let permit = self
            .json_workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BodyError::Prepare)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "Request body worker ended unexpectedly");
            BodyError::Prepare
        })
    }
}

pub fn app(config: Config) -> anyhow::Result<Router> {
    Ok(Runtime::new(config, Config::default_dir()?, None, None)?.app())
}

struct GatewayBody {
    parsed: Option<RequestBody>,
    model: String,
    baseline: Bytes,
    compression: Option<(usize, usize)>,
    large: bool,
}

enum BodyError {
    Json,
    Model,
    Prepare,
}

impl BodyError {
    fn response(self, protocol: Protocol) -> Response {
        match self {
            Self::Json => protocol_error(
                protocol,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "The request body must be valid JSON",
            ),
            Self::Model => protocol_error(
                protocol,
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "The request must provide a non-empty model string",
            ),
            Self::Prepare => invalid_serialization(protocol),
        }
    }
}

impl GatewayBody {
    async fn prepare(
        runtime: &Runtime,
        snapshot: Arc<Snapshot>,
        bytes: Bytes,
        protocol: Protocol,
    ) -> Result<Self, BodyError> {
        let large = bytes.len() >= LARGE_JSON;
        let compress = snapshot.config.compression.enabled
            && bytes.len() > snapshot.config.compression.min_chars;
        let compressor = runtime.compressor.clone();
        let work = move || {
            let mut body = RequestBody::parse(&bytes).map_err(|_| BodyError::Json)?;
            let model = body.model().ok_or(BodyError::Model)?.to_owned();
            let stats = if compress {
                compressor.compress_with_storage(
                    body.value_mut(),
                    protocol,
                    &snapshot.config.compression,
                    &snapshot.config.storage,
                )
            } else {
                CompressionStats::default()
            };
            let baseline = if stats.changed_blocks == 0 {
                bytes
            } else {
                Bytes::from(body.serialize().map_err(|_| BodyError::Prepare)?)
            };
            let compression = (stats.original_bytes != 0).then(|| {
                (
                    usize::try_from(stats.original_bytes).unwrap_or(usize::MAX),
                    usize::try_from(stats.compressed_bytes).unwrap_or(usize::MAX),
                )
            });
            Ok(Self {
                parsed: Some(body),
                model,
                baseline,
                compression,
                large,
            })
        };
        if large || compress {
            runtime.blocking_json(work).await?
        } else {
            work()
        }
    }

    async fn for_model(&mut self, runtime: &Runtime, name: &str) -> Result<Bytes, BodyError> {
        if name == self.model {
            return Ok(self.baseline.clone());
        }
        let mut body = self.parsed.take().ok_or(BodyError::Prepare)?;
        let name = name.to_owned();
        let work = move || {
            let result = body
                .with_model(&name)
                .map(Bytes::from)
                .map_err(|_| BodyError::Prepare);
            (body, result)
        };
        let (body, result) = if self.large {
            runtime.blocking_json(work).await?
        } else {
            work()
        };
        self.parsed = Some(body);
        result
    }
}

async fn forward(
    State(runtime): State<Arc<Runtime>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
    endpoint: Endpoint,
) -> Response {
    let protocol = endpoint.protocol();
    let snapshot = runtime.current.load_full();
    let mut body = if endpoint.is_model_listing() {
        None
    } else {
        match GatewayBody::prepare(&runtime, snapshot.clone(), bytes, protocol).await {
            Ok(body) => Some(body),
            Err(error) => return error.response(protocol),
        }
    };
    let compression = body.as_ref().and_then(|body| body.compression);
    let session_id = headers
        .get("x-session-id")
        .and_then(|id| id.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .map(str::to_owned)
        .or_else(|| runtime.default_session.clone());
    let telemetry = runtime
        .telemetry
        .as_ref()
        .filter(|_| endpoint.records_usage());
    let mut attempted = HashSet::new();
    let mut last_failure: Option<(Failure, Option<RequestMetrics>)> = None;
    while let Some(attempt) = match &body {
        Some(body) => snapshot.router.select(protocol, &body.model, &attempted),
        None => snapshot.router.select_listing(&attempted),
    } {
        if let Some((_, Some(metrics))) = last_failure.take()
            && let Some(telemetry) = telemetry
        {
            telemetry.record(metrics);
        }
        let provider = attempt.provider();
        let name = provider.name.clone();
        let upstream_model = body
            .as_ref()
            .map(|body| {
                provider
                    .model_map
                    .get(&body.model)
                    .unwrap_or(&body.model)
                    .clone()
            })
            .unwrap_or_default();
        let method = if endpoint.is_model_listing() {
            Method::GET
        } else {
            Method::POST
        };
        let mut request = runtime
            .client
            .request(method, upstream_url(provider, endpoint, &uri))
            .headers(upstream_headers(&headers, provider));
        if let Some(body) = &mut body {
            match body.for_model(&runtime, &upstream_model).await {
                Ok(bytes) => request = request.body(bytes),
                Err(error) => return error.response(protocol),
            }
        }
        let mut metrics = telemetry.map(|_| RequestMetrics {
            provider: name.clone(),
            protocol,
            model: upstream_model,
            status: None,
            failed: true,
            latency: Duration::ZERO,
            compression: None,
            usage: None,
            provider_health: None,
            session_id: session_id.clone(),
            official_provider: provider.base_url.scheme() == "https"
                && provider.base_url.host_str()
                    == Some(match protocol {
                        Protocol::Anthropic => "api.anthropic.com",
                        Protocol::OpenAi => "api.openai.com",
                    }),
        });
        let started = Instant::now();
        let result = timeout(
            snapshot.config.server.first_byte_timeout,
            prepare(request, protocol),
        )
        .await;
        if let Some(metrics) = &mut metrics {
            metrics.latency = started.elapsed();
        }
        let (outcome, failure) = match result {
            Ok(Ok(prepared)) => {
                let status = prepared.response.status();
                let health = attempt.finish(Outcome::Success);
                let observation = telemetry.zip(metrics).map(|(telemetry, mut metrics)| {
                    metrics.status = Some(status.as_u16());
                    metrics.failed = !status.is_success() || prepared.event_error;
                    metrics.provider_health = Some(health.into());
                    metrics.compression = compression;
                    let observer =
                        (!metrics.failed).then(|| UsageObserver::new(protocol, prepared.is_sse()));
                    ResponseObservation {
                        telemetry: telemetry.clone(),
                        metrics: Some(metrics),
                        observer,
                    }
                });
                return prepared.into_response(observation);
            }
            Ok(Err(Failure::Status(response))) => {
                let status = response.status();
                if let Some(metrics) = &mut metrics {
                    metrics.status = Some(status.as_u16());
                }
                let outcome = if status == StatusCode::TOO_MANY_REQUESTS {
                    Outcome::RateLimited(retry_after(response.headers()))
                } else {
                    Outcome::GatewayFailure
                };
                tracing::warn!(provider = %name, %status, "Upstream returned a retryable status");
                (outcome, Failure::Status(response))
            }
            Ok(Err(Failure::Sse(response, rate_limited))) => {
                let status = if rate_limited {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                };
                if let Some(metrics) = &mut metrics {
                    metrics.status = Some(status.as_u16());
                }
                let outcome = if rate_limited {
                    Outcome::RateLimited(retry_after(response.response.headers()))
                } else {
                    Outcome::GatewayFailure
                };
                tracing::warn!(provider = %name, %status, "Upstream returned a retryable first SSE event");
                (outcome, Failure::Sse(response, rate_limited))
            }
            Ok(Err(failure)) => {
                tracing::warn!(provider = %name, "Upstream connection or first response event failed");
                (Outcome::GatewayFailure, failure)
            }
            Err(_) => {
                tracing::warn!(provider = %name, "Upstream first response timed out");
                (Outcome::GatewayFailure, Failure::Timeout)
            }
        };
        let health = attempt.finish(outcome);
        if let Some(metrics) = &mut metrics {
            metrics.provider_health = Some(health.into());
        }
        attempted.insert(name);
        last_failure = Some((failure, metrics));
    }

    let final_failure = last_failure.map(|(failure, metrics)| {
        if let Some((telemetry, mut metrics)) = telemetry.zip(metrics) {
            metrics.compression = compression;
            telemetry.record(metrics);
        }
        failure
    });
    match final_failure {
        Some(Failure::Status(response)) => Prepared::new(*response).into_response(None),
        Some(Failure::Sse(response, _)) => response.into_response(None),
        Some(Failure::Timeout) => protocol_error(
            protocol,
            StatusCode::GATEWAY_TIMEOUT,
            "api_error",
            "The upstream timed out before its first response",
        ),
        Some(Failure::Connection) => protocol_error(
            protocol,
            StatusCode::BAD_GATEWAY,
            "api_error",
            "The upstream connection ended before its first response",
        ),
        None => protocol_error(
            protocol,
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            "No available upstream for this protocol and model",
        ),
    }
}

fn invalid_serialization(protocol: Protocol) -> Response {
    protocol_error(
        protocol,
        StatusCode::INTERNAL_SERVER_ERROR,
        "api_error",
        "The proxy could not prepare the request body",
    )
}

struct ResponseObservation {
    telemetry: Telemetry,
    metrics: Option<RequestMetrics>,
    observer: Option<UsageObserver>,
}

impl ResponseObservation {
    fn observe(&mut self, item: &Result<Bytes, reqwest::Error>) {
        match item {
            Ok(bytes) => {
                if let Some(observer) = &mut self.observer {
                    observer.push(bytes);
                }
            }
            Err(_) => {
                if let Some(metrics) = &mut self.metrics {
                    metrics.failed = true;
                }
            }
        }
    }
}

impl Drop for ResponseObservation {
    fn drop(&mut self) {
        if let Some(mut metrics) = self.metrics.take() {
            metrics.usage = self.observer.take().and_then(UsageObserver::finish);
            self.telemetry.record(metrics);
        }
    }
}

enum Failure {
    Status(Box<reqwest::Response>),
    Sse(Box<Prepared>, bool),
    Connection,
    Timeout,
}

struct Prepared {
    response: reqwest::Response,
    chunks: Vec<Bytes>,
    event_error: bool,
}

impl Prepared {
    fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            chunks: Vec::new(),
            event_error: false,
        }
    }

    fn is_sse(&self) -> bool {
        self.response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|media_type| {
                media_type
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            })
    }

    fn into_response(self, mut observation: Option<ResponseObservation>) -> Response {
        let status = self.response.status();
        let mut headers = self.response.headers().clone();
        remove_hop_headers(&mut headers);
        let prefix = stream::iter(self.chunks.into_iter().map(Ok::<_, reqwest::Error>));
        let chunks = prefix.chain(self.response.bytes_stream()).map(move |item| {
            if let Some(observation) = &mut observation {
                observation.observe(&item);
            }
            item
        });
        let mut response = Response::new(Body::from_stream(chunks));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }
}

async fn prepare(
    request: reqwest::RequestBuilder,
    protocol: Protocol,
) -> Result<Prepared, Failure> {
    let response = request.send().await.map_err(|_| Failure::Connection)?;
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        return Err(Failure::Status(Box::new(response)));
    }

    let mut prepared = Prepared::new(response);
    if !status.is_success() || matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
    {
        return Ok(prepared);
    }

    let is_sse = prepared.is_sse();
    let mut probe = SseProbe::default();
    let mut remaining = SSE_PREFETCH_LIMIT;
    while let Some(chunk) = prepared
        .response
        .chunk()
        .await
        .map_err(|_| Failure::Connection)?
    {
        if chunk.is_empty() {
            continue;
        }
        let examined = remaining.min(chunk.len());
        let event = if is_sse {
            probe.first_event(&chunk[..examined])
        } else {
            Some(FirstEvent::Ready)
        };
        prepared.chunks.push(chunk);
        if let Some(event) = event {
            if protocol == Protocol::Anthropic
                && matches!(event, FirstEvent::RateLimited | FirstEvent::RetryableError)
            {
                return Err(Failure::Sse(
                    Box::new(prepared),
                    event == FirstEvent::RateLimited,
                ));
            }
            prepared.event_error = event != FirstEvent::Ready;
            return Ok(prepared);
        }
        remaining -= examined;
        if remaining == 0 {
            break;
        }
    }
    Err(Failure::Connection)
}

fn upstream_url(provider: &Provider, endpoint: Endpoint, uri: &Uri) -> reqwest::Url {
    let mut url = provider.base_url.clone();
    let prefix = url.path().trim_end_matches('/');
    let path = endpoint.path();
    let append_version = provider
        .append_v1
        .unwrap_or_else(|| !prefix.split('/').any(is_version_segment));
    let suffix = if append_version { path } else { &path[3..] };
    url.set_path(&format!("{prefix}{suffix}"));
    url.set_query(uri.query());
    url
}

fn is_version_segment(segment: &str) -> bool {
    let Some(version) = segment.strip_prefix('v') else {
        return false;
    };
    let rest = version.trim_start_matches(|character: char| character.is_ascii_digit());
    rest.len() < version.len()
        && (rest.is_empty()
            || ["beta", "alpha"].into_iter().any(|prefix| {
                rest.strip_prefix(prefix)
                    .is_some_and(|tail| tail.bytes().all(|byte| byte.is_ascii_digit()))
            }))
}

fn upstream_headers(incoming: &HeaderMap, provider: &Provider) -> HeaderMap {
    let mut headers = incoming.clone();
    remove_hop_headers(&mut headers);
    headers.remove(header::HOST);
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::COOKIE);
    headers.remove("x-session-id");
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    if !headers.contains_key(header::CONTENT_TYPE) {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    if !provider.forward_client_auth || provider.api_key.is_some() {
        headers.remove(header::AUTHORIZATION);
        headers.remove("x-api-key");
    }
    if let Some(key) = &provider.api_key {
        let (header, value) = match provider.protocol {
            Protocol::Anthropic => (HeaderName::from_static("x-api-key"), key.clone()),
            Protocol::OpenAi => (header::AUTHORIZATION, format!("Bearer {key}")),
        };
        if let Ok(mut value) = HeaderValue::from_str(&value) {
            value.set_sensitive(true);
            headers.insert(header, value);
        }
    }
    headers
}

fn remove_hop_headers(headers: &mut HeaderMap) {
    let connection_headers: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b','))
        .filter_map(|name| HeaderName::from_bytes(name.trim_ascii()).ok())
        .collect();
    for name in connection_headers {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let time = httpdate::parse_http_date(value).ok()?;
    Some(time.duration_since(SystemTime::now()).unwrap_or_default())
}

fn protocol_error(protocol: Protocol, status: StatusCode, kind: &str, message: &str) -> Response {
    let body = match protocol {
        Protocol::Anthropic => {
            json!({"type": "error", "error": {"type": kind, "message": message}})
        }
        Protocol::OpenAi => {
            json!({"error": {"message": message, "type": kind, "param": null, "code": null}})
        }
    };
    (status, Json(body)).into_response()
}
