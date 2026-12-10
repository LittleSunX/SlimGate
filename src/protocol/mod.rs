pub(crate) mod translate;

use serde_json::{Error, Value};

use crate::config::Protocol;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Endpoint {
    AnthropicMessages,
    AnthropicCountTokens,
    OpenAiChatCompletions,
    OpenAiResponses,
    Models,
    GeminiModels,
    GeminiGenerateContent { v1beta: bool },
    GeminiStreamGenerateContent { v1beta: bool },
    GeminiCountTokens { v1beta: bool },
}

impl Endpoint {
    pub(crate) const ALL: [Self; 6] = [
        Self::AnthropicMessages,
        Self::AnthropicCountTokens,
        Self::OpenAiChatCompletions,
        Self::OpenAiResponses,
        Self::Models,
        Self::GeminiModels,
    ];

    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "/v1/messages",
            Self::AnthropicCountTokens => "/v1/messages/count_tokens",
            Self::OpenAiChatCompletions => "/v1/chat/completions",
            Self::OpenAiResponses => "/v1/responses",
            Self::Models => "/v1/models",
            Self::GeminiModels => "/v1beta/models",
            Self::GeminiGenerateContent { .. }
            | Self::GeminiStreamGenerateContent { .. }
            | Self::GeminiCountTokens { .. } => "/v1beta/models",
        }
    }

    pub(crate) fn parse_gemini_action(model_action: &str, v1beta: bool) -> Option<(String, Self)> {
        let (model, action) = model_action.rsplit_once(':')?;
        if model.is_empty() || model.contains('/') || model.contains('\\') || model.trim() != model
        {
            return None;
        }
        let endpoint = match action {
            "generateContent" => Self::GeminiGenerateContent { v1beta },
            "streamGenerateContent" => Self::GeminiStreamGenerateContent { v1beta },
            "countTokens" => Self::GeminiCountTokens { v1beta },
            _ => return None,
        };
        Some((model.to_owned(), endpoint))
    }

    pub(crate) fn gemini_action(self) -> Option<(bool, &'static str)> {
        match self {
            Self::GeminiGenerateContent { v1beta } => Some((v1beta, "generateContent")),
            Self::GeminiStreamGenerateContent { v1beta } => Some((v1beta, "streamGenerateContent")),
            Self::GeminiCountTokens { v1beta } => Some((v1beta, "countTokens")),
            _ => None,
        }
    }

    pub(crate) fn protocol(self) -> Option<Protocol> {
        match self {
            Self::AnthropicMessages | Self::AnthropicCountTokens => Some(Protocol::Anthropic),
            Self::OpenAiChatCompletions | Self::OpenAiResponses => Some(Protocol::OpenAi),
            Self::GeminiModels
            | Self::GeminiGenerateContent { .. }
            | Self::GeminiStreamGenerateContent { .. }
            | Self::GeminiCountTokens { .. } => Some(Protocol::Gemini),
            Self::Models => None,
        }
    }

    pub(crate) fn is_model_listing(self) -> bool {
        matches!(self, Self::Models | Self::GeminiModels)
    }

    pub(crate) fn records_usage(self) -> bool {
        !matches!(
            self,
            Self::Models
                | Self::GeminiModels
                | Self::AnthropicCountTokens
                | Self::GeminiCountTokens { .. }
        )
    }
}

pub(crate) struct RequestBody(Value);

impl RequestBody {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, Error> {
        serde_json::from_slice(bytes).map(Self)
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.0
            .get("model")?
            .as_str()
            .filter(|model| !model.is_empty())
    }

    pub(crate) fn with_model(&mut self, model: &str) -> Result<Vec<u8>, Error> {
        self.0["model"] = Value::String(model.to_owned());
        self.serialize()
    }

    pub(crate) fn value(&self) -> &Value {
        &self.0
    }

    pub(crate) fn value_mut(&mut self) -> &mut Value {
        &mut self.0
    }

    pub(crate) fn serialize(&self) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(&self.0)
    }
}

#[derive(Default)]
pub(crate) struct SseProbe {
    line: Vec<u8>,
    event: EventKind,
    data: Vec<u8>,
    data_too_large: bool,
    after_cr: bool,
    read_first_line: bool,
}

#[derive(Default)]
enum EventKind {
    #[default]
    Message,
    Ping,
    Error,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FirstEvent {
    Ready,
    Error,
    RateLimited,
    RetryableError,
}

impl SseProbe {
    pub(crate) fn first_event(&mut self, chunk: &[u8]) -> Option<FirstEvent> {
        for &byte in chunk {
            if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                self.after_cr = byte == b'\r';
                if let Some(event) = self.finish_line() {
                    return Some(event);
                }
            } else {
                self.line.push(byte);
            }
        }
        None
    }

    fn finish_line(&mut self) -> Option<FirstEvent> {
        const MAX_ERROR_DATA: usize = 16 * 1024;
        let mut line = self.line.as_slice();
        if !self.read_first_line {
            self.read_first_line = true;
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if line.is_empty() {
            let first = if (self.data.is_empty() && !self.data_too_large)
                || matches!(self.event, EventKind::Ping)
            {
                None
            } else if matches!(self.event, EventKind::Error) {
                let kind = if self.data_too_large {
                    None
                } else {
                    serde_json::from_slice::<Value>(&self.data)
                        .ok()
                        .and_then(|value| value["error"]["type"].as_str().map(str::to_owned))
                };
                Some(match kind.as_deref() {
                    Some("rate_limit_error") => FirstEvent::RateLimited,
                    Some(
                        "overloaded_error" | "api_error" | "internal_server_error" | "server_error",
                    ) => FirstEvent::RetryableError,
                    _ => FirstEvent::Error,
                })
            } else {
                Some(FirstEvent::Ready)
            };
            self.data.clear();
            self.data_too_large = false;
            self.event = EventKind::Message;
            self.line.clear();
            return first;
        }
        if let Some(colon) = line.iter().position(|&byte| byte == b':') {
            let (field, value) = (&line[..colon], line[colon + 1..].trim_ascii());
            match field {
                b"event" if value.eq_ignore_ascii_case(b"ping") => self.event = EventKind::Ping,
                b"event" if value.eq_ignore_ascii_case(b"error") => self.event = EventKind::Error,
                b"event" => self.event = EventKind::Message,
                b"data" if !value.is_empty() && !self.data_too_large => {
                    if self.data.len() + value.len() + 1 > MAX_ERROR_DATA {
                        self.data_too_large = true;
                    } else {
                        if !self.data.is_empty() {
                            self.data.push(b'\n');
                        }
                        self.data.extend_from_slice(value);
                    }
                }
                _ => {}
            }
        }
        self.line.clear();
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, FirstEvent, SseProbe};

    #[test]
    fn parses_gemini_model_actions_and_rejects_unknown_or_invalid_segments() {
        assert_eq!(
            Endpoint::parse_gemini_action("gemini-2.5-pro:generateContent", true),
            Some((
                "gemini-2.5-pro".into(),
                Endpoint::GeminiGenerateContent { v1beta: true }
            ))
        );
        assert_eq!(
            Endpoint::parse_gemini_action("gemini-2.5-flash:streamGenerateContent", false),
            Some((
                "gemini-2.5-flash".into(),
                Endpoint::GeminiStreamGenerateContent { v1beta: false }
            ))
        );
        assert_eq!(
            Endpoint::parse_gemini_action("gemini-2.5-pro:countTokens", true),
            Some((
                "gemini-2.5-pro".into(),
                Endpoint::GeminiCountTokens { v1beta: true }
            ))
        );
        assert_eq!(
            Endpoint::parse_gemini_action("gemini-2.5-pro:embedContent", true),
            None
        );
        assert_eq!(
            Endpoint::parse_gemini_action(":generateContent", true),
            None
        );
        assert_eq!(
            Endpoint::parse_gemini_action("../bad:generateContent", true),
            None
        );
    }

    #[test]
    fn detects_only_complete_data_events_across_chunks() {
        let mut probe = SseProbe::default();
        assert_eq!(probe.first_event(b"\xef\xbb\xbf: keepalive\r"), None);
        assert_eq!(
            probe.first_event(b"\n\r\nevent: ping\r\ndata: {}\r\n\r"),
            None
        );
        assert_eq!(probe.first_event(b"\ndata: \n\ndata: {"), None);
        assert_eq!(probe.first_event(b"}\r\n"), None);
        assert_eq!(probe.first_event(b"\r\n"), Some(FirstEvent::Ready));
        assert_eq!(
            probe.first_event(
                b"data: {\"error\":{\"type\":\"overloaded_error\"}}\nevent: error\n\n"
            ),
            Some(FirstEvent::RetryableError)
        );
    }
}
