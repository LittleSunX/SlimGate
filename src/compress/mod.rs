mod rules;
mod store;
#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

use lru::LruCache;
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::{Compression, Protocol, Storage};

use rules::BuiltinRule;
use store::SnapshotStore;

pub const RULE_NAMES: &[&str] = &[
    "strip_ansi",
    "collapse_test_pass",
    "filter_lockfile_diff",
    "collapse_repeated_lines",
    "filter_directory_tree",
    "truncate_json_array",
    "head_tail_truncate",
];

// Change the format version when an implementation change can affect output bytes.
const CACHE_VERSION: &str = "slimgate-compression-v3";
const MAX_CACHE_VALUE_BYTES: usize = 16 * 1024;

type DigestKey = [u8; 32];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompressionStats {
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub changed_blocks: u64,
}

impl CompressionStats {
    pub fn estimated_tokens_saved(&self) -> u64 {
        self.original_bytes.saturating_sub(self.compressed_bytes) / 4
    }
}

pub struct RuleContext<'a> {
    pub max_chars: usize,
    pub blob_path: Option<&'a Path>,
}

pub trait CompressionRule {
    fn apply(&self, input: &str, context: &RuleContext<'_>) -> Option<String>;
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
        visit_tool_text(request, protocol, |id, value| {
            let Some(original) = value.as_str() else {
                return;
            };
            stats.original_bytes += original.len() as u64;
            if let Some(rewritten) = self.rewrite(id, original, &pipeline, storage) {
                stats.compressed_bytes += rewritten.len() as u64;
                stats.changed_blocks += 1;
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
        pipeline: &Pipeline,
        storage: &Storage,
    ) -> Option<Arc<str>> {
        if pipeline.rules.is_empty()
            || input.len() <= pipeline.max_chars
            || input.chars().nth(pipeline.max_chars).is_none()
        {
            return None;
        }

        let original_hash = Sha256::digest(input.as_bytes());
        let mut hash = Sha256::new();
        hash.update(pipeline.signature);
        hash.update(original_hash);
        hash.update(id.as_bytes());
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
            Some(Some(cached)) if available(&cached) => return Some(cached.text),
            Some(None) => return None,
            _ => {}
        }

        if let Some(cached) = self.store.read_cache(&key, storage).filter(available) {
            let output = Arc::clone(&cached.text);
            self.memory.lock().put(key, Some(cached));
            return Some(output);
        }

        let context = RuleContext {
            max_chars: pipeline.max_chars,
            blob_path: blob_path.as_deref(),
        };
        let mut current = Cow::Borrowed(input);
        let mut requires_snapshot = false;
        let mut cacheable = true;

        for rule in &pipeline.rules {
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
        Some(text)
    }
}

struct Pipeline {
    signature: DigestKey,
    max_chars: usize,
    save_overflow_blobs: bool,
    rules: Vec<BuiltinRule>,
}

impl Pipeline {
    fn new(settings: &Compression, data_dir: &Path) -> Self {
        let mut hash = Sha256::new();
        hash.update(CACHE_VERSION.as_bytes());
        hash.update((settings.min_chars as u64).to_be_bytes());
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
        if settings.save_overflow_blobs {
            hash.update([u8::MAX]);
            hash.update(data_dir.as_os_str().as_encoded_bytes());
        }
        Self {
            signature: hash.finalize().into(),
            max_chars: settings.min_chars,
            save_overflow_blobs: settings.save_overflow_blobs
                && rules.contains(&BuiltinRule::HeadTailTruncate),
            rules,
        }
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
