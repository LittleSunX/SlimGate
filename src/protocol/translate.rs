use std::{borrow::Cow, collections::BTreeMap};

use serde_json::{Map, Value, json};

/// Translates an Anthropic `/v1/messages` request JSON into an OpenAI `/v1/chat/completions` JSON body.
pub(crate) fn anthropic_to_openai_chat(
    request: &Value,
    upstream_model: &str,
) -> Result<Value, String> {
    let obj = request
        .as_object()
        .ok_or_else(|| "request body must be a JSON object".to_owned())?;

    let mut messages = Vec::new();

    if let Some(system) = obj.get("system")
        && let Some(text) = extract_system_text(system)
        && !text.is_empty()
    {
        messages.push(json!({ "role": "system", "content": text }));
    }

    if let Some(raw_messages) = obj.get("messages").and_then(Value::as_array) {
        for message in raw_messages {
            translate_anthropic_message(message, &mut messages);
        }
    }

    let mut out = Map::new();
    out.insert("model".into(), Value::String(upstream_model.to_owned()));
    out.insert("messages".into(), Value::Array(messages));

    if let Some(max_tokens) = obj.get("max_tokens").filter(|v| v.is_number()) {
        out.insert("max_tokens".into(), max_tokens.clone());
    }
    if let Some(temperature) = obj.get("temperature").filter(|v| v.is_number()) {
        out.insert("temperature".into(), temperature.clone());
    }
    if let Some(top_p) = obj.get("top_p").filter(|v| v.is_number()) {
        out.insert("top_p".into(), top_p.clone());
    }
    if let Some(stops) = obj
        .get("stop_sequences")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    {
        out.insert("stop".into(), Value::Array(stops.clone()));
    }

    let is_stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    if obj.contains_key("stream") {
        out.insert("stream".into(), Value::Bool(is_stream));
    }
    if is_stream {
        out.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    if let Some(tools) = obj
        .get("tools")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
    {
        let converted: Vec<Value> = tools.iter().filter_map(translate_anthropic_tool).collect();
        if !converted.is_empty() {
            out.insert("tools".into(), Value::Array(converted));
        }
    }

    if let Some(choice) = obj.get("tool_choice")
        && let Some(converted) = translate_anthropic_tool_choice(choice)
    {
        out.insert("tool_choice".into(), converted);
    }

    if supports_reasoning_effort(upstream_model)
        && let Some(effort) = translate_anthropic_reasoning_effort(obj)
    {
        out.insert("reasoning_effort".into(), Value::String(effort.into()));
    }

    Ok(Value::Object(out))
}

fn supports_reasoning_effort(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(lower.as_str());
    lower.contains('/')
        || base == "o1"
        || base.starts_with("o1-")
        || base == "o3"
        || base.starts_with("o3-")
        || base == "o4"
        || base.starts_with("o4-")
        || base.starts_with("gpt-5")
        || base.contains("reasoner")
        || base.contains("thinking")
        || base.contains("qwq")
        || base.starts_with("grok-3-mini")
        || base.contains("-r1")
        || base.ends_with("r1")
}

fn translate_anthropic_reasoning_effort(obj: &Map<String, Value>) -> Option<&'static str> {
    if let Some(effort) = obj
        .get("output_config")
        .and_then(|cfg| cfg.get("effort"))
        .and_then(Value::as_str)
    {
        return match effort {
            "low" => Some("low"),
            "medium" => Some("medium"),
            "high" | "max" => Some("high"),
            _ => None,
        };
    }
    let thinking = obj.get("thinking")?.as_object()?;
    match thinking.get("type").and_then(Value::as_str) {
        Some("enabled") => {
            let budget = thinking
                .get("budget_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(4096);
            if budget <= 2048 {
                Some("low")
            } else if budget <= 10240 {
                Some("medium")
            } else {
                Some("high")
            }
        }
        Some("adaptive") => Some("medium"),
        _ => None,
    }
}

fn extract_reasoning_text(obj: &Value) -> Option<Cow<'_, str>> {
    for key in ["reasoning_content", "reasoning"] {
        if let Some(text) = obj
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(Cow::Borrowed(text));
        }
    }
    let details = obj.get("reasoning_details").and_then(Value::as_array)?;
    let mut joined = String::new();
    for item in details {
        if let Some(text) = item
            .get("text")
            .or_else(|| item.get("summary"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            joined.push_str(text);
        }
    }
    (!joined.is_empty()).then_some(Cow::Owned(joined))
}

fn extract_system_text(system: &Value) -> Option<String> {
    match system {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| {
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        block.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n\n"))
        }
        _ => None,
    }
}

fn translate_anthropic_message(message: &Value, out: &mut Vec<Value>) {
    let Some(role) = message.get("role").and_then(Value::as_str) else {
        return;
    };
    let Some(content) = message.get("content") else {
        return;
    };
    match content {
        Value::String(text) => {
            out.push(json!({ "role": role, "content": text }));
        }
        Value::Array(blocks) => match role {
            "assistant" => translate_assistant_blocks(blocks, out),
            "user" => translate_user_blocks(blocks, out),
            other => {
                let text = join_text_blocks(blocks);
                out.push(json!({ "role": other, "content": text }));
            }
        },
        _ => {}
    }
}

fn translate_assistant_blocks(blocks: &[Value], out: &mut Vec<Value>) {
    let mut texts = Vec::new();
    let mut reasoning_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                if let Some(thinking) = block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    reasoning_parts.push(thinking);
                }
            }
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            Some("tool_use") => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or("call_0");
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let args = block
                    .get("input")
                    .and_then(|v| serde_json::to_string(v).ok())
                    .unwrap_or_else(|| "{}".into());
                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args,
                    }
                }));
            }
            _ => {}
        }
    }

    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("assistant".into()));
    if !reasoning_parts.is_empty() {
        msg.insert(
            "reasoning_content".into(),
            Value::String(reasoning_parts.join("\n")),
        );
    }
    let text = texts.join("");
    if !text.is_empty() || tool_calls.is_empty() {
        msg.insert("content".into(), Value::String(text));
    } else {
        msg.insert("content".into(), Value::Null);
    }
    if !tool_calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    out.push(Value::Object(msg));
}

fn translate_user_blocks(blocks: &[Value], out: &mut Vec<Value>) {
    let mut user_parts = Vec::new();
    let mut has_non_text = false;

    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_result") => {
                let id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("call_0");
                let text = match block.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(inner)) => join_text_blocks(inner),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": text,
                }));
            }
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    user_parts.push(json!({ "type": "text", "text": text }));
                }
            }
            Some("image") => {
                if let Some(source) = block.get("source")
                    && source.get("type").and_then(Value::as_str) == Some("base64")
                    && let (Some(media_type), Some(data)) = (
                        source.get("media_type").and_then(Value::as_str),
                        source.get("data").and_then(Value::as_str),
                    )
                {
                    has_non_text = true;
                    user_parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{media_type};base64,{data}")
                        }
                    }));
                }
            }
            _ => {}
        }
    }

    if !user_parts.is_empty() {
        if has_non_text {
            out.push(json!({ "role": "user", "content": user_parts }));
        } else {
            let text = user_parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            out.push(json!({ "role": "user", "content": text }));
        }
    }
}

fn join_text_blocks(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter_map(|block| {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                block.get("text").and_then(Value::as_str)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn translate_anthropic_tool(tool: &Value) -> Option<Value> {
    let name = tool.get("name").and_then(Value::as_str)?;
    let mut function = Map::new();
    function.insert("name".into(), Value::String(name.to_owned()));
    if let Some(description) = tool.get("description").and_then(Value::as_str) {
        function.insert("description".into(), Value::String(description.to_owned()));
    }
    if let Some(schema) = tool.get("input_schema") {
        function.insert("parameters".into(), schema.clone());
    } else {
        function.insert(
            "parameters".into(),
            json!({ "type": "object", "properties": {} }),
        );
    }
    Some(json!({ "type": "function", "function": Value::Object(function) }))
}

fn translate_anthropic_tool_choice(choice: &Value) -> Option<Value> {
    match choice.get("type").and_then(Value::as_str)? {
        "auto" => Some(Value::String("auto".into())),
        "any" => Some(Value::String("required".into())),
        "none" => Some(Value::String("none".into())),
        "tool" => {
            let name = choice.get("name").and_then(Value::as_str)?;
            Some(json!({
                "type": "function",
                "function": { "name": name }
            }))
        }
        _ => None,
    }
}

/// Translates a non-streaming OpenAI Chat Completions JSON response into an Anthropic Messages JSON response.
pub(crate) fn openai_chat_to_anthropic_response(
    body: &[u8],
    client_model: &str,
) -> Result<Vec<u8>, String> {
    let raw: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let id = normalize_message_id(raw.get("id").and_then(Value::as_str));
    let choice = raw
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first());

    let mut content = Vec::new();
    let mut has_tool_use = false;

    if let Some(message) = choice.and_then(|c| c.get("message")) {
        if let Some(reasoning) = extract_reasoning_text(message) {
            content.push(json!({ "type": "thinking", "thinking": reasoning }));
        }
        match message.get("content") {
            Some(Value::String(text)) if !text.is_empty() => {
                content.push(json!({ "type": "text", "text": text }));
            }
            Some(Value::Array(parts)) => {
                let text = join_text_blocks(parts);
                if !text.is_empty() {
                    content.push(json!({ "type": "text", "text": text }));
                }
            }
            _ => {}
        }
        if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
            for (idx, call) in tool_calls.iter().enumerate() {
                let call_id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("toolu_{idx}"));
                let function = call.get("function").unwrap_or(call);
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let input = parse_tool_arguments(function.get("arguments"));
                has_tool_use = true;
                content.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": input,
                }));
            }
        }
    }

    let finish_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str);
    let stop_reason = map_finish_reason(finish_reason, has_tool_use);
    let usage = translate_openai_usage(raw.get("usage"));

    let response = json!({
        "id": id,
        "type": "message",
        "role": "assistant",
        "model": client_model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": usage,
    });
    serde_json::to_vec(&response).map_err(|e| e.to_string())
}

/// Translates an OpenAI JSON error response body into an Anthropic error envelope if recognizable.
pub(crate) fn openai_error_to_anthropic(body: &[u8]) -> Option<Vec<u8>> {
    let raw: Value = serde_json::from_slice(body).ok()?;
    let error = raw.get("error")?;
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Upstream error");
    let kind = match error.get("type").and_then(Value::as_str) {
        Some("invalid_request_error") => "invalid_request_error",
        Some("authentication_error") => "authentication_error",
        Some("permission_error") => "permission_error",
        Some("not_found_error") => "not_found_error",
        Some("rate_limit_error" | "tokens" | "requests") => "rate_limit_error",
        _ => "api_error",
    };
    serde_json::to_vec(&json!({
        "type": "error",
        "error": {
            "type": kind,
            "message": message,
        }
    }))
    .ok()
}

fn normalize_message_id(id: Option<&str>) -> String {
    match id {
        Some(raw) if raw.starts_with("msg_") => raw.to_owned(),
        Some(raw) if !raw.is_empty() => format!("msg_{raw}"),
        _ => "msg_slim".into(),
    }
}

fn parse_tool_arguments(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                json!({})
            } else {
                serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "raw": raw }))
            }
        }
        _ => json!({}),
    }
}

fn map_finish_reason(reason: Option<&str>, has_tool_use: bool) -> &'static str {
    match reason {
        Some("tool_calls" | "function_call") => "tool_use",
        Some("length") => "max_tokens",
        Some("stop" | "content_filter") => {
            if has_tool_use {
                "tool_use"
            } else {
                "end_turn"
            }
        }
        _ => {
            if has_tool_use {
                "tool_use"
            } else {
                "end_turn"
            }
        }
    }
}

fn translate_openai_usage(usage: Option<&Value>) -> Value {
    let Some(usage) = usage else {
        return json!({ "input_tokens": 0, "output_tokens": 0 });
    };
    let prompt = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .or_else(|| usage.get("prompt_cache_hit_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let input = prompt.saturating_sub(cached);
    if cached > 0 {
        json!({
            "input_tokens": input,
            "output_tokens": output,
            "cache_read_input_tokens": cached,
        })
    } else {
        json!({
            "input_tokens": input,
            "output_tokens": output,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OpenBlock {
    Thinking(usize),
    Text(usize),
    Tool {
        anthropic_index: usize,
        openai_index: usize,
    },
}

/// Incremental SSE stream translator converting OpenAI Chat Completions chunks to Anthropic Messages SSE.
pub(crate) struct OpenAiToAnthropicSseTranslator {
    client_model: String,
    line_buf: Vec<u8>,
    data_buf: Vec<u8>,
    after_cr: bool,
    read_first_line: bool,
    started: bool,
    finished: bool,
    next_block_index: usize,
    open_block: Option<OpenBlock>,
    tool_blocks: BTreeMap<usize, usize>,
    has_tool_use: bool,
    finish_reason: Option<String>,
    usage: Option<Value>,
}

impl OpenAiToAnthropicSseTranslator {
    pub(crate) fn new(client_model: String) -> Self {
        Self {
            client_model,
            line_buf: Vec::new(),
            data_buf: Vec::new(),
            after_cr: false,
            read_first_line: false,
            started: false,
            finished: false,
            next_block_index: 0,
            open_block: None,
            tool_blocks: BTreeMap::new(),
            has_tool_use: false,
            finish_reason: None,
            usage: None,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for &byte in chunk {
            if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                self.after_cr = byte == b'\r';
                self.finish_line(&mut out);
            } else {
                self.line_buf.push(byte);
            }
        }
        out
    }

    pub(crate) fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.line_buf.is_empty() {
            self.finish_line(&mut out);
        }
        if !self.data_buf.is_empty() {
            self.flush_event(&mut out);
        }
        if self.started && !self.finished {
            self.emit_terminal(&mut out);
        }
        out
    }

    fn finish_line(&mut self, out: &mut Vec<u8>) {
        let mut line = self.line_buf.as_slice();
        if !self.read_first_line {
            self.read_first_line = true;
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if line.is_empty() {
            if !self.data_buf.is_empty() {
                self.flush_event(out);
            }
        } else if let Some(rest) = line.strip_prefix(b"data:") {
            let value = rest.strip_prefix(b" ").unwrap_or(rest);
            if !self.data_buf.is_empty() {
                self.data_buf.push(b'\n');
            }
            self.data_buf.extend_from_slice(value);
        }
        self.line_buf.clear();
    }

    fn flush_event(&mut self, out: &mut Vec<u8>) {
        let payload = std::mem::take(&mut self.data_buf);
        let trimmed = payload.trim_ascii();
        if trimmed.is_empty() || self.finished {
            return;
        }
        if trimmed == b"[DONE]" {
            if !self.started {
                self.emit_message_start(None, out);
            }
            self.emit_terminal(out);
            return;
        }
        let Ok(event) = serde_json::from_slice::<Value>(trimmed) else {
            return;
        };

        if let Some(usage) = event.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(usage.clone());
        }

        if !self.started {
            self.emit_message_start(event.get("id").and_then(Value::as_str), out);
        }

        let Some(choice) = event
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return;
        };

        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_owned());
        }

        let Some(delta) = choice.get("delta") else {
            return;
        };

        if let Some(reasoning) = extract_reasoning_text(delta) {
            let index = match self.open_block {
                Some(OpenBlock::Thinking(idx)) => idx,
                _ => {
                    self.close_open_block(out);
                    let idx = self.next_block_index;
                    self.next_block_index += 1;
                    self.open_block = Some(OpenBlock::Thinking(idx));
                    emit_sse(
                        out,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "thinking", "thinking": "" }
                        }),
                    );
                    idx
                }
            };
            emit_sse(
                out,
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "thinking_delta", "thinking": reasoning }
                }),
            );
        }

        if let Some(text) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let index = match self.open_block {
                Some(OpenBlock::Text(idx)) => idx,
                _ => {
                    self.close_open_block(out);
                    let idx = self.next_block_index;
                    self.next_block_index += 1;
                    self.open_block = Some(OpenBlock::Text(idx));
                    emit_sse(
                        out,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "text", "text": "" }
                        }),
                    );
                    idx
                }
            };
            emit_sse(
                out,
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "text_delta", "text": text }
                }),
            );
        }

        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in tool_calls {
                let openai_idx = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let anthropic_idx = if let Some(&existing) = self.tool_blocks.get(&openai_idx) {
                    existing
                } else {
                    self.close_open_block(out);
                    let idx = self.next_block_index;
                    self.next_block_index += 1;
                    self.tool_blocks.insert(openai_idx, idx);
                    self.open_block = Some(OpenBlock::Tool {
                        anthropic_index: idx,
                        openai_index: openai_idx,
                    });
                    self.has_tool_use = true;
                    let call_id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("toolu_{openai_idx}"));
                    let name = call
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    emit_sse(
                        out,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": {
                                "type": "tool_use",
                                "id": call_id,
                                "name": name,
                                "input": {}
                            }
                        }),
                    );
                    idx
                };
                if let Some(partial) = call
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    emit_sse(
                        out,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": anthropic_idx,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": partial
                            }
                        }),
                    );
                }
            }
        }
    }

    fn emit_message_start(&mut self, raw_id: Option<&str>, out: &mut Vec<u8>) {
        self.started = true;
        let id = normalize_message_id(raw_id);
        emit_sse(
            out,
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.client_model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": { "input_tokens": 0, "output_tokens": 0 }
                }
            }),
        );
    }

    fn close_open_block(&mut self, out: &mut Vec<u8>) {
        let Some(block) = self.open_block.take() else {
            return;
        };
        let index = match block {
            OpenBlock::Thinking(idx)
            | OpenBlock::Text(idx)
            | OpenBlock::Tool {
                anthropic_index: idx,
                ..
            } => idx,
        };
        emit_sse(
            out,
            "content_block_stop",
            &json!({
                "type": "content_block_stop",
                "index": index
            }),
        );
    }

    fn emit_terminal(&mut self, out: &mut Vec<u8>) {
        self.finished = true;
        self.close_open_block(out);
        let stop_reason = map_finish_reason(self.finish_reason.as_deref(), self.has_tool_use);
        let usage = translate_openai_usage(self.usage.as_ref());
        emit_sse(
            out,
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": null
                },
                "usage": usage
            }),
        );
        emit_sse(out, "message_stop", &json!({ "type": "message_stop" }));
    }
}

fn emit_sse(out: &mut Vec<u8>, event: &str, data: &Value) {
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    if let Ok(encoded) = serde_json::to_vec(data) {
        out.extend_from_slice(&encoded);
    }
    out.extend_from_slice(b"\n\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_anthropic_messages_tools_and_tool_results_to_openai_chat() {
        let request = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "stream": true,
            "system": [{"type": "text", "text": "You are a coding assistant."}],
            "tools": [{
                "name": "Bash",
                "description": "Run a shell command",
                "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}
            }],
            "tool_choice": {"type": "any"},
            "messages": [
                {"role": "user", "content": "Run tests"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Running cargo test."},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "cargo test"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"},
                    {"type": "text", "text": "Summarize."}
                ]}
            ]
        });

        let translated = anthropic_to_openai_chat(&request, "deepseek-v4-pro").unwrap();
        assert_eq!(translated["model"], "deepseek-v4-pro");
        assert_eq!(translated["stream"], true);
        assert_eq!(translated["stream_options"]["include_usage"], true);
        assert_eq!(translated["tool_choice"], "required");
        assert_eq!(translated["tools"][0]["function"]["name"], "Bash");
        let messages = translated["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "toolu_1");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "toolu_1");
        assert_eq!(messages[4]["role"], "user");
        assert_eq!(messages[4]["content"], "Summarize.");
    }

    #[test]
    fn translates_openai_non_streaming_and_sse_tool_calls_to_anthropic() {
        let openai_json = json!({
            "id": "chatcmpl-123",
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": "Checking files.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "Grep", "arguments": "{\"pattern\":\"Router\"}" }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 45,
                "prompt_cache_hit_tokens": 600
            }
        });
        let translated_bytes = openai_chat_to_anthropic_response(
            &serde_json::to_vec(&openai_json).unwrap(),
            "claude-sonnet-4-6",
        )
        .unwrap();
        let translated: Value = serde_json::from_slice(&translated_bytes).unwrap();
        assert_eq!(translated["id"], "msg_chatcmpl-123");
        assert_eq!(translated["stop_reason"], "tool_use");
        assert_eq!(translated["content"][0]["text"], "Checking files.");
        assert_eq!(translated["content"][1]["type"], "tool_use");
        assert_eq!(translated["content"][1]["input"]["pattern"], "Router");
        assert_eq!(translated["usage"]["input_tokens"], 400);
        assert_eq!(translated["usage"]["cache_read_input_tokens"], 600);
        assert_eq!(translated["usage"]["output_tokens"], 45);

        let mut sse = OpenAiToAnthropicSseTranslator::new("claude-sonnet-4-6".into());
        let mut combined = Vec::new();
        for chunk in [
            b"data: {\"id\":\"chatcmpl-9\",\"choices\":[{\"delta\":{\"content\":\"Hi \"}}]}\n\n".as_slice(),
            b"data: {\"id\":\"chatcmpl-9\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\"\"}}]}}]}\n\n".as_slice(),
            b"data: {\"id\":\"chatcmpl-9\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"a.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n".as_slice(),
            b"data: {\"id\":\"chatcmpl-9\",\"choices\":[],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":18}}\n\ndata: [DONE]\n\n".as_slice(),
        ] {
            combined.extend_from_slice(&sse.push(chunk));
        }
        combined.extend_from_slice(&sse.finish());
        let text = String::from_utf8(combined).unwrap();
        assert!(text.contains("event: message_start"), "{text}");
        assert!(text.contains("\"text_delta\""), "{text}");
        assert!(text.contains("\"type\":\"tool_use\""), "{text}");
        assert!(text.contains("\"input_json_delta\""), "{text}");
        assert!(text.contains("\"stop_reason\":\"tool_use\""), "{text}");
        assert!(text.contains("event: message_stop"), "{text}");
    }

    #[test]
    fn translates_thinking_blocks_and_reasoning_variants_both_ways() {
        let req = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 2048,
            "thinking": { "type": "enabled", "budget_tokens": 12000 },
            "messages": [
                {"role": "user", "content": "Inspect main.rs"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "Need to open src/main.rs first."},
                    {"type": "tool_use", "id": "toolu_r1", "name": "Read", "input": {"path": "src/main.rs"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_r1", "content": "fn main() {}"}
                ]}
            ]
        });

        let to_reasoner = anthropic_to_openai_chat(&req, "deepseek-reasoner").unwrap();
        assert_eq!(to_reasoner["reasoning_effort"], "high");
        assert_eq!(
            to_reasoner["messages"][1]["reasoning_content"],
            "Need to open src/main.rs first."
        );

        let to_chat = anthropic_to_openai_chat(&req, "gpt-4o").unwrap();
        assert!(to_chat.get("reasoning_effort").is_none());
        assert_eq!(
            to_chat["messages"][1]["reasoning_content"],
            "Need to open src/main.rs first."
        );

        let openrouter_non_stream = json!({
            "id": "or-1",
            "choices": [{
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "reasoning": "Step 1: check config.",
                    "content": "All set."
                }
            }],
            "usage": { "prompt_tokens": 100, "completion_tokens": 30 }
        });
        let translated: Value = serde_json::from_slice(
            &openai_chat_to_anthropic_response(
                &serde_json::to_vec(&openrouter_non_stream).unwrap(),
                "claude-sonnet-4-6",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(translated["content"][0]["type"], "thinking");
        assert_eq!(
            translated["content"][0]["thinking"],
            "Step 1: check config."
        );
        assert_eq!(translated["content"][1]["type"], "text");
        assert_eq!(translated["content"][1]["text"], "All set.");

        let mut sse = OpenAiToAnthropicSseTranslator::new("claude-sonnet-4-6".into());
        let mut combined = Vec::new();
        for chunk in [
            b"data: {\"id\":\"or-2\",\"choices\":[{\"delta\":{\"reasoning\":\"Thinking... \"}}]}\n\n".as_slice(),
            b"data: {\"id\":\"or-2\",\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"Done.\"}]}}]}\n\n".as_slice(),
            b"data: {\"id\":\"or-2\",\"choices\":[{\"delta\":{\"content\":\"Answer.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".as_slice(),
        ] {
            combined.extend_from_slice(&sse.push(chunk));
        }
        combined.extend_from_slice(&sse.finish());
        let text = String::from_utf8(combined).unwrap();
        assert!(text.contains("\"type\":\"thinking\""), "{text}");
        assert!(text.contains("\"thinking\":\"Thinking... \""), "{text}");
        assert!(text.contains("\"type\":\"thinking_delta\""), "{text}");
        assert!(text.contains("\"thinking\":\"Done.\""), "{text}");
        assert!(text.contains("\"type\":\"text_delta\""), "{text}");
        assert!(text.contains("\"text\":\"Answer.\""), "{text}");
    }
}
