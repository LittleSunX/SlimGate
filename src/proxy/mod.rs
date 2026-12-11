use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use arc_swap::ArcSwap;
use axum::{
    Json, Router,
    body::{Body, Bytes, HttpBody},
    extract::{DefaultBodyLimit, FromRequest, OriginalUri, Path as AxumPath, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::json;
use tokio::{sync::Semaphore, time::timeout};

use crate::{
    compress::{CompressionStats, Compressor},
    config::{BudgetAction, Config, Protocol, Provider},
    protocol::{
        Endpoint, FirstEvent, RequestBody, SseProbe,
        translate::{
            OpenAiToAnthropicSseTranslator, anthropic_to_openai_chat,
            openai_chat_to_anthropic_response, openai_error_to_anthropic,
        },
    },
    router::{Outcome, Router as ProviderRouter},
    telemetry::{
        BudgetViolation, BuiltinPlatform, ProviderHealth, RequestMetrics, RequestOutcome,
        Telemetry, UsageObserver, pricing::detect_platform,
    },
};

const REQUEST_BODY_LIMIT: usize = 64 * 1024 * 1024;
const SSE_PREFETCH_LIMIT: usize = 1024 * 1024;
const LARGE_JSON: usize = 64 * 1024;

pub struct Runtime {
    client: reqwest::Client,
    current: ArcSwap<Snapshot>,
    compressor: Arc<Compressor>,
    json_workers: Arc<Semaphore>,
    large_requests: Semaphore,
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
            large_requests: Semaphore::new(4),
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
            let handler = move |state, uri, request| forward(state, uri, request, endpoint);
            let route = if endpoint.is_model_listing() {
                get(handler)
            } else {
                post(handler)
            };
            app = app.route(endpoint.path(), route);
        }
        app = app
            .route(
                "/v1beta/models/{model_action}",
                post(|state, uri, path, request| forward_gemini(state, uri, path, request, true)),
            )
            .route(
                "/v1/models/{model_action}",
                post(|state, uri, path, request| forward_gemini(state, uri, path, request, false)),
            );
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
    blob_paths: Vec<String>,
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
        url_model: Option<String>,
    ) -> Result<Self, BodyError> {
        let large = bytes.len() >= LARGE_JSON;
        let compress = snapshot.config.compression.enabled
            && bytes.len() > snapshot.config.compression.effective_structured_min_chars();
        let compressor = runtime.compressor.clone();
        let work = move || {
            let mut body = RequestBody::parse(&bytes).map_err(|_| BodyError::Json)?;
            let model = match url_model {
                Some(model) => model,
                None => body.model().ok_or(BodyError::Model)?.to_owned(),
            };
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
            let blob_paths = stats
                .blob_paths
                .into_iter()
                .map(|path| path.display().to_string())
                .collect();
            Ok(Self {
                parsed: Some(body),
                model,
                baseline,
                compression,
                blob_paths,
                large,
            })
        };
        if large || compress {
            runtime.blocking_json(work).await?
        } else {
            work()
        }
    }

    async fn for_model(
        &mut self,
        runtime: &Runtime,
        name: &str,
        protocol: Protocol,
    ) -> Result<Bytes, BodyError> {
        if protocol == Protocol::Gemini || name == self.model {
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

    async fn for_openai_bridge(
        &mut self,
        runtime: &Runtime,
        name: &str,
    ) -> Result<Bytes, BodyError> {
        let body = self.parsed.take().ok_or(BodyError::Prepare)?;
        let name = name.to_owned();
        let work = move || {
            let result = anthropic_to_openai_chat(body.value(), &name)
                .and_then(|translated| serde_json::to_vec(&translated).map_err(|e| e.to_string()))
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
    request: Request,
    endpoint: Endpoint,
) -> Response {
    forward_request(runtime, uri, request, endpoint, None).await
}

async fn forward_gemini(
    State(runtime): State<Arc<Runtime>>,
    OriginalUri(uri): OriginalUri,
    AxumPath(model_action): AxumPath<String>,
    request: Request,
    v1beta: bool,
) -> Response {
    let Some((model, endpoint)) = Endpoint::parse_gemini_action(&model_action, v1beta) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    forward_request(runtime, uri, request, endpoint, Some(model)).await
}

async fn forward_request(
    runtime: Arc<Runtime>,
    uri: Uri,
    request: Request,
    endpoint: Endpoint,
    url_model: Option<String>,
) -> Response {
    let snapshot = runtime.current.load_full();
    let protocol = endpoint
        .protocol()
        .unwrap_or_else(|| model_listing_protocol(request.headers(), &snapshot.router));
    let size = request.body().size_hint();
    if size.lower() > REQUEST_BODY_LIMIT as u64 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    // Hold the slot through upstream selection and retries: each may need the parsed body.
    let mut slot =
        if !endpoint.is_model_listing() && size.upper().is_none_or(|n| n >= LARGE_JSON as u64) {
            match runtime.large_requests.try_acquire() {
                Ok(permit) => Some(permit),
                Err(_) => {
                    let mut busy = protocol_error(
                        protocol,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "overloaded_error",
                        "Too many large requests in progress",
                    );
                    busy.headers_mut()
                        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                    return busy;
                }
            }
        } else {
            None
        };
    let (mut parts, body) = request.into_parts();
    let headers = std::mem::take(&mut parts.headers);
    let mut body = if endpoint.is_model_listing() {
        None
    } else {
        let bytes = match Bytes::from_request(Request::from_parts(parts, body), &runtime).await {
            Ok(bytes) => bytes,
            Err(error) => return error.into_response(),
        };
        if bytes.len() < LARGE_JSON {
            slot = None;
        }
        match GatewayBody::prepare(&runtime, snapshot.clone(), bytes, protocol, url_model).await {
            Ok(body) => Some(body),
            Err(error) => return error.response(protocol),
        }
    };
    let _slot = slot;
    let compression = body.as_ref().and_then(|body| body.compression);
    let blob_paths = body
        .as_ref()
        .map(|body| body.blob_paths.clone())
        .unwrap_or_default();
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

    // Handle Anthropic count_tokens locally when routed exclusively to a bridged OpenAI upstream.
    if matches!(endpoint, Endpoint::AnthropicCountTokens)
        && let Some(ref body) = body
        && snapshot.router.has_anthropic_bridge_only(&body.model)
    {
        let estimated = (body.baseline.len() / 4).max(1);
        return (StatusCode::OK, Json(json!({ "input_tokens": estimated }))).into_response();
    }

    let budget_violation =
        telemetry.and_then(|t| t.check_budget(&snapshot.config.budget, session_id.as_deref()));
    if let Some(violation) = budget_violation {
        match violation.action {
            BudgetAction::Warn => {
                tracing::warn!(
                    scope = violation.scope.as_str(),
                    spent_usd = violation.spent_usd,
                    limit_usd = violation.limit_usd,
                    "Budget limit exceeded; continuing in warn mode"
                );
            }
            BudgetAction::FallbackTier => {
                tracing::warn!(
                    scope = violation.scope.as_str(),
                    spent_usd = violation.spent_usd,
                    limit_usd = violation.limit_usd,
                    min_tier = violation.fallback_min_tier,
                    "Budget limit exceeded; routing to fallback tier"
                );
            }
            BudgetAction::Block => {
                tracing::warn!(
                    scope = violation.scope.as_str(),
                    spent_usd = violation.spent_usd,
                    limit_usd = violation.limit_usd,
                    "Budget limit exceeded; blocking request"
                );
                let mut blocked = protocol_error(
                    protocol,
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    &format!(
                        "Slim {} budget limit exceeded (${:.4} / ${:.4})",
                        violation.scope.as_str(),
                        violation.spent_usd,
                        violation.limit_usd
                    ),
                );
                attach_budget_headers(blocked.headers_mut(), violation);
                return blocked;
            }
        }
    }
    let min_tier = match budget_violation {
        Some(v) if v.action == BudgetAction::FallbackTier => v.fallback_min_tier,
        _ => 1,
    };
    let allow_bridge = matches!(endpoint, Endpoint::AnthropicMessages);

    let mut attempted = HashSet::new();
    let mut last_failure: Option<(Failure, Option<RequestMetrics>, bool)> = None;
    while let Some(attempt) = match &body {
        Some(body) => snapshot.router.select_for_request(
            protocol,
            &body.model,
            &attempted,
            allow_bridge,
            min_tier,
        ),
        None => snapshot.router.select_listing_for(protocol, &attempted),
    } {
        if let Some((_, Some(metrics), _)) = last_failure.take()
            && let Some(telemetry) = telemetry
        {
            telemetry.record(metrics);
        }
        let provider = attempt.provider();
        let name = provider.name.clone();
        let upstream_protocol = provider.protocol;
        let is_bridged = protocol == Protocol::Anthropic && upstream_protocol == Protocol::OpenAi;
        let upstream_endpoint = if is_bridged {
            Endpoint::OpenAiChatCompletions
        } else {
            endpoint
        };
        let client_model = body
            .as_ref()
            .map(|body| body.model.clone())
            .unwrap_or_default();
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
            .request(
                method,
                upstream_url(provider, upstream_endpoint, &uri, &upstream_model),
            )
            .headers(upstream_headers(
                &headers,
                provider,
                body.is_some(),
                is_bridged,
            ));
        if let Some(body) = &mut body {
            let encoded = if is_bridged {
                body.for_openai_bridge(&runtime, &upstream_model).await
            } else {
                body.for_model(&runtime, &upstream_model, upstream_protocol)
                    .await
            };
            match encoded {
                Ok(bytes) => request = request.body(bytes),
                Err(error) => return error.response(protocol),
            }
        }
        let platform = detect_platform(&provider.base_url);
        let metrics = telemetry.map(|_| RequestMetrics {
            provider: name.clone(),
            protocol: upstream_protocol,
            model: upstream_model,
            status: None,
            outcome: RequestOutcome::Cancelled,
            pricing: provider.pricing.clone(),
            latency: Duration::ZERO,
            compression: None,
            usage: None,
            provider_health: None,
            session_id: session_id.clone(),
            official_provider: matches!(
                platform,
                Some(
                    BuiltinPlatform::Anthropic | BuiltinPlatform::OpenAi | BuiltinPlatform::Gemini
                )
            ),
            builtin_platform: platform,
            blob_paths: Vec::new(),
        });
        let started = Instant::now();
        let mut pending = telemetry
            .zip(metrics)
            .map(|(telemetry, metrics)| ResponseObservation {
                telemetry: telemetry.clone(),
                metrics: Some(metrics),
                observer: None,
                at_eof: false,
                remaining: None,
                started,
            });
        let result = timeout(
            snapshot.config.server.first_byte_timeout,
            prepare(request, upstream_protocol),
        )
        .await;
        let mut metrics = pending.as_mut().and_then(|watch| watch.metrics.take());
        if let Some(metrics) = &mut metrics {
            metrics.latency = started.elapsed();
            metrics.outcome = RequestOutcome::Failed;
        }
        let (outcome, failure) = match result {
            Ok(Ok(prepared)) => {
                let status = prepared.response.status();
                let health = attempt.finish(Outcome::Success);
                if let Some((watch, mut metrics)) = pending.as_mut().zip(metrics) {
                    metrics.status = Some(status.as_u16());
                    metrics.provider_health = Some(health.into());
                    metrics.compression = compression;
                    metrics.blob_paths = blob_paths.clone();
                    if status.is_success() && !prepared.event_error {
                        watch.observer =
                            Some(UsageObserver::new(upstream_protocol, prepared.is_sse()));
                        watch.remaining = prepared.response.content_length();
                        watch.at_eof =
                            matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT);
                    }
                    watch.metrics = Some(metrics);
                }
                let mut response = if is_bridged {
                    prepared
                        .into_bridged_anthropic_response(client_model, pending)
                        .await
                } else {
                    prepared.into_response(pending)
                };
                if let Some(violation) = budget_violation {
                    attach_budget_headers(response.headers_mut(), violation);
                }
                return response;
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
        last_failure = Some((failure, metrics, is_bridged));
    }

    let final_failure = last_failure.map(|(failure, metrics, was_bridged)| {
        if let Some((telemetry, mut metrics)) = telemetry.zip(metrics) {
            metrics.compression = compression;
            metrics.blob_paths = blob_paths;
            telemetry.record(metrics);
        }
        (failure, was_bridged)
    });
    let mut response = match final_failure {
        Some((Failure::Status(response), true)) => {
            Prepared::new(*response)
                .into_bridged_anthropic_response(String::new(), None)
                .await
        }
        Some((Failure::Status(response), false)) => Prepared::new(*response).into_response(None),
        Some((Failure::Sse(response, _), _)) => response.into_response(None),
        Some((Failure::Timeout, _)) => protocol_error(
            protocol,
            StatusCode::GATEWAY_TIMEOUT,
            "api_error",
            "The upstream timed out before its first response",
        ),
        Some((Failure::Connection, _)) => protocol_error(
            protocol,
            StatusCode::BAD_GATEWAY,
            "api_error",
            "The upstream connection ended before its first response",
        ),
        None => {
            if let Some(violation) = budget_violation
                && violation.action == BudgetAction::FallbackTier
            {
                protocol_error(
                    protocol,
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    &format!(
                        "Slim {} budget limit exceeded (${:.4} / ${:.4}) and no fallback tier upstream is available",
                        violation.scope.as_str(),
                        violation.spent_usd,
                        violation.limit_usd
                    ),
                )
            } else {
                protocol_error(
                    protocol,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "overloaded_error",
                    "No available upstream for this protocol and model",
                )
            }
        }
    };
    if let Some(violation) = budget_violation {
        attach_budget_headers(response.headers_mut(), violation);
    }
    response
}

fn model_listing_protocol(headers: &HeaderMap, router: &ProviderRouter) -> Protocol {
    if headers.contains_key("anthropic-version") {
        Protocol::Anthropic
    } else if headers.contains_key("openai-organization") || headers.contains_key("openai-project")
    {
        Protocol::OpenAi
    } else if headers.contains_key("x-goog-api-key") && router.supports_listing(Protocol::Gemini) {
        Protocol::Gemini
    } else if headers.contains_key("x-api-key") && router.supports_listing(Protocol::Anthropic) {
        Protocol::Anthropic
    } else {
        router.default_listing_protocol()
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
    at_eof: bool,
    remaining: Option<u64>,
    started: Instant,
}

impl ResponseObservation {
    fn observe(&mut self, item: &Result<Bytes, reqwest::Error>) {
        match item {
            Ok(bytes) => {
                if let Some(observer) = &mut self.observer {
                    observer.push(bytes);
                }
                if let Some(remaining) = &mut self.remaining {
                    *remaining = remaining.saturating_sub(bytes.len() as u64);
                }
            }
            Err(_) => {
                if let Some(metrics) = &mut self.metrics {
                    metrics.outcome = RequestOutcome::Failed;
                }
                if let Some(observer) = self.observer.take()
                    && let Some(metrics) = &mut self.metrics
                {
                    metrics.usage = observer.finish();
                }
            }
        }
    }
}

impl Drop for ResponseObservation {
    fn drop(&mut self) {
        if let Some(mut metrics) = self.metrics.take() {
            if let Some(mut observer) = self.observer.take() {
                metrics.outcome = observer.outcome(self.at_eof || self.remaining == Some(0));
                metrics.usage = observer.finish();
            } else if metrics.outcome == RequestOutcome::Cancelled {
                metrics.latency = self.started.elapsed();
            }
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

    fn into_response(self, observation: Option<ResponseObservation>) -> Response {
        let status = self.response.status();
        let mut headers = self.response.headers().clone();
        remove_hop_headers(&mut headers);
        let prefix = stream::iter(self.chunks.into_iter().map(Ok::<_, reqwest::Error>));
        let upstream = prefix.chain(self.response.bytes_stream());
        let chunks = stream::unfold(
            (upstream, observation),
            |(mut upstream, mut observation)| async move {
                let item = upstream.next().await;
                if let Some(watch) = &mut observation {
                    match &item {
                        Some(chunk) => watch.observe(chunk),
                        None => watch.at_eof = true,
                    }
                }
                item.map(|chunk| (chunk, (upstream, observation)))
            },
        );
        let mut response = Response::new(Body::from_stream(chunks));
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        response
    }

    async fn into_bridged_anthropic_response(
        self,
        client_model: String,
        mut observation: Option<ResponseObservation>,
    ) -> Response {
        let status = self.response.status();
        let is_sse = self.is_sse();
        let mut headers = self.response.headers().clone();
        remove_hop_headers(&mut headers);
        headers.remove(header::CONTENT_LENGTH);

        if status.is_success() && is_sse {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
            let prefix = stream::iter(self.chunks.into_iter().map(Ok::<_, reqwest::Error>));
            let upstream = prefix.chain(self.response.bytes_stream());
            let translator = OpenAiToAnthropicSseTranslator::new(client_model);
            let chunks = stream::unfold(
                (upstream, observation, translator, false),
                |(mut upstream, mut observation, mut translator, done)| async move {
                    if done {
                        return None;
                    }
                    loop {
                        match upstream.next().await {
                            Some(Ok(chunk)) => {
                                if let Some(watch) = &mut observation {
                                    watch.observe(&Ok(chunk.clone()));
                                }
                                let translated = translator.push(&chunk);
                                if !translated.is_empty() {
                                    return Some((
                                        Ok::<Bytes, reqwest::Error>(Bytes::from(translated)),
                                        (upstream, observation, translator, false),
                                    ));
                                }
                            }
                            Some(Err(err)) => {
                                if let Some(watch) = &mut observation {
                                    watch.observe(&Err(err));
                                    return None;
                                }
                                return Some((Err(err), (upstream, observation, translator, true)));
                            }
                            None => {
                                if let Some(watch) = &mut observation {
                                    watch.at_eof = true;
                                }
                                let tail = translator.finish();
                                if !tail.is_empty() {
                                    return Some((
                                        Ok(Bytes::from(tail)),
                                        (upstream, observation, translator, true),
                                    ));
                                }
                                return None;
                            }
                        }
                    }
                },
            );
            let mut response = Response::new(Body::from_stream(chunks));
            *response.status_mut() = status;
            *response.headers_mut() = headers;
            return response;
        }

        // Collect full body for non-streaming JSON or error translation.
        let mut raw = Vec::new();
        for chunk in self.chunks {
            if let Some(watch) = &mut observation {
                watch.observe(&Ok(chunk.clone()));
            }
            raw.extend_from_slice(&chunk);
        }
        let mut body_stream = self.response.bytes_stream();
        while let Some(item) = body_stream.next().await {
            match item {
                Ok(chunk) => {
                    if let Some(watch) = &mut observation {
                        watch.observe(&Ok(chunk.clone()));
                    }
                    raw.extend_from_slice(&chunk);
                }
                Err(err) => {
                    if let Some(watch) = &mut observation {
                        watch.observe(&Err(err));
                    }
                    return protocol_error(
                        Protocol::Anthropic,
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        "The upstream response ended before completion",
                    );
                }
            }
        }
        if let Some(watch) = &mut observation {
            watch.at_eof = true;
        }

        let translated = if status.is_success() {
            match openai_chat_to_anthropic_response(&raw, &client_model) {
                Ok(bytes) => {
                    headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    bytes
                }
                Err(_) => {
                    return protocol_error(
                        Protocol::Anthropic,
                        StatusCode::BAD_GATEWAY,
                        "api_error",
                        "Could not translate upstream OpenAI response into Anthropic format",
                    );
                }
            }
        } else if let Some(error_bytes) = openai_error_to_anthropic(&raw) {
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            error_bytes
        } else {
            raw
        };

        let mut response = Response::new(Body::from(translated));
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

fn upstream_url(
    provider: &Provider,
    endpoint: Endpoint,
    uri: &Uri,
    upstream_model: &str,
) -> reqwest::Url {
    let mut url = provider.base_url.clone();
    let prefix = url.path().trim_end_matches('/');
    let append_version = provider
        .append_v1
        .unwrap_or_else(|| !prefix.split('/').any(is_version_segment));
    let full_path = if let Some((v1beta, action)) = endpoint.gemini_action() {
        let version = if v1beta { "/v1beta" } else { "/v1" };
        if append_version {
            format!("{prefix}{version}/models/{upstream_model}:{action}")
        } else {
            format!("{prefix}/models/{upstream_model}:{action}")
        }
    } else if matches!(endpoint, Endpoint::GeminiModels) {
        if append_version {
            format!("{prefix}/v1beta/models")
        } else {
            format!("{prefix}/models")
        }
    } else {
        let path = endpoint.path();
        let suffix = if append_version { path } else { &path[3..] };
        format!("{prefix}{suffix}")
    };
    url.set_path(&full_path);
    let strip_query_key = provider.protocol == Protocol::Gemini
        && (!provider.forward_client_auth || provider.api_key.is_some());
    set_upstream_query(&mut url, uri.query(), strip_query_key);
    url
}

fn set_upstream_query(url: &mut reqwest::Url, query: Option<&str>, strip_api_key: bool) {
    let Some(query) = query else {
        url.set_query(None);
        return;
    };
    url.set_query(Some(query));
    if !strip_api_key || !url.query_pairs().any(|(name, _)| name == "key") {
        return;
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "key")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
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

fn upstream_headers(
    incoming: &HeaderMap,
    provider: &Provider,
    has_json_body: bool,
    is_bridged: bool,
) -> HeaderMap {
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
    if has_json_body && !headers.contains_key(header::CONTENT_TYPE) {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    if is_bridged {
        headers.remove("anthropic-version");
        headers.remove("anthropic-beta");
        headers.remove("anthropic-dangerous-direct-browser-access");
        if provider.forward_client_auth
            && provider.api_key.is_none()
            && !headers.contains_key(header::AUTHORIZATION)
            && let Some(key) = headers.remove("x-api-key")
            && let Ok(key_str) = key.to_str()
            && let Ok(mut bearer) = HeaderValue::from_str(&format!("Bearer {key_str}"))
        {
            bearer.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, bearer);
        }
    }
    if !provider.forward_client_auth || provider.api_key.is_some() {
        headers.remove(header::AUTHORIZATION);
        headers.remove("x-api-key");
        headers.remove("x-goog-api-key");
    }
    for (name, value) in &provider.extra_headers {
        if let (Ok(header_name), Ok(mut header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            header_value.set_sensitive(true);
            headers.insert(header_name, header_value);
        }
    }
    if let Some(key) = &provider.api_key {
        let (header, value) = match provider.protocol {
            Protocol::Anthropic => (HeaderName::from_static("x-api-key"), key.clone()),
            Protocol::OpenAi => (header::AUTHORIZATION, format!("Bearer {key}")),
            Protocol::Gemini => (HeaderName::from_static("x-goog-api-key"), key.clone()),
        };
        if let Ok(mut value) = HeaderValue::from_str(&value) {
            value.set_sensitive(true);
            headers.insert(header, value);
        }
    }
    headers
}

pub fn probe_request_parts(provider: &Provider) -> (reqwest::Url, HeaderMap) {
    let endpoint = match provider.protocol {
        Protocol::Anthropic | Protocol::OpenAi => Endpoint::Models,
        Protocol::Gemini => Endpoint::GeminiModels,
    };
    let mut incoming = HeaderMap::new();
    if provider.protocol == Protocol::Anthropic {
        incoming.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static("2023-06-01"),
        );
    }
    let url = upstream_url(provider, endpoint, &Uri::from_static("/"), "");
    let headers = upstream_headers(&incoming, provider, false, false);
    (url, headers)
}

fn attach_budget_headers(headers: &mut HeaderMap, violation: BudgetViolation) {
    let action = match violation.action {
        BudgetAction::Warn => "warn",
        BudgetAction::FallbackTier => "fallback_tier",
        BudgetAction::Block => "block",
    };
    headers.insert(
        HeaderName::from_static("x-slim-budget-action"),
        HeaderValue::from_static(action),
    );
    if let Ok(status) = HeaderValue::from_str(&format!(
        "{}={:.4}/{:.4}",
        violation.scope.as_str(),
        violation.spent_usd,
        violation.limit_usd
    )) {
        headers.insert(HeaderName::from_static("x-slim-budget-status"), status);
    }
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
        Protocol::Gemini => {
            let grpc_status = match status {
                StatusCode::BAD_REQUEST => "INVALID_ARGUMENT",
                StatusCode::TOO_MANY_REQUESTS => "RESOURCE_EXHAUSTED",
                StatusCode::SERVICE_UNAVAILABLE => "UNAVAILABLE",
                StatusCode::GATEWAY_TIMEOUT => "DEADLINE_EXCEEDED",
                _ => "INTERNAL",
            };
            json!({
                "error": {
                    "code": status.as_u16(),
                    "message": message,
                    "status": grpc_status,
                }
            })
        }
    };
    (status, Json(body)).into_response()
}
