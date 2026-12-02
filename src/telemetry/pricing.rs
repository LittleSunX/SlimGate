use crate::config::Protocol;

use super::{RequestMetrics, Usage, estimated_tokens_saved};

/// USD per million tokens for standard text inference, reviewed 2026-12-01.
/// Sources: https://platform.claude.com/docs/en/about-claude/pricing and
/// https://developers.openai.com/api/docs/pricing (plus GPT-5.4 model pages).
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
    } else if metrics.official_provider {
        rates(metrics.protocol, model, prompt_tokens)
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
        Protocol::OpenAi => Some(input),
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
    };
    Some(uncached as f64 * rate.input + cached as f64 * rate.cached + write_cost)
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
        };
        let (_, savings) = amounts(&metrics);
        assert!((savings.unwrap() - 0.000035).abs() < 1e-12);
        let short = rates(Protocol::OpenAi, "gpt-6.2-sol", Some(272_000)).unwrap();
        let long = rates(Protocol::OpenAi, "gpt-6.2-sol", Some(272_001)).unwrap();
        assert!((long.input - 2.0 * short.input).abs() < f64::EPSILON);
        assert!((long.output - 1.5 * short.output).abs() < f64::EPSILON);
    }
}
