use reqwest::Url;

use crate::config::Protocol;

use super::{RequestMetrics, Usage, estimated_tokens_saved};

/// Supported built-in cloud platforms for automatic pricing lookup and `slim init --preset`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuiltinPlatform {
    Anthropic,
    OpenAi,
    Gemini,
    DeepSeek,
    OpenRouter,
    Glm,
    Kimi,
    Qwen,
    MiniMax,
}

#[derive(Clone, Copy, Debug)]
pub struct StarterPrice {
    pub model: &'static str,
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct PlatformPreset {
    pub platform: BuiltinPlatform,
    pub id: &'static str,
    pub display_name: &'static str,
    pub api_key_env: &'static str,
    pub anthropic_base_url: Option<&'static str>,
    pub openai_base_url: Option<&'static str>,
    pub gemini_base_url: Option<&'static str>,
    pub starter_prices: &'static [StarterPrice],
}

pub const PLATFORM_PRESETS: &[PlatformPreset] = &[
    PlatformPreset {
        platform: BuiltinPlatform::Anthropic,
        id: "anthropic",
        display_name: "Anthropic",
        api_key_env: "ANTHROPIC_API_KEY",
        anthropic_base_url: Some("https://api.anthropic.com"),
        openai_base_url: None,
        gemini_base_url: None,
        starter_prices: &[],
    },
    PlatformPreset {
        platform: BuiltinPlatform::OpenAi,
        id: "openai",
        display_name: "OpenAI",
        api_key_env: "OPENAI_API_KEY",
        anthropic_base_url: None,
        openai_base_url: Some("https://api.openai.com"),
        gemini_base_url: None,
        starter_prices: &[],
    },
    PlatformPreset {
        platform: BuiltinPlatform::Gemini,
        id: "gemini",
        display_name: "Google Gemini",
        api_key_env: "GEMINI_API_KEY",
        anthropic_base_url: None,
        openai_base_url: Some("https://generativelanguage.googleapis.com/v1beta/openai"),
        gemini_base_url: Some("https://generativelanguage.googleapis.com"),
        starter_prices: &[
            StarterPrice {
                model: "gemini-2.5-pro",
                input: 1.25,
                cached_input: 0.3125,
                output: 10.0,
            },
            StarterPrice {
                model: "gemini-2.5-flash",
                input: 0.30,
                cached_input: 0.075,
                output: 2.50,
            },
        ],
    },
    PlatformPreset {
        platform: BuiltinPlatform::DeepSeek,
        id: "deepseek",
        display_name: "DeepSeek",
        api_key_env: "DEEPSEEK_API_KEY",
        anthropic_base_url: Some("https://api.deepseek.com/anthropic"),
        openai_base_url: Some("https://api.deepseek.com"),
        gemini_base_url: None,
        starter_prices: &[
            StarterPrice {
                model: "deepseek-flash",
                input: 0.30,
                cached_input: 0.006,
                output: 1.20,
            },
            StarterPrice {
                model: "deepseek-v4-pro",
                input: 1.32,
                cached_input: 0.044,
                output: 3.96,
            },
        ],
    },
    PlatformPreset {
        platform: BuiltinPlatform::OpenRouter,
        id: "openrouter",
        display_name: "OpenRouter",
        api_key_env: "OPENROUTER_API_KEY",
        anthropic_base_url: Some("https://openrouter.ai/api"),
        openai_base_url: Some("https://openrouter.ai/api/v1"),
        gemini_base_url: None,
        starter_prices: &[],
    },
    PlatformPreset {
        platform: BuiltinPlatform::Glm,
        id: "glm",
        display_name: "Zhipu GLM",
        api_key_env: "ZHIPU_API_KEY",
        anthropic_base_url: Some("https://open.bigmodel.cn/api/anthropic"),
        openai_base_url: Some("https://open.bigmodel.cn/api/paas/v4"),
        gemini_base_url: None,
        starter_prices: &[
            StarterPrice {
                model: "glm-4.7",
                input: 0.60,
                cached_input: 0.11,
                output: 2.20,
            },
            StarterPrice {
                model: "glm-4.5-air",
                input: 0.20,
                cached_input: 0.03,
                output: 1.10,
            },
        ],
    },
    PlatformPreset {
        platform: BuiltinPlatform::Kimi,
        id: "kimi",
        display_name: "Moonshot Kimi",
        api_key_env: "MOONSHOT_API_KEY",
        anthropic_base_url: Some("https://api.moonshot.cn/anthropic"),
        openai_base_url: Some("https://api.moonshot.cn/v1"),
        gemini_base_url: None,
        starter_prices: &[
            StarterPrice {
                model: "kimi-k2",
                input: 0.60,
                cached_input: 0.15,
                output: 2.50,
            },
            StarterPrice {
                model: "kimi-k2-thinking",
                input: 0.60,
                cached_input: 0.15,
                output: 2.50,
            },
        ],
    },
    PlatformPreset {
        platform: BuiltinPlatform::Qwen,
        id: "qwen",
        display_name: "Alibaba Qwen",
        api_key_env: "DASHSCOPE_API_KEY",
        anthropic_base_url: Some("https://dashscope.aliyuncs.com/apps/anthropic"),
        openai_base_url: Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        gemini_base_url: None,
        starter_prices: &[
            StarterPrice {
                model: "qwen3-coder-plus",
                input: 1.00,
                cached_input: 0.20,
                output: 5.00,
            },
            StarterPrice {
                model: "qwen-plus",
                input: 0.40,
                cached_input: 0.08,
                output: 1.20,
            },
        ],
    },
    PlatformPreset {
        platform: BuiltinPlatform::MiniMax,
        id: "minimax",
        display_name: "MiniMax",
        api_key_env: "MINIMAX_API_KEY",
        anthropic_base_url: Some("https://api.minimaxi.com/anthropic"),
        openai_base_url: Some("https://api.minimaxi.com/v1"),
        gemini_base_url: None,
        starter_prices: &[StarterPrice {
            model: "MiniMax-M2.5",
            input: 0.30,
            cached_input: 0.03,
            output: 1.20,
        }],
    },
];

pub fn preset_by_id(id: &str) -> Option<&'static PlatformPreset> {
    PLATFORM_PRESETS
        .iter()
        .find(|preset| preset.id.eq_ignore_ascii_case(id))
}

pub fn preset_for_url(base_url: &str) -> Option<&'static PlatformPreset> {
    let url = Url::parse(base_url).ok()?;
    let platform = detect_platform(&url)?;
    PLATFORM_PRESETS
        .iter()
        .find(|preset| preset.platform == platform)
}

pub fn detect_platform(url: &Url) -> Option<BuiltinPlatform> {
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    match host.as_str() {
        "api.anthropic.com" => Some(BuiltinPlatform::Anthropic),
        "api.openai.com" => Some(BuiltinPlatform::OpenAi),
        "generativelanguage.googleapis.com" => Some(BuiltinPlatform::Gemini),
        "api.deepseek.com" => Some(BuiltinPlatform::DeepSeek),
        "openrouter.ai" => Some(BuiltinPlatform::OpenRouter),
        "open.bigmodel.cn" | "api.z.ai" => Some(BuiltinPlatform::Glm),
        "api.moonshot.cn" | "api.moonshot.ai" => Some(BuiltinPlatform::Kimi),
        "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com" => Some(BuiltinPlatform::Qwen),
        "api.minimax.chat" | "api.minimaxi.com" | "api.minimax.io" => {
            Some(BuiltinPlatform::MiniMax)
        }
        _ => None,
    }
}

/// USD per million tokens for standard text inference.
/// Estimates exclude per-tool charges and account-specific billing adjustments.
struct Rates {
    input: f64,
    cached: f64,
    output: f64,
    paid_cache_writes: bool,
}

pub(super) fn amounts(metrics: &RequestMetrics) -> (Option<f64>, Option<f64>) {
    if metrics.outcome != super::RequestOutcome::Completed
        || !metrics
            .status
            .is_some_and(|status| (200..300).contains(&status))
        || metrics
            .usage
            .as_ref()
            .is_some_and(|usage| usage.nonstandard_pricing)
    {
        return (None, None);
    }
    let model = metrics
        .usage
        .as_ref()
        .and_then(|usage| usage.model.as_deref())
        .unwrap_or(&metrics.model);
    let Some(usage) = metrics.usage.as_ref() else {
        return (None, None);
    };
    let prompt_tokens = prompt_tokens(metrics.protocol, usage);
    let custom = metrics
        .pricing
        .get(model)
        .or_else(|| metrics.pricing.get(&metrics.model));
    let platform = metrics.builtin_platform.or_else(|| {
        metrics.official_provider.then_some(match metrics.protocol {
            Protocol::Anthropic => BuiltinPlatform::Anthropic,
            Protocol::OpenAi => BuiltinPlatform::OpenAi,
            Protocol::Gemini => BuiltinPlatform::Gemini,
        })
    });
    let rate = if let Some(price) = custom {
        // Custom tariffs specify only read, uncached input and output rates.
        // Cache write prices depend on the provider and TTL.
        if usage.cache_creation_input_tokens.unwrap_or(0) > 0
            || usage.cache_write_5m.unwrap_or(0) > 0
            || usage.cache_write_1h.unwrap_or(0) > 0
        {
            return (None, None);
        }
        Some(Rates {
            input: price.input,
            cached: price.cached_input,
            output: price.output,
            paid_cache_writes: false,
        })
    } else if let Some(platform) = platform {
        platform_rates(platform, metrics.protocol, model, prompt_tokens)
    } else {
        None
    };
    let Some(rate) = rate else {
        return (None, None);
    };
    let cost = token_cost(metrics.protocol, usage, &rate);
    let savings = metrics.compression.and_then(|(before, after)| {
        let tokens = prompt_tokens.filter(|tokens| *tokens > 0)?;
        let input = input_cost(metrics.protocol, usage, &rate)?;
        let saved = estimated_tokens_saved(before, after) as f64;
        Some(saved * (input / tokens as f64) / 1_000_000.0)
    });
    (cost, savings)
}

fn token_cost(protocol: Protocol, usage: &Usage, rate: &Rates) -> Option<f64> {
    Some(
        (input_cost(protocol, usage, rate)? + usage.output_tokens? as f64 * rate.output)
            / 1_000_000.0,
    )
}

fn prompt_tokens(protocol: Protocol, usage: &Usage) -> Option<u64> {
    let input = usage.input_tokens?;
    match protocol {
        Protocol::Anthropic => {
            let (five_minutes, one_hour) = cache_writes(usage)?;
            input
                .checked_add(usage.cache_read_input_tokens.unwrap_or_default())?
                .checked_add(five_minutes)?
                .checked_add(one_hour)
        }
        Protocol::OpenAi | Protocol::Gemini => Some(input),
    }
}

fn cache_writes(usage: &Usage) -> Option<(u64, u64)> {
    if usage.cache_write_5m.is_none() && usage.cache_write_1h.is_none() {
        return Some((usage.cache_creation_input_tokens.unwrap_or_default(), 0));
    }
    let five_minutes = usage.cache_write_5m.unwrap_or_default();
    let one_hour = usage.cache_write_1h.unwrap_or_default();
    let total = five_minutes.checked_add(one_hour)?;
    if usage
        .cache_creation_input_tokens
        .is_some_and(|reported| total != reported)
    {
        return None;
    }
    Some((five_minutes, one_hour))
}

fn input_cost(protocol: Protocol, usage: &Usage, rate: &Rates) -> Option<f64> {
    let input = usage.input_tokens?;
    let cached = usage.cache_read_input_tokens.unwrap_or_default();
    let (uncached, write_cost) = match protocol {
        Protocol::Anthropic => {
            let (five_minutes, one_hour) = cache_writes(usage)?;
            let write_cost = (five_minutes as f64 * 1.25 + one_hour as f64 * 2.0) * rate.input;
            (input, write_cost)
        }
        Protocol::OpenAi => {
            let reported = usage.cache_creation_input_tokens;
            let (thirty_minutes, twelve_hours) = match usage.openai_cache_writes {
                Some(writes) => (writes.ttl_30m_tokens?, writes.ttl_12h_tokens?),
                None if reported.unwrap_or_default() == 0 => (0, 0),
                None => return None,
            };
            let written = thirty_minutes.checked_add(twelve_hours)?;
            if reported.is_some_and(|total| total != written)
                || (written > 0 && !rate.paid_cache_writes)
            {
                return None;
            }
            let uncached = input.checked_sub(cached)?.checked_sub(written)?;
            let write_cost =
                (thirty_minutes as f64 * 1.25 + twelve_hours as f64 * 2.5) * rate.input;
            (uncached, write_cost)
        }
        Protocol::Gemini => {
            let uncached = input.checked_sub(cached)?;
            (uncached, 0.0)
        }
    };
    Some(uncached as f64 * rate.input + cached as f64 * rate.cached + write_cost)
}

fn platform_rates(
    platform: BuiltinPlatform,
    protocol: Protocol,
    model: &str,
    prompt_tokens: Option<u64>,
) -> Option<Rates> {
    match platform {
        BuiltinPlatform::Anthropic | BuiltinPlatform::OpenAi => {
            rates(protocol, model, prompt_tokens)
        }
        BuiltinPlatform::Gemini => gemini_rates(model, prompt_tokens),
        BuiltinPlatform::DeepSeek => deepseek_rates(model),
        BuiltinPlatform::Glm => glm_rates(model),
        BuiltinPlatform::Kimi => kimi_rates(model),
        BuiltinPlatform::Qwen => qwen_rates(model),
        BuiltinPlatform::MiniMax => minimax_rates(model),
        BuiltinPlatform::OpenRouter => openrouter_rates(model, prompt_tokens),
    }
}

fn openrouter_rates(model: &str, prompt_tokens: Option<u64>) -> Option<Rates> {
    let normalized = model.split_once(':').map_or(model, |(base, _)| base).trim();
    if let Some((vendor, slug)) = normalized.split_once('/') {
        let hyphenated = slug.replace('.', "-");
        return match vendor.to_ascii_lowercase().as_str() {
            "anthropic" => rates(Protocol::Anthropic, slug, prompt_tokens)
                .or_else(|| rates(Protocol::Anthropic, &hyphenated, prompt_tokens)),
            "openai" => rates(Protocol::OpenAi, slug, prompt_tokens),
            "google" => gemini_rates(slug, prompt_tokens),
            "deepseek" => deepseek_rates(slug),
            "z-ai" | "zhipu" => glm_rates(slug),
            "moonshotai" | "moonshot" => kimi_rates(slug),
            "qwen" => qwen_rates(slug),
            "minimax" => minimax_rates(slug),
            _ => None,
        };
    }
    rates(Protocol::Anthropic, normalized, prompt_tokens)
        .or_else(|| rates(Protocol::OpenAi, normalized, prompt_tokens))
        .or_else(|| gemini_rates(normalized, prompt_tokens))
        .or_else(|| deepseek_rates(normalized))
        .or_else(|| glm_rates(normalized))
        .or_else(|| kimi_rates(normalized))
        .or_else(|| qwen_rates(normalized))
        .or_else(|| minimax_rates(normalized))
}

fn gemini_rates(model: &str, prompt_tokens: Option<u64>) -> Option<Rates> {
    let lower = model.trim().to_ascii_lowercase();
    let base = lower.strip_prefix("models/").unwrap_or(&lower);
    let long_context = prompt_tokens.is_some_and(|tokens| tokens > 200_000);
    if base.starts_with("gemini-3-pro") || base.starts_with("gemini-3.0-pro") {
        return Some(if long_context {
            simple_rates(4.00, 0.40, 18.0)
        } else {
            simple_rates(2.00, 0.20, 12.0)
        });
    }
    if base.starts_with("gemini-3-flash") || base.starts_with("gemini-3.0-flash") {
        return Some(simple_rates(0.50, 0.05, 3.00));
    }
    if base.starts_with("gemini-2.5-pro") {
        return Some(if long_context {
            simple_rates(2.50, 0.625, 15.0)
        } else {
            simple_rates(1.25, 0.3125, 10.0)
        });
    }
    if base.starts_with("gemini-2.5-flash-lite") {
        return Some(simple_rates(0.10, 0.025, 0.40));
    }
    if base.starts_with("gemini-2.5-flash") {
        return Some(simple_rates(0.30, 0.075, 2.50));
    }
    if base.starts_with("gemini-2.0-flash-lite") {
        return Some(simple_rates(0.075, 0.01875, 0.30));
    }
    if base.starts_with("gemini-2.0-flash") {
        return Some(simple_rates(0.10, 0.025, 0.40));
    }
    None
}

fn simple_rates(input: f64, cached: f64, output: f64) -> Rates {
    Rates {
        input,
        cached,
        output,
        paid_cache_writes: false,
    }
}

fn deepseek_rates(model: &str) -> Option<Rates> {
    let lower = model.to_ascii_lowercase();
    match lower.as_str() {
        "deepseek-flash" | "deepseek-chat" | "deepseek-v3" | "deepseek-v3.1" | "deepseek-v3.2"
        | "deepseek-v3-0324" => Some(simple_rates(0.30, 0.006, 1.20)),
        "deepseek-v4-pro" | "deepseek-reasoner" | "deepseek-r1" | "deepseek-r1-0528" => {
            Some(simple_rates(1.32, 0.044, 3.96))
        }
        _ => None,
    }
}

fn glm_rates(model: &str) -> Option<Rates> {
    let lower = model.to_ascii_lowercase();
    match lower.as_str() {
        "glm-4.7" | "glm-4.6" | "glm-4.5" | "glm-4-plus" => Some(simple_rates(0.60, 0.11, 2.20)),
        "glm-4.5-air" | "glm-4-air" | "glm-4-airx" => Some(simple_rates(0.20, 0.03, 1.10)),
        "glm-4.5-flash" | "glm-4-flash" => Some(simple_rates(0.01, 0.002, 0.01)),
        _ => None,
    }
}

fn kimi_rates(model: &str) -> Option<Rates> {
    let lower = model.to_ascii_lowercase();
    match lower.as_str() {
        "kimi-k2"
        | "kimi-k2.5"
        | "kimi-k2-thinking"
        | "kimi-k2-0905-preview"
        | "kimi-k2-0711-preview"
        | "kimi-k2-turbo-preview" => Some(simple_rates(0.60, 0.15, 2.50)),
        "moonshot-v1-8k" | "moonshot-v1-32k" | "moonshot-v1-128k" => {
            Some(simple_rates(0.30, 0.15, 0.30))
        }
        _ => None,
    }
}

fn qwen_rates(model: &str) -> Option<Rates> {
    let lower = model.to_ascii_lowercase();
    match lower.as_str() {
        "qwen3-coder-plus"
        | "qwen3-coder"
        | "qwen-coder-plus"
        | "qwen3-coder-480b-a35b-instruct" => Some(simple_rates(1.00, 0.20, 5.00)),
        "qwen3-max" | "qwen-max" | "qwen-max-latest" => Some(simple_rates(1.60, 0.32, 6.40)),
        "qwen3-plus" | "qwen-plus" | "qwen-plus-latest" => Some(simple_rates(0.40, 0.08, 1.20)),
        "qwen-turbo" | "qwen-flash" | "qwen3-flash" => Some(simple_rates(0.05, 0.01, 0.20)),
        _ => None,
    }
}

fn minimax_rates(model: &str) -> Option<Rates> {
    let lower = model.to_ascii_lowercase();
    match lower.as_str() {
        "minimax-m2.5" | "minimax-m2.1" | "minimax-m2" | "minimax-m1" => {
            Some(simple_rates(0.30, 0.03, 1.20))
        }
        "minimax-text-01" => Some(simple_rates(0.20, 0.02, 1.10)),
        _ => None,
    }
}

fn rates(protocol: Protocol, model: &str, prompt_tokens: Option<u64>) -> Option<Rates> {
    let (mut input, mut cached, mut output) = match (protocol, model) {
        (Protocol::Anthropic, "claude-fable-5-2" | "claude-mythos-5-2") => (8.0, 0.20, 40.0),
        (Protocol::Anthropic, "claude-fable-5-1" | "claude-mythos-5-1") => (10.0, 0.25, 50.0),
        (Protocol::Anthropic, "claude-fable-5" | "claude-mythos-5") => (10.0, 1.0, 50.0),
        (Protocol::Anthropic, "claude-opus-5-5") => (4.0, 0.20, 20.0),
        (Protocol::Anthropic, "claude-sonnet-5-5") => (2.0, 0.10, 10.0),
        (Protocol::Anthropic, "claude-haiku-5-5") if prompt_tokens? > 100_000 => (0.5, 0.05, 2.5),
        (Protocol::Anthropic, "claude-haiku-5-5") => (0.10, 0.01, 0.5),
        (
            Protocol::Anthropic,
            "claude-opus-5"
            | "claude-opus-4-8"
            | "claude-opus-4-7"
            | "claude-opus-4-6"
            | "claude-opus-4-5"
            | "claude-opus-4-5-20251101",
        ) => (5.0, 0.50, 25.0),
        (Protocol::Anthropic, "claude-sonnet-5") => (2.0, 0.20, 10.0),
        (
            Protocol::Anthropic,
            "claude-sonnet-4-6"
            | "claude-sonnet-4-5"
            | "claude-sonnet-4-5-20250929"
            | "claude-sonnet-4"
            | "claude-sonnet-4-20250514"
            | "claude-3-7-sonnet"
            | "claude-3-7-sonnet-20250219",
        ) => (3.0, 0.30, 15.0),
        (Protocol::Anthropic, "claude-haiku-4-5" | "claude-haiku-4-5-20251001") => (1.0, 0.10, 5.0),
        (Protocol::OpenAi, "gpt-6.2-astra") => (8.0, 0.40, 40.0),
        (Protocol::OpenAi, "gpt-6.2-sol" | "gpt-6.1-sol") => (2.0, 0.10, 10.0),
        (Protocol::OpenAi, "gpt-6-astra") => (10.0, 1.0, 50.0),
        (Protocol::OpenAi, "gpt-5.4" | "gpt-5.4-2026-03-05") => (2.5, 0.25, 15.0),
        (Protocol::OpenAi, "gpt-5.4-mini" | "gpt-5.4-mini-2026-03-17") => (0.75, 0.075, 4.50),
        (Protocol::OpenAi, "gpt-5.4-nano" | "gpt-5.4-nano-2026-03-17") => (0.20, 0.02, 1.25),
        (Protocol::OpenAi, "gpt-4o" | "gpt-4o-2024-11-20" | "gpt-4o-2024-08-06") => {
            (2.5, 1.25, 10.0)
        }
        (Protocol::OpenAi, "gpt-4o-mini" | "gpt-4o-mini-2024-07-18") => (0.15, 0.075, 0.60),
        (Protocol::OpenAi, "gpt-4.1" | "gpt-4.1-2025-04-14" | "o3" | "o3-2025-04-16") => {
            (2.0, 0.50, 8.0)
        }
        (Protocol::OpenAi, "gpt-4.1-mini" | "gpt-4.1-mini-2025-04-14") => (0.40, 0.10, 1.60),
        (Protocol::OpenAi, "gpt-4.1-nano" | "gpt-4.1-nano-2025-04-14") => (0.10, 0.025, 0.40),
        (Protocol::OpenAi, "gpt-5" | "gpt-5-2025-08-07") => (1.25, 0.125, 10.0),
        (Protocol::OpenAi, "gpt-5-mini" | "gpt-5-mini-2025-08-07") => (0.25, 0.025, 2.0),
        (Protocol::OpenAi, "gpt-5-nano" | "gpt-5-nano-2025-08-07") => (0.05, 0.005, 0.40),
        (Protocol::OpenAi, "o4-mini" | "o4-mini-2025-04-16") => (1.10, 0.275, 4.40),
        _ => return None,
    };
    let paid_cache_writes = protocol == Protocol::OpenAi
        && matches!(
            model,
            "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6-astra" | "gpt-6.1-sol"
        );
    let long_context_pricing = paid_cache_writes
        || (protocol == Protocol::OpenAi && matches!(model, "gpt-5.4" | "gpt-5.4-2026-03-05"));
    if long_context_pricing && prompt_tokens? > 272_000 {
        input *= 2.0;
        cached *= 2.0;
        output *= 1.5;
    }
    Some(Rates {
        input,
        cached,
        output,
        paid_cache_writes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::UsageObserver;

    #[test]
    fn prices_anthropic_cache_hits_and_two_write_ttls() {
        let usage = Usage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cache_read_input_tokens: Some(300),
            cache_creation_input_tokens: Some(70),
            cache_write_5m: Some(50),
            cache_write_1h: Some(20),
            ..Usage::default()
        };
        let rates = rates(Protocol::Anthropic, "claude-sonnet-4-6", Some(470)).unwrap();
        let cost = token_cost(Protocol::Anthropic, &usage, &rates).unwrap();
        assert!((cost - 0.0009975).abs() < 1e-12);
        let unknown_ttl = Usage {
            cache_write_5m: None,
            ..usage
        };
        assert_eq!(token_cost(Protocol::Anthropic, &unknown_ttl, &rates), None);
        let defaults = Usage {
            cache_write_5m: None,
            cache_write_1h: None,
            ..unknown_ttl
        };
        assert!(
            (token_cost(Protocol::Anthropic, &defaults, &rates).unwrap() - 0.0009525).abs() < 1e-12
        );
    }

    #[test]
    fn charges_openai_cached_tokens_once_at_the_discounted_rate() {
        let usage = Usage {
            input_tokens: Some(1000),
            output_tokens: Some(40),
            cache_read_input_tokens: Some(800),
            ..Usage::default()
        };
        let rates = rates(Protocol::OpenAi, "gpt-5.4-mini", Some(1000)).unwrap();
        let cost = token_cost(Protocol::OpenAi, &usage, &rates).unwrap();
        assert!((cost - 0.00039).abs() < 1e-12);
    }

    #[test]
    fn charges_openai_cache_writes_by_ttl_without_double_counting_input() {
        let mut observer = UsageObserver::new(Protocol::OpenAi, true);
        observer.push(b"event: response.completed\ndata: {\"response\":{\"usage\":{");
        observer.push(br#""input_tokens":12000,"output_tokens":100,"input_tokens_details":{"cached_tokens":4000,"cache_write_tokens":7000,"cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}}}}}"#);
        observer.push(b"\n\n");
        let usage = observer.finish().unwrap();
        assert_eq!(usage.cache_creation_input_tokens, Some(7000));
        let rates = rates(Protocol::OpenAi, "gpt-6.2-sol", Some(12000)).unwrap();
        let cost = token_cost(Protocol::OpenAi, &usage, &rates).unwrap();
        assert!((cost - 0.0309).abs() < 1e-12);

        let unknown_split = Usage {
            openai_cache_writes: None,
            ..usage.clone()
        };
        assert_eq!(token_cost(Protocol::OpenAi, &unknown_split, &rates), None);
        let inconsistent = Usage {
            cache_creation_input_tokens: Some(6999),
            ..usage
        };
        assert_eq!(token_cost(Protocol::OpenAi, &inconsistent, &rates), None);
    }

    #[test]
    fn estimates_savings_using_observed_input_cost_mix_and_long_context_rates() {
        let metrics = RequestMetrics {
            provider: "official".into(),
            protocol: Protocol::OpenAi,
            model: "gpt-5-2025-08-07".into(),
            session_id: None,
            status: Some(200),
            outcome: crate::telemetry::RequestOutcome::Completed,
            pricing: Default::default(),
            latency: std::time::Duration::ZERO,
            compression: Some((420, 20)),
            usage: Some(Usage {
                input_tokens: Some(1000),
                cache_read_input_tokens: Some(800),
                output_tokens: Some(40),
                ..Usage::default()
            }),
            provider_health: None,
            official_provider: true,
            builtin_platform: None,
            blob_paths: Vec::new(),
        };
        let (_, savings) = amounts(&metrics);
        assert!((savings.unwrap() - 0.000035).abs() < 1e-12);
        let short = rates(Protocol::OpenAi, "gpt-6.2-sol", Some(272_000)).unwrap();
        let long = rates(Protocol::OpenAi, "gpt-6.2-sol", Some(272_001)).unwrap();
        assert!((long.input - 2.0 * short.input).abs() < f64::EPSILON);
        assert!((long.output - 1.5 * short.output).abs() < f64::EPSILON);
    }

    #[test]
    fn prices_expanded_builtin_platforms_and_openrouter_slugs() {
        let cases = [
            (
                "https://generativelanguage.googleapis.com",
                Protocol::Gemini,
                "gemini-2.5-pro",
                2.50,
                15.0,
            ),
            (
                "https://generativelanguage.googleapis.com",
                Protocol::Gemini,
                "gemini-2.5-flash",
                0.30,
                2.50,
            ),
            (
                "https://api.deepseek.com",
                Protocol::OpenAi,
                "deepseek-flash",
                0.30,
                1.20,
            ),
            (
                "https://openrouter.ai/api/v1",
                Protocol::OpenAi,
                "anthropic/claude-sonnet-4.6",
                3.0,
                15.0,
            ),
            (
                "https://openrouter.ai/api/v1",
                Protocol::OpenAi,
                "google/gemini-2.5-flash",
                0.30,
                2.50,
            ),
            (
                "https://open.bigmodel.cn/api/paas/v4",
                Protocol::OpenAi,
                "glm-4.7",
                0.60,
                2.20,
            ),
            (
                "https://api.moonshot.cn/v1",
                Protocol::OpenAi,
                "kimi-k2",
                0.60,
                2.50,
            ),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                Protocol::OpenAi,
                "qwen3-coder-plus",
                1.00,
                5.00,
            ),
            (
                "https://api.minimaxi.com/v1",
                Protocol::OpenAi,
                "MiniMax-M2.5",
                0.30,
                1.20,
            ),
        ];
        for (url_str, protocol, model, input_rate, output_rate) in cases {
            let url = Url::parse(url_str).unwrap();
            let platform = detect_platform(&url).expect(url_str);
            let metrics = RequestMetrics {
                provider: "p".into(),
                protocol,
                model: model.into(),
                session_id: None,
                status: Some(200),
                outcome: crate::telemetry::RequestOutcome::Completed,
                pricing: Default::default(),
                latency: std::time::Duration::ZERO,
                compression: None,
                usage: Some(Usage {
                    input_tokens: Some(1_000_000),
                    output_tokens: Some(1_000_000),
                    ..Usage::default()
                }),
                provider_health: None,
                official_provider: false,
                builtin_platform: Some(platform),
                blob_paths: Vec::new(),
            };
            let (cost, _) = amounts(&metrics);
            assert!(
                (cost.unwrap() - (input_rate + output_rate)).abs() < 1e-9,
                "{url_str} {model}: {cost:?}"
            );
        }
    }
}
