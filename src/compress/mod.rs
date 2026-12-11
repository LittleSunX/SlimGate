mod rules;
mod store;
#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use lru::LruCache;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{Compression, Protocol, Storage};

use rules::BuiltinRule;
use store::SnapshotStore;

pub const RULE_NAMES: &[&str] = &[
    "strip_ansi",
    "collapse_test_pass",
    "collapse_build_logs",
    "compact_lint_diagnostics",
    "filter_lockfile_diff",
    "compact_search_results",
    "collapse_repeated_lines",
    "filter_directory_tree",
    "compact_mcp_json",
    "truncate_json_array",
    "head_tail_truncate",
];

// Change the format version when an implementation change can affect output bytes.
const CACHE_VERSION: &str = "slim-compression-v6";
const MAX_CACHE_VALUE_BYTES: usize = 16 * 1024;
const MAX_COMMAND_CONTEXT_CHARS: usize = 512;

type DigestKey = [u8; 32];

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CompressionStats {
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub changed_blocks: u64,
    pub blob_paths: Vec<PathBuf>,
}

impl CompressionStats {
    pub fn estimated_tokens_saved(&self) -> u64 {
        self.original_bytes.saturating_sub(self.compressed_bytes) / 4
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ToolCallContext {
    pub tool_name: Option<String>,
    pub command: Option<String>,
}

pub struct RuleContext<'a> {
    pub max_chars: usize,
    pub structured_min_chars: usize,
    pub blob_path: Option<&'a Path>,
    pub tool_name: Option<&'a str>,
    pub command: Option<&'a str>,
}

impl RuleContext<'_> {
    pub fn is_file_read(&self) -> bool {
        let Some(name) = self.tool_name else {
            return false;
        };
        let lower = name.trim().to_ascii_lowercase();
        let leaf = lower
            .rsplit_once("__")
            .or_else(|| lower.rsplit_once(':'))
            .or_else(|| lower.rsplit_once('/'))
            .map_or(lower.as_str(), |(_, tail)| tail);
        matches!(
            leaf,
            "read"
                | "read_file"
                | "read_file_content"
                | "view_file"
                | "get_file_contents"
                | "file_read"
                | "cat"
        )
    }

    pub fn is_mcp_tool(&self) -> bool {
        let Some(name) = self.tool_name else {
            return false;
        };
        let lower = name.trim().to_ascii_lowercase();
        lower.starts_with("mcp__")
            || lower.starts_with("mcp_")
            || lower.starts_with("mcp:")
            || lower.contains("__")
    }

    pub fn is_search_tool(&self) -> bool {
        if let Some(name) = self.tool_name {
            let lower = name.trim().to_ascii_lowercase();
            let leaf = lower
                .rsplit_once("__")
                .or_else(|| lower.rsplit_once(':'))
                .or_else(|| lower.rsplit_once('/'))
                .map_or(lower.as_str(), |(_, tail)| tail);
            if matches!(
                leaf,
                "grep"
                    | "glob"
                    | "grep_search"
                    | "find_by_name"
                    | "find_files"
                    | "search_files"
                    | "list_files"
                    | "list_dir"
                    | "list_directory"
                    | "search_file_content"
                    | "ripgrep"
                    | "rg"
                    | "fd"
            ) {
                return true;
            }
        }
        self.command_program().is_some_and(|program| {
            matches!(
                program,
                "rg" | "grep" | "egrep" | "fgrep" | "fd" | "find" | "ag" | "ack"
            ) || self.command_has_subcommand("git", &["grep", "ls-files"])
        })
    }

    pub fn is_build_command(&self) -> bool {
        let Some(command) = self.command else {
            return false;
        };
        let lower = command.to_ascii_lowercase();
        if let Some(program) = self.command_program()
            && matches!(
                program,
                "cargo"
                    | "npm"
                    | "pnpm"
                    | "yarn"
                    | "bun"
                    | "pip"
                    | "pip3"
                    | "uv"
                    | "poetry"
                    | "docker"
                    | "podman"
                    | "make"
                    | "cmake"
                    | "gradle"
                    | "mvn"
                    | "rustc"
                    | "tsc"
            )
        {
            return true;
        }
        [
            "cargo build",
            "cargo check",
            "cargo test",
            "cargo clippy",
            "cargo fetch",
            "cargo install",
            "npm install",
            "npm ci",
            "npm run build",
            "pnpm install",
            "pnpm add",
            "pnpm build",
            "yarn install",
            "pip install",
            "pip3 install",
            "uv pip",
            "uv sync",
            "poetry install",
            "docker build",
            "docker compose build",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }

    fn command_program(&self) -> Option<&str> {
        let command = self.command?.trim();
        for token in command.split_whitespace() {
            if token.contains('=') && !token.starts_with('-') && !token.contains('/') {
                continue;
            }
            let base = token
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(token)
                .trim_matches(['"', '\'']);
            let base = base.strip_suffix(".exe").unwrap_or(base);
            let base = base.strip_suffix(".cmd").unwrap_or(base);
            if !base.is_empty() {
                return Some(base);
            }
        }
        None
    }

    fn command_has_subcommand(&self, tool: &str, subcommands: &[&str]) -> bool {
        let Some(command) = self.command else {
            return false;
        };
        let mut tokens = command.split_whitespace().skip_while(|token| {
            token.contains('=') && !token.starts_with('-') && !token.contains('/')
        });
        let Some(first) = tokens.next() else {
            return false;
        };
        let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
        if !base.eq_ignore_ascii_case(tool) {
            return false;
        }
        tokens.any(|token| {
            subcommands
                .iter()
                .any(|sub| token.eq_ignore_ascii_case(sub))
        })
    }
}

pub trait CompressionRule {
    fn apply(&self, input: &str, context: &RuleContext<'_>) -> Option<String>;
}

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct RuleTrace {
    pub rule: &'static str,
    pub before_bytes: usize,
    pub after_bytes: usize,
    pub saved_bytes: usize,
}

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct CompressionDebugReport {
    pub original_bytes: usize,
    pub compressed_bytes: usize,
    pub original_chars: usize,
    pub compressed_chars: usize,
    pub saved_bytes: usize,
    pub estimated_tokens_saved: u64,
    pub changed: bool,
    pub tool_name: Option<String>,
    pub command: Option<String>,
    pub rules: Vec<RuleTrace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct RequestBlockReport {
    pub call_id: String,
    #[serde(flatten)]
    pub report: CompressionDebugReport,
}

#[derive(Clone, Debug, Serialize, Eq, PartialEq)]
pub struct RequestDebugReport {
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub saved_bytes: u64,
    pub estimated_tokens_saved: u64,
    pub changed_blocks: u64,
    pub blocks: Vec<RequestBlockReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
}

/// Inspect compression behavior for a single tool-output text without writing cache or blob files.
pub fn inspect_text(
    input: &str,
    settings: &Compression,
    tool_context: &ToolCallContext,
    include_output: bool,
) -> CompressionDebugReport {
    let original_bytes = input.len();
    let original_chars = input.chars().count();
    let mut report = CompressionDebugReport {
        original_bytes,
        compressed_bytes: original_bytes,
        original_chars,
        compressed_chars: original_chars,
        saved_bytes: 0,
        estimated_tokens_saved: 0,
        changed: false,
        tool_name: tool_context.tool_name.clone(),
        command: tool_context.command.clone(),
        rules: Vec::new(),
        output: include_output.then(|| input.to_owned()),
    };
    if !settings.enabled || settings.should_skip_tool(tool_context.tool_name.as_deref()) {
        return report;
    }

    let pipeline = Pipeline::new(settings, Path::new(""));
    let Some(entry_threshold) = pipeline.entry_threshold() else {
        return report;
    };
    if original_bytes <= entry_threshold || original_chars <= entry_threshold {
        return report;
    }

    let context = RuleContext {
        max_chars: pipeline.max_chars,
        structured_min_chars: pipeline.structured_min_chars,
        blob_path: None,
        tool_name: tool_context.tool_name.as_deref(),
        command: tool_context.command.as_deref(),
    };
    let mut current = Cow::Borrowed(input);
    for rule in &pipeline.rules {
        if !should_run_rule(*rule, &current, &context) {
            continue;
        }
        let Some(output) = rule.apply(&current, &context) else {
            continue;
        };
        if output.len() >= current.len() {
            continue;
        }
        let before_bytes = current.len();
        let after_bytes = output.len();
        report.rules.push(RuleTrace {
            rule: rule.name(),
            before_bytes,
            after_bytes,
            saved_bytes: before_bytes - after_bytes,
        });
        current = Cow::Owned(output);
    }

    if let Cow::Owned(output) = current {
        report.compressed_bytes = output.len();
        report.compressed_chars = output.chars().count();
        report.saved_bytes = original_bytes.saturating_sub(report.compressed_bytes);
        report.estimated_tokens_saved = (report.saved_bytes / 4) as u64;
        report.changed = true;
        if include_output {
            report.output = Some(output);
        }
    }
    report
}

/// Inspect compression behavior across all tool results in an Anthropic or OpenAI JSON request.
pub fn inspect_request(
    request: &Value,
    protocol: Protocol,
    settings: &Compression,
    include_output: bool,
) -> RequestDebugReport {
    let mut cloned = request.clone();
    let contexts = collect_tool_contexts(&cloned, protocol);
    let mut blocks = Vec::new();
    let mut original_bytes = 0u64;
    let mut compressed_bytes = 0u64;
    let mut changed_blocks = 0u64;

    visit_tool_text(&mut cloned, protocol, |id, value| {
        let Some(original) = value.as_str() else {
            return;
        };
        let tool_context = contexts.get(id).cloned().unwrap_or_default();
        let block_report = inspect_text(original, settings, &tool_context, include_output);
        original_bytes += block_report.original_bytes as u64;
        compressed_bytes += block_report.compressed_bytes as u64;
        if block_report.changed {
            changed_blocks += 1;
            if let Some(ref rewritten) = block_report.output {
                *value = Value::String(rewritten.clone());
            }
        }
        blocks.push(RequestBlockReport {
            call_id: id.to_owned(),
            report: CompressionDebugReport {
                output: None,
                ..block_report
            },
        });
    });

    let saved_bytes = original_bytes.saturating_sub(compressed_bytes);
    RequestDebugReport {
        original_bytes,
        compressed_bytes,
        saved_bytes,
        estimated_tokens_saved: saved_bytes / 4,
        changed_blocks,
        blocks,
        output: include_output.then_some(cloned),
    }
}

#[derive(Clone)]
struct CachedOutput {
    text: Arc<str>,
    requires_snapshot: bool,
}

type Cache = LruCache<DigestKey, Option<CachedOutput>>;

pub struct Compressor {
    store: SnapshotStore,
    memory: Mutex<Cache>,
}

impl Compressor {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        let data_dir = std::path::absolute(&data_dir).unwrap_or(data_dir);
        Self {
            store: SnapshotStore::new(data_dir),
            memory: Mutex::new(Cache::new(NonZeroUsize::new(128).unwrap())),
        }
    }

    pub fn compress(
        &self,
        request: &mut Value,
        protocol: Protocol,
        settings: &Compression,
    ) -> CompressionStats {
        self.compress_with_storage(request, protocol, settings, &Storage::default())
    }

    pub fn maintain_storage(&self, storage: &Storage) {
        self.store.maintain(storage);
    }

    pub fn compress_with_storage(
        &self,
        request: &mut Value,
        protocol: Protocol,
        settings: &Compression,
        storage: &Storage,
    ) -> CompressionStats {
        let mut stats = CompressionStats::default();
        if !settings.enabled {
            return stats;
        }

        let pipeline = Pipeline::new(settings, self.store.data_dir());
        let contexts = collect_tool_contexts(request, protocol);
        let empty = ToolCallContext::default();
        visit_tool_text(request, protocol, |id, value| {
            let Some(original) = value.as_str() else {
                return;
            };
            let tool_context = contexts.get(id).unwrap_or(&empty);
            stats.original_bytes += original.len() as u64;
            if let Some((rewritten, blob_path)) =
                self.rewrite(id, original, tool_context, &pipeline, storage)
            {
                stats.compressed_bytes += rewritten.len() as u64;
                stats.changed_blocks += 1;
                if let Some(path) = blob_path
                    && !stats.blob_paths.contains(&path)
                {
                    stats.blob_paths.push(path);
                }
                *value = Value::String(rewritten.to_string());
            } else {
                stats.compressed_bytes += original.len() as u64;
            }
        });
        stats
    }

    fn rewrite(
        &self,
        id: &str,
        input: &str,
        tool_context: &ToolCallContext,
        pipeline: &Pipeline,
        storage: &Storage,
    ) -> Option<(Arc<str>, Option<PathBuf>)> {
        if pipeline.should_skip_tool(tool_context.tool_name.as_deref()) {
            return None;
        }
        let entry_threshold = pipeline.entry_threshold()?;
        if input.len() <= entry_threshold || input.chars().nth(entry_threshold).is_none() {
            return None;
        }

        let original_hash = Sha256::digest(input.as_bytes());
        let mut hash = Sha256::new();
        hash.update(pipeline.signature);
        hash.update(original_hash);
        hash_optional(&mut hash, Some(id));
        hash_optional(&mut hash, tool_context.tool_name.as_deref());
        hash_optional(&mut hash, tool_context.command.as_deref());
        let key = hash.finalize().into();

        let blob_path = pipeline
            .save_overflow_blobs
            .then(|| self.store.blob_path(&original_hash));
        let available = |cached: &CachedOutput| {
            cached.text.len() < input.len()
                && (!cached.requires_snapshot
                    || blob_path
                        .as_ref()
                        .is_some_and(|path| self.store.has_snapshot(path, storage)))
        };
        let memory_hit = self.memory.lock().get(&key).cloned();
        match memory_hit {
            Some(Some(cached)) if available(&cached) => {
                let used_blob = if cached.requires_snapshot {
                    blob_path.clone()
                } else {
                    None
                };
                return Some((cached.text, used_blob));
            }
            Some(None) => return None,
            _ => {}
        }

        if let Some(cached) = self.store.read_cache(&key, storage).filter(available) {
            let output = Arc::clone(&cached.text);
            let used_blob = if cached.requires_snapshot {
                blob_path.clone()
            } else {
                None
            };
            self.memory.lock().put(key, Some(cached));
            return Some((output, used_blob));
        }

        let context = RuleContext {
            max_chars: pipeline.max_chars,
            structured_min_chars: pipeline.structured_min_chars,
            blob_path: blob_path.as_deref(),
            tool_name: tool_context.tool_name.as_deref(),
            command: tool_context.command.as_deref(),
        };
        let mut current = Cow::Borrowed(input);
        let mut requires_snapshot = false;
        let mut cacheable = true;

        for rule in &pipeline.rules {
            if !should_run_rule(*rule, &current, &context) {
                continue;
            }
            let Some(output) = rule.apply(&current, &context) else {
                continue;
            };
            if output.len() >= current.len() {
                continue;
            }
            if *rule == BuiltinRule::HeadTailTruncate
                && let Some(path) = &blob_path
            {
                if let Err(error) = self.store.save_snapshot(path, input.as_bytes(), storage) {
                    tracing::warn!(%error, "Could not save the original tool output");
                    cacheable = false;
                    continue;
                }
                requires_snapshot = true;
            }
            current = Cow::Owned(output);
        }

        let Cow::Owned(output) = current else {
            if cacheable {
                self.memory.lock().put(key, None);
            }
            return None;
        };
        let text = Arc::<str>::from(output);
        if cacheable && text.len() <= MAX_CACHE_VALUE_BYTES {
            let cached = CachedOutput {
                text: Arc::clone(&text),
                requires_snapshot,
            };
            if let Err(error) = self.store.write_cache(&key, &cached, storage) {
                tracing::debug!(%error, "Could not persist the compression cache entry");
            }
            self.memory.lock().put(key, Some(cached));
        }
        let used_blob = if requires_snapshot { blob_path } else { None };
        Some((text, used_blob))
    }
}

fn should_run_rule(rule: BuiltinRule, current: &str, context: &RuleContext<'_>) -> bool {
    if rule.is_fallback() {
        return current.len() > context.max_chars
            && current.chars().nth(context.max_chars).is_some();
    }
    if context.is_file_read() && rule.skip_for_file_read() {
        return false;
    }
    true
}

fn hash_optional(hash: &mut Sha256, value: Option<&str>) {
    match value {
        Some(text) => {
            hash.update([1]);
            hash.update((text.len() as u64).to_be_bytes());
            hash.update(text.as_bytes());
        }
        None => hash.update([0]),
    }
}

struct Pipeline {
    signature: DigestKey,
    max_chars: usize,
    structured_min_chars: usize,
    save_overflow_blobs: bool,
    rules: Vec<BuiltinRule>,
    skip_tools: Vec<String>,
}

impl Pipeline {
    fn new(settings: &Compression, data_dir: &Path) -> Self {
        let structured_min_chars = settings.effective_structured_min_chars();
        let mut hash = Sha256::new();
        hash.update(CACHE_VERSION.as_bytes());
        hash.update((settings.min_chars as u64).to_be_bytes());
        hash.update((structured_min_chars as u64).to_be_bytes());
        hash.update([u8::from(settings.save_overflow_blobs)]);
        let rules = settings
            .rules
            .iter()
            .filter_map(|name| {
                let rule = BuiltinRule::from_name(name)?;
                hash.update([rule as u8]);
                Some(rule)
            })
            .collect::<Vec<_>>();
        let skip_tools: Vec<String> = settings
            .skip_tools
            .iter()
            .map(|pattern| pattern.trim().to_ascii_lowercase())
            .filter(|pattern| !pattern.is_empty())
            .collect();
        hash.update((skip_tools.len() as u64).to_be_bytes());
        for pattern in &skip_tools {
            hash.update((pattern.len() as u64).to_be_bytes());
            hash.update(pattern.as_bytes());
        }
        if settings.save_overflow_blobs {
            hash.update([u8::MAX]);
            hash.update(data_dir.as_os_str().as_encoded_bytes());
        }
        Self {
            signature: hash.finalize().into(),
            max_chars: settings.min_chars,
            structured_min_chars,
            save_overflow_blobs: settings.save_overflow_blobs
                && rules.contains(&BuiltinRule::HeadTailTruncate),
            rules,
            skip_tools,
        }
    }

    fn should_skip_tool(&self, tool_name: Option<&str>) -> bool {
        let Some(name) = tool_name.map(str::trim).filter(|n| !n.is_empty()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        let leaf = lower
            .rsplit_once("__")
            .or_else(|| lower.rsplit_once(':'))
            .or_else(|| lower.rsplit_once('/'))
            .map_or(lower.as_str(), |(_, tail)| tail);
        self.skip_tools.iter().any(|pat| {
            if pat.contains("__") || pat.contains(':') || pat.contains('/') {
                crate::config::glob_matches(pat, &lower)
            } else {
                crate::config::glob_matches(pat, &lower) || crate::config::glob_matches(pat, leaf)
            }
        })
    }

    fn entry_threshold(&self) -> Option<usize> {
        if self.rules.is_empty() {
            return None;
        }
        if self.rules.iter().any(|rule| !rule.is_fallback()) {
            Some(self.structured_min_chars)
        } else {
            Some(self.max_chars)
        }
    }
}

fn collect_tool_contexts(request: &Value, protocol: Protocol) -> BTreeMap<String, ToolCallContext> {
    let mut map = BTreeMap::new();
    if let Some(messages) = request.get("messages").and_then(Value::as_array) {
        for message in messages {
            match protocol {
                Protocol::Anthropic => {
                    if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                        for block in blocks {
                            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                                continue;
                            }
                            let Some(id) = block.get("id").and_then(Value::as_str) else {
                                continue;
                            };
                            let tool_name =
                                block.get("name").and_then(Value::as_str).map(str::to_owned);
                            let command = extract_command(block.get("input"));
                            map.insert(id.to_owned(), ToolCallContext { tool_name, command });
                        }
                    }
                }
                Protocol::OpenAi => {
                    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                        for call in calls {
                            let Some(id) = call.get("id").and_then(Value::as_str) else {
                                continue;
                            };
                            let function = call.get("function").unwrap_or(call);
                            let tool_name = function
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let command = extract_command(function.get("arguments"));
                            map.insert(id.to_owned(), ToolCallContext { tool_name, command });
                        }
                    }
                }
                Protocol::Gemini => {}
            }
        }
    }
    if protocol == Protocol::OpenAi
        && let Some(items) = request.get("input").and_then(Value::as_array)
    {
        for item in items {
            let Some(kind) = item.get("type").and_then(Value::as_str) else {
                continue;
            };
            match kind {
                "function_call" => {
                    let Some(id) = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let tool_name = item.get("name").and_then(Value::as_str).map(str::to_owned);
                    let command = extract_command(item.get("arguments"));
                    map.insert(id.to_owned(), ToolCallContext { tool_name, command });
                }
                "custom_tool_call" => {
                    let Some(id) = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let tool_name = item.get("name").and_then(Value::as_str).map(str::to_owned);
                    let command = extract_command(item.get("input"));
                    map.insert(id.to_owned(), ToolCallContext { tool_name, command });
                }
                "local_shell_call" | "shell_call" => {
                    let Some(id) = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let command =
                        extract_command(item.get("action")).or_else(|| extract_command(Some(item)));
                    map.insert(
                        id.to_owned(),
                        ToolCallContext {
                            tool_name: Some("shell".into()),
                            command,
                        },
                    );
                }
                "mcp_call" => {
                    let Some(id) = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let tool_name = item.get("name").and_then(Value::as_str).map(|name| {
                        if let Some(server) = item.get("server_label").and_then(Value::as_str)
                            && !name.starts_with("mcp")
                        {
                            format!("mcp__{server}__{name}")
                        } else {
                            name.to_owned()
                        }
                    });
                    let command = extract_command(item.get("arguments"));
                    map.insert(id.to_owned(), ToolCallContext { tool_name, command });
                }
                _ => {}
            }
        }
    }
    if protocol == Protocol::Gemini
        && let Some(contents) = request.get("contents").and_then(Value::as_array)
    {
        let mut by_id: BTreeMap<String, ToolCallContext> = BTreeMap::new();
        let mut by_name: BTreeMap<String, VecDeque<ToolCallContext>> = BTreeMap::new();
        let mut last_by_name: BTreeMap<String, ToolCallContext> = BTreeMap::new();

        for (content_idx, content) in contents.iter().enumerate() {
            let Some(parts) = content.get("parts").and_then(Value::as_array) else {
                continue;
            };
            for (part_idx, part) in parts.iter().enumerate() {
                if let Some(call) = part.get("functionCall") {
                    let tool_name = call.get("name").and_then(Value::as_str).map(str::to_owned);
                    let command = extract_command(call.get("args"));
                    let context = ToolCallContext {
                        tool_name: tool_name.clone(),
                        command,
                    };
                    if let Some(id) = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                    {
                        by_id.insert(id.to_owned(), context.clone());
                    }
                    if let Some(name) = tool_name {
                        by_name
                            .entry(name.clone())
                            .or_default()
                            .push_back(context.clone());
                        last_by_name.insert(name, context);
                    }
                }
                if let Some(resp) = part.get("functionResponse") {
                    let fn_name = resp.get("name").and_then(Value::as_str).unwrap_or("");
                    let call_id = gemini_response_call_id(resp, content_idx, part_idx);
                    let context = resp
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .and_then(|id| by_id.get(id).cloned())
                        .or_else(|| by_name.get_mut(fn_name).and_then(VecDeque::pop_front))
                        .or_else(|| last_by_name.get(fn_name).cloned())
                        .unwrap_or_else(|| ToolCallContext {
                            tool_name: (!fn_name.is_empty()).then(|| fn_name.to_owned()),
                            command: None,
                        });
                    map.insert(call_id, context);
                }
            }
        }
    }
    map
}

fn extract_command(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.starts_with('{')
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return extract_command_object(&parsed);
            }
            None
        }
        Value::Object(_) => extract_command_object(value),
        _ => None,
    }
}

fn extract_command_object(object: &Value) -> Option<String> {
    let fields = object.as_object()?;
    for key in ["command", "cmd", "script"] {
        if let Some(raw) = fields.get(key)
            && let Some(command) = value_as_command(raw)
        {
            return Some(command);
        }
    }
    if let Some(Value::Array(items)) = fields.get("commands") {
        let parts = items
            .iter()
            .filter_map(value_as_command)
            .collect::<Vec<_>>();
        if !parts.is_empty() {
            return Some(clip_command(&parts.join(" && ")));
        }
    }
    if let Some(action) = fields.get("action").filter(|v| v.is_object()) {
        return extract_command_object(action);
    }
    None
}

fn value_as_command(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| clip_command(trimmed))
        }
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| clip_command(&parts.join(" ")))
        }
        _ => None,
    }
}

fn clip_command(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or(text).trim();
    match first_line.char_indices().nth(MAX_COMMAND_CONTEXT_CHARS) {
        Some((byte_idx, _)) => first_line[..byte_idx].to_owned(),
        None => first_line.to_owned(),
    }
}

fn visit_tool_text(
    request: &mut Value,
    protocol: Protocol,
    mut visit: impl FnMut(&str, &mut Value),
) {
    if let Some(messages) = request.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            match protocol {
                Protocol::Anthropic => {
                    if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                        for block in blocks {
                            visit_tool_result(
                                block,
                                "type",
                                "tool_result",
                                "tool_use_id",
                                "content",
                                "text",
                                &mut visit,
                            );
                        }
                    }
                }
                Protocol::OpenAi => visit_tool_result(
                    message,
                    "role",
                    "tool",
                    "tool_call_id",
                    "content",
                    "text",
                    &mut visit,
                ),
                Protocol::Gemini => {}
            }
        }
    }
    if protocol == Protocol::OpenAi
        && let Some(items) = request.get_mut("input").and_then(Value::as_array_mut)
    {
        for item in items {
            let kind = match item.get("type").and_then(Value::as_str) {
                Some("function_call_output") => "function_call_output",
                Some("custom_tool_call_output") => "custom_tool_call_output",
                Some("local_shell_call_output" | "shell_call_output") => {
                    visit_shell_output(item, &mut visit);
                    continue;
                }
                _ => continue,
            };
            visit_tool_result(
                item,
                "type",
                kind,
                "call_id",
                "output",
                "input_text",
                &mut visit,
            );
        }
    }
    if protocol == Protocol::Gemini
        && let Some(contents) = request.get_mut("contents").and_then(Value::as_array_mut)
    {
        for (content_idx, content) in contents.iter_mut().enumerate() {
            let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
                continue;
            };
            for (part_idx, part) in parts.iter_mut().enumerate() {
                let Some(resp) = part.get_mut("functionResponse") else {
                    continue;
                };
                let call_id = gemini_response_call_id(resp, content_idx, part_idx);
                if let Some(response) = resp.get_mut("response") {
                    visit_gemini_response_payload(&call_id, response, &mut visit);
                }
                if let Some(resp_parts) = resp.get_mut("parts").and_then(Value::as_array_mut) {
                    for resp_part in resp_parts {
                        if let Some(text) = resp_part.get_mut("text").filter(|v| v.is_string()) {
                            visit(&call_id, text);
                        }
                    }
                }
            }
        }
    }
}

fn gemini_response_call_id(resp: &Value, content_idx: usize, part_idx: usize) -> String {
    if let Some(id) = resp
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return id.to_owned();
    }
    let name = resp
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("function");
    format!("gemini:{content_idx}:{part_idx}:{name}")
}

fn visit_gemini_response_payload(
    id: &str,
    response: &mut Value,
    visit: &mut impl FnMut(&str, &mut Value),
) {
    if response.is_string() {
        visit(id, response);
        return;
    }
    let Some(object) = response.as_object_mut() else {
        return;
    };
    for key in ["output", "result", "content", "stdout", "stderr", "text"] {
        let Some(value) = object.get_mut(key) else {
            continue;
        };
        if value.is_string() {
            visit(id, value);
        } else if key == "content"
            && let Some(blocks) = value.as_array_mut()
        {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get_mut("text").filter(|v| v.is_string())
                {
                    visit(id, text);
                }
            }
        }
    }
}

fn visit_shell_output(item: &mut Value, visit: &mut impl FnMut(&str, &mut Value)) {
    let Some(id) = item
        .get("call_id")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some(output) = item.get_mut("output") else {
        return;
    };
    if let Some(text) = output.as_str() {
        if let Ok(mut encoded) = serde_json::from_str::<Value>(text) {
            let mut changed = false;
            let mut visited = false;
            // Only named shell fields identify structured text in serialized arrays.
            let visit_bare_strings = !encoded.is_array();
            visit_shell_fields(&mut encoded, visit_bare_strings, |value| {
                visited = true;
                let before = value.as_str().map(str::len);
                visit(&id, value);
                changed |= value.as_str().map(str::len) != before;
            });
            if visited {
                if changed && let Ok(encoded) = serde_json::to_string(&encoded) {
                    *output = Value::String(encoded);
                }
                return;
            }
        }
        visit(&id, output);
    } else {
        visit_shell_fields(output, true, |value| visit(&id, value));
    }
}

fn visit_shell_fields(
    value: &mut Value,
    visit_bare_strings: bool,
    mut visit: impl FnMut(&mut Value),
) {
    let mut fields = |item: &mut Value| {
        if visit_bare_strings && item.is_string() {
            visit(item);
        } else {
            for key in ["stdout", "stderr", "output"] {
                if let Some(text) = item.get_mut(key).filter(|text| text.is_string()) {
                    visit(text);
                }
            }
        }
    };
    if let Some(items) = value.as_array_mut() {
        for item in items {
            fields(item);
        }
    } else {
        fields(value);
    }
}

fn visit_tool_result(
    item: &mut Value,
    kind_key: &str,
    kind: &str,
    id_key: &str,
    content_key: &str,
    text_kind: &str,
    visit: &mut impl FnMut(&str, &mut Value),
) {
    if item.get(kind_key).and_then(Value::as_str) != Some(kind) {
        return;
    }
    let Some(id) = item.get(id_key).and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let Some(content) = item.get_mut(content_key) else {
        return;
    };
    match content {
        Value::String(_) => visit(&id, content),
        Value::Array(blocks) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some(text_kind)
                    && let Some(text) = block.get_mut("text")
                {
                    visit(&id, text);
                }
            }
        }
        _ => {}
    }
}
