use std::borrow::Cow;

use serde::Deserialize;

use super::RequestOutcome;
use crate::config::Protocol;

const MAX_OBSERVED_PAYLOAD: usize = 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub(super) cache_write_5m: Option<u64>,
    pub(super) cache_write_1h: Option<u64>,
    pub(super) openai_cache_writes: Option<OpenAiCacheWrites>,
    pub(super) model: Option<String>,
    pub(super) nonstandard_pricing: bool,
}

pub struct UsageObserver {
    protocol: Protocol,
    body: Observation,
    usage: Usage,
    terminal: Option<RequestOutcome>,
}

enum Observation {
    Sse(SseFrames),
    Json(Option<Vec<u8>>),
}

impl UsageObserver {
    pub fn new(protocol: Protocol, is_sse: bool) -> Self {
        Self {
            protocol,
            body: if is_sse {
                Observation::Sse(SseFrames::default())
            } else {
                Observation::Json(Some(Vec::new()))
            },
            usage: Usage::default(),
            terminal: None,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        match &mut self.body {
            Observation::Sse(frames) => {
                let protocol = self.protocol;
                let usage = &mut self.usage;
                let terminal = &mut self.terminal;
                frames.push(chunk, |event_kind, data| {
                    observe_sse_event(protocol, usage, terminal, event_kind, data);
                });
            }
            Observation::Json(data) => {
                if let Some(buffer) = data {
                    if chunk.len() <= MAX_OBSERVED_PAYLOAD.saturating_sub(buffer.len()) {
                        buffer.extend_from_slice(chunk);
                    } else {
                        *data = None;
                    }
                }
            }
        }
    }

    pub(crate) fn outcome(&mut self, at_eof: bool) -> RequestOutcome {
        if at_eof && let Observation::Sse(frames) = &mut self.body {
            let protocol = self.protocol;
            let usage = &mut self.usage;
            let terminal = &mut self.terminal;
            frames.finish(|event_kind, data| {
                observe_sse_event(protocol, usage, terminal, event_kind, data);
            });
        }
        match (&self.body, self.terminal, at_eof) {
            (_, Some(result), _) => result,
            (Observation::Sse(_), None, true) => RequestOutcome::Failed,
            (Observation::Json(_), None, true) => RequestOutcome::Completed,
            _ => RequestOutcome::Cancelled,
        }
    }

    pub fn finish(mut self) -> Option<Usage> {
        match &mut self.body {
            Observation::Sse(frames) => {
                let protocol = self.protocol;
                let usage = &mut self.usage;
                let terminal = &mut self.terminal;
                frames.finish(|event_kind, data| {
                    observe_sse_event(protocol, usage, terminal, event_kind, data);
                });
            }
            Observation::Json(Some(data)) => {
                self.usage.observe(self.protocol, data);
            }
            Observation::Json(None) => {}
        }
        let has_usage = self.usage.input_tokens.is_some()
            || self.usage.output_tokens.is_some()
            || self.usage.cache_read_input_tokens.is_some()
            || self.usage.cache_creation_input_tokens.is_some();
        has_usage.then_some(self.usage)
    }
}

fn observe_sse_event(
    protocol: Protocol,
    usage: &mut Usage,
    terminal: &mut Option<RequestOutcome>,
    event_kind: Option<RequestOutcome>,
    data: &[u8],
) {
    let kind = if data.trim_ascii() == b"[DONE]" {
        Some(RequestOutcome::Completed)
    } else {
        usage.observe(protocol, data)
    };
    for outcome in [event_kind, kind].into_iter().flatten() {
        if *terminal != Some(RequestOutcome::Failed) {
            *terminal = Some(outcome);
        }
    }
}

#[derive(Default)]
struct SseFrames {
    line: Vec<u8>,
    data: Vec<u8>,
    after_cr: bool,
    read_first_line: bool,
    skipped_line: bool,
    skipped_event: bool,
    event_kind: Option<RequestOutcome>,
}

fn event_outcome(kind: &[u8]) -> Option<RequestOutcome> {
    match kind {
        b"error" | b"response.failed" | b"response.incomplete" => Some(RequestOutcome::Failed),
        b"message_stop" | b"response.completed" => Some(RequestOutcome::Completed),
        _ => None,
    }
}

impl SseFrames {
    fn push(&mut self, bytes: &[u8], mut emit: impl FnMut(Option<RequestOutcome>, &[u8])) {
        for segment in bytes.split_inclusive(|byte| matches!(byte, b'\r' | b'\n')) {
            let Some((&last, content)) = segment.split_last() else {
                continue;
            };
            if std::mem::take(&mut self.after_cr) && segment == b"\n" {
                continue;
            }
            let line_ending = matches!(last, b'\r' | b'\n');
            let fragment = if line_ending { content } else { segment };
            if !self.skipped_line
                && fragment.len() <= MAX_OBSERVED_PAYLOAD.saturating_sub(self.line.len())
            {
                self.line.extend_from_slice(fragment);
            } else {
                self.skipped_line = true;
                self.skipped_event = true;
            }
            if line_ending {
                self.after_cr = last == b'\r';
                self.finish_line(&mut emit);
            }
        }
    }

    fn finish_line(&mut self, emit: &mut impl FnMut(Option<RequestOutcome>, &[u8])) {
        let mut line = self.line.as_slice();
        if !self.read_first_line {
            self.read_first_line = true;
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if line.is_empty() && !self.skipped_line {
            if self.event_kind.is_some() || (!self.skipped_event && !self.data.is_empty()) {
                emit(
                    self.event_kind,
                    if self.skipped_event { &[] } else { &self.data },
                );
            }
            self.event_kind = None;
            self.data.clear();
            self.skipped_event = false;
        } else if let Some(kind) = line.strip_prefix(b"event:") {
            self.event_kind = event_outcome(kind.trim_ascii());
        } else if !self.skipped_event
            && let Some(value) = line.strip_prefix(b"data:")
        {
            let value = value.strip_prefix(b" ").unwrap_or(value);
            if value.len() < MAX_OBSERVED_PAYLOAD.saturating_sub(self.data.len()) {
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            } else {
                self.skipped_event = true;
            }
        }
        self.line.clear();
        self.skipped_line = false;
    }

    fn finish(&mut self, mut emit: impl FnMut(Option<RequestOutcome>, &[u8])) {
        if !self.line.is_empty() || self.skipped_line {
            self.finish_line(&mut emit);
        }
        if self.event_kind.is_some() || (!self.skipped_event && !self.data.is_empty()) {
            emit(
                self.event_kind,
                if self.skipped_event { &[] } else { &self.data },
            );
        }
        self.event_kind = None;
        self.data.clear();
        self.skipped_event = false;
    }
}

#[derive(Deserialize)]
struct Frame<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<Cow<'a, str>>,
    error: Option<serde::de::IgnoredAny>,
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow, rename = "modelVersion")]
    model_version: Option<Cow<'a, str>>,
    #[serde(borrow)]
    service_tier: Option<Cow<'a, str>>,
    #[serde(borrow)]
    usage: Option<WireUsage<'a>>,
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<GeminiUsage>,
    #[serde(borrow)]
    candidates: Option<Vec<GeminiCandidate<'a>>>,
    #[serde(borrow)]
    message: Option<Envelope<'a>>,
    #[serde(borrow)]
    response: Option<Envelope<'a>>,
}

#[derive(Deserialize)]
struct GeminiCandidate<'a> {
    #[serde(borrow, rename = "finishReason")]
    finish_reason: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct GeminiUsage {
    #[serde(rename = "promptTokenCount")]
    prompt_token_count: Option<u64>,
    #[serde(rename = "candidatesTokenCount")]
    candidates_token_count: Option<u64>,
    #[serde(rename = "cachedContentTokenCount")]
    cached_content_token_count: Option<u64>,
    #[serde(rename = "thoughtsTokenCount")]
    thoughts_token_count: Option<u64>,
}

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(borrow)]
    service_tier: Option<Cow<'a, str>>,
    #[serde(borrow)]
    usage: Option<WireUsage<'a>>,
}

#[derive(Deserialize)]
struct WireUsage<'a> {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
    prompt_tokens: Option<u64>,
    prompt_cache_hit_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<InputDetails>,
    input_tokens_details: Option<InputDetails>,
    completion_tokens_details: Option<OutputDetails>,
    output_tokens_details: Option<OutputDetails>,
    #[serde(borrow)]
    service_tier: Option<Cow<'a, str>>,
    #[serde(borrow)]
    inference_geo: Option<Cow<'a, str>>,
    #[serde(borrow)]
    speed: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct InputDetails {
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cache_write_tokens_details: Option<OpenAiCacheWrites>,
    audio_tokens: Option<u64>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct OpenAiCacheWrites {
    pub(super) ttl_30m_tokens: Option<u64>,
    pub(super) ttl_12h_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct OutputDetails {
    audio_tokens: Option<u64>,
}

impl Usage {
    fn observe(&mut self, protocol: Protocol, payload: &[u8]) -> Option<RequestOutcome> {
        if protocol == Protocol::Gemini && payload.trim_ascii_start().starts_with(b"[") {
            let frames = serde_json::from_slice::<Vec<Frame<'_>>>(payload).ok()?;
            let mut outcome = None;
            for frame in frames {
                if let Some(next) = self.observe_frame(protocol, frame)
                    && outcome != Some(RequestOutcome::Failed)
                {
                    outcome = Some(next);
                }
            }
            return outcome;
        }
        let event = serde_json::from_slice::<Frame<'_>>(payload).ok()?;
        self.observe_frame(protocol, event)
    }

    fn observe_frame(&mut self, protocol: Protocol, event: Frame<'_>) -> Option<RequestOutcome> {
        if protocol == Protocol::Gemini {
            let outcome = if event.error.is_some() {
                Some(RequestOutcome::Failed)
            } else if event.candidates.as_ref().is_some_and(|candidates| {
                candidates.iter().any(|candidate| {
                    candidate
                        .finish_reason
                        .as_deref()
                        .is_some_and(|reason| !reason.is_empty())
                })
            }) {
                Some(RequestOutcome::Completed)
            } else {
                None
            };
            if let Some(model) = event.model_version.or(event.model)
                && self.model.as_deref() != Some(model.as_ref())
            {
                self.model = Some(model.into_owned());
            }
            if let Some(usage) = event.usage_metadata {
                update(&mut self.input_tokens, usage.prompt_token_count);
                update(
                    &mut self.cache_read_input_tokens,
                    usage.cached_content_token_count,
                );
                let output = match (usage.candidates_token_count, usage.thoughts_token_count) {
                    (Some(candidates), Some(thoughts)) => candidates.checked_add(thoughts),
                    (Some(candidates), None) => Some(candidates),
                    (None, Some(thoughts)) => Some(thoughts),
                    (None, None) => None,
                };
                update(&mut self.output_tokens, output);
            }
            return outcome;
        }

        let outcome = if event.error.is_some() {
            Some(RequestOutcome::Failed)
        } else {
            event
                .kind
                .as_deref()
                .and_then(|name| event_outcome(name.as_bytes()))
        };
        let envelope = event.message.or(event.response).unwrap_or(Envelope {
            model: event.model,
            service_tier: event.service_tier,
            usage: event.usage,
        });
        if let Some(model) = envelope.model
            && self.model.as_deref() != Some(model.as_ref())
        {
            self.model = Some(model.into_owned());
        }
        self.nonstandard_pricing |= is_nonstandard_tier(envelope.service_tier.as_deref());
        let Some(usage) = envelope.usage else {
            return outcome;
        };
        self.nonstandard_pricing |= is_nonstandard_tier(usage.service_tier.as_deref())
            || usage.speed.is_some_and(|speed| speed != "standard")
            || usage.inference_geo.is_some_and(|geo| geo != "global");
        match protocol {
            Protocol::Anthropic => {
                update(&mut self.input_tokens, usage.input_tokens);
                update(&mut self.output_tokens, usage.output_tokens);
                update(
                    &mut self.cache_read_input_tokens,
                    usage.cache_read_input_tokens,
                );
                update(
                    &mut self.cache_creation_input_tokens,
                    usage.cache_creation_input_tokens,
                );
                if let Some(cache) = usage.cache_creation {
                    update(&mut self.cache_write_5m, cache.ephemeral_5m_input_tokens);
                    update(&mut self.cache_write_1h, cache.ephemeral_1h_input_tokens);
                }
            }
            Protocol::OpenAi => {
                update(
                    &mut self.cache_read_input_tokens,
                    usage.prompt_cache_hit_tokens,
                );
                update(
                    &mut self.input_tokens,
                    usage.prompt_tokens.or(usage.input_tokens),
                );
                update(
                    &mut self.output_tokens,
                    usage.completion_tokens.or(usage.output_tokens),
                );
                if let Some(details) = usage.prompt_tokens_details.or(usage.input_tokens_details) {
                    update(&mut self.cache_read_input_tokens, details.cached_tokens);
                    let writes = details.cache_write_tokens_details;
                    if details.cache_write_tokens.is_some() || writes.is_some() {
                        self.openai_cache_writes = writes;
                        self.cache_creation_input_tokens =
                            details.cache_write_tokens.or_else(|| {
                                let writes = writes?;
                                writes.ttl_30m_tokens?.checked_add(writes.ttl_12h_tokens?)
                            });
                    }
                    self.nonstandard_pricing |= details.audio_tokens.unwrap_or_default() > 0;
                }
                self.nonstandard_pricing |= usage
                    .completion_tokens_details
                    .or(usage.output_tokens_details)
                    .and_then(|details| details.audio_tokens)
                    .unwrap_or_default()
                    > 0;
            }
            Protocol::Gemini => unreachable!(),
        }
        outcome
    }
}

fn update(field: &mut Option<u64>, value: Option<u64>) {
    *field = value.or(*field);
}

fn is_nonstandard_tier(tier: Option<&str>) -> bool {
    tier.is_some_and(|tier| !matches!(tier, "standard" | "default" | "auto"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_terminal_events_and_incomplete_streams_across_chunks() {
        let mut stream = UsageObserver::new(Protocol::OpenAi, true);
        stream.push(b"data: {}\n\n");
        assert_eq!(stream.outcome(false), RequestOutcome::Cancelled);
        assert_eq!(stream.outcome(true), RequestOutcome::Failed);
        stream.push(b"data: {\"type\":\"response.com");
        stream.push(b"pleted\"}\n\n");
        assert_eq!(stream.outcome(false), RequestOutcome::Completed);
        for error in [
            b"event: error\r\ndata: {}\r\n\r\n".as_slice(),
            b"data: {\"error\":{\"message\":\"overload\"}}\n\n",
            b"data: {\"type\":\"response.incomplete\"}\n\n",
        ] {
            let mut stream = UsageObserver::new(Protocol::OpenAi, true);
            for chunk in error.chunks(3) {
                stream.push(chunk);
            }
            stream.push(b"data: [DONE]\n\n");
            assert_eq!(stream.outcome(true), RequestOutcome::Failed);
        }

        let mut trailing_done = UsageObserver::new(Protocol::OpenAi, true);
        trailing_done.push(b"data: {\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4}}\n\n");
        trailing_done.push(b"data: [DONE]");
        assert_eq!(trailing_done.outcome(false), RequestOutcome::Cancelled);
        assert_eq!(trailing_done.outcome(true), RequestOutcome::Completed);
        assert_eq!(trailing_done.finish().unwrap().output_tokens, Some(4));

        let mut trailing_stop = UsageObserver::new(Protocol::Anthropic, true);
        trailing_stop.push(b"event: message_delta\ndata: {\"usage\":{\"output_tokens\":9}}\n\n");
        trailing_stop.push(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n");
        assert_eq!(trailing_stop.outcome(true), RequestOutcome::Completed);
        assert_eq!(trailing_stop.finish().unwrap().output_tokens, Some(9));

        let mut truncated = UsageObserver::new(Protocol::OpenAi, true);
        truncated.push(b"data: {\"choices\":[{\"delta\":{\"content\":\"hel");
        assert_eq!(truncated.outcome(true), RequestOutcome::Failed);
    }

    #[test]
    fn merges_cumulative_anthropic_usage_across_chunks() {
        let mut observer = UsageObserver::new(Protocol::Anthropic, true);
        let response = b"\xef\xbb\xbfevent: message_start\r\ndata: {\"message\":{\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":30,\"cache_creation\":{\"ephemeral_5m_input_tokens\":10,\"ephemeral_1h_input_tokens\":20}}}}\r\n\r\nevent: message_delta\ndata: {\"usage\":{\"output_tokens\":13}}\n\nevent: message_delta\ndata: {\"usage\":{\"output_tokens\":37}}\n\n";
        for chunk in response.chunks(3) {
            observer.push(chunk);
        }
        let result = observer.finish().unwrap();
        assert_eq!(result.input_tokens, Some(12));
        assert_eq!(result.output_tokens, Some(37));
        assert_eq!(result.cache_read_input_tokens, Some(80));
        assert_eq!(result.cache_creation_input_tokens, Some(30));
        assert_eq!(result.cache_write_5m, Some(10));
        assert_eq!(result.cache_write_1h, Some(20));
        assert_eq!(result.model.as_deref(), Some("claude-sonnet-4-6"));
    }

    #[test]
    fn reads_chat_usage_and_responses_usage() {
        let mut chat = UsageObserver::new(Protocol::OpenAi, false);
        chat.push(br#"{"usage":{"prompt_tokens":2000,"completion_tokens":45,"prompt_tokens_details":{"cached_tokens":1500}}}"#);
        let mut responses = UsageObserver::new(Protocol::OpenAi, true);
        responses.push(b"event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":2000,\"output_tokens\":45,\"input_tokens_details\":{\"cached_tokens\":1500}}}}\n\n");
        let expected = Usage {
            input_tokens: Some(2000),
            output_tokens: Some(45),
            cache_read_input_tokens: Some(1500),
            ..Usage::default()
        };
        assert_eq!(chat.finish(), Some(expected.clone()));
        assert_eq!(responses.finish(), Some(expected));
    }

    #[test]
    fn reads_gemini_sse_and_json_array_usage_including_thoughts() {
        let mut sse = UsageObserver::new(Protocol::Gemini, true);
        sse.push(b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}],\"modelVersion\":\"gemini-2.5-pro\"}\r\n\r\n");
        assert_eq!(sse.outcome(false), RequestOutcome::Cancelled);
        sse.push(b"data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":1200,\"cachedContentTokenCount\":800,\"candidatesTokenCount\":150,\"thoughtsTokenCount\":40},\"modelVersion\":\"gemini-2.5-pro\"}\r\n\r\n");
        assert_eq!(sse.outcome(true), RequestOutcome::Completed);
        let usage = sse.finish().unwrap();
        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.cache_read_input_tokens, Some(800));
        assert_eq!(usage.output_tokens, Some(190));
        assert_eq!(usage.model.as_deref(), Some("gemini-2.5-pro"));

        let mut json_array = UsageObserver::new(Protocol::Gemini, false);
        json_array.push(br#"[{"candidates":[{"content":{"parts":[{"text":"a"}]}}]},{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":500,"candidatesTokenCount":20}}]"#);
        assert_eq!(json_array.outcome(true), RequestOutcome::Completed);
        let usage = json_array.finish().unwrap();
        assert_eq!(usage.input_tokens, Some(500));
        assert_eq!(usage.output_tokens, Some(20));

        let mut truncated = UsageObserver::new(Protocol::Gemini, true);
        truncated.push(
            b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n",
        );
        assert_eq!(truncated.outcome(true), RequestOutcome::Failed);
    }

    #[test]
    fn skips_an_overlarge_event_and_recovers_at_next_event() {
        let mut observer = UsageObserver::new(Protocol::OpenAi, true);
        observer.push(b"data:");
        observer.push(&vec![b' '; MAX_OBSERVED_PAYLOAD]);
        observer.push(b"\r\n\r\ndata: {\"usage\": {\"prompt_tokens\":1,\n");
        observer.push(b"data: \"completion_tokens\":2}}\n\n");
        assert_eq!(observer.finish().unwrap().output_tokens, Some(2));
    }
}
