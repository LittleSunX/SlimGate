use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use parking_lot::Mutex;

use crate::config::{Config, Protocol, Provider, Route};

const FAILURE_THRESHOLD: u8 = 3;
const PROBE_DELAY: Duration = Duration::from_secs(30);
const MAX_COOLDOWN: Duration = Duration::from_secs(15 * 60);

pub struct Router {
    providers: Vec<Provider>,
    routes: Vec<RouteEntry>,
    discovery_pool: usize,
    listing_protocols: HashSet<Protocol>,
    state: Mutex<RoutingState>,
}

struct RouteEntry {
    route: Route,
    protocols: HashSet<Protocol>,
}

struct RoutingState {
    providers: Vec<ProviderHealth>,
    pools: Vec<Vec<WeightedProvider>>,
}

struct WeightedProvider {
    index: usize,
    current_weight: i64,
}

#[derive(Default)]
struct ProviderHealth {
    state: Health,
    consecutive_failures: u8,
    rate_limit_streak: u8,
    generation: u64,
}

#[derive(Clone, Copy, Default)]
enum Health {
    #[default]
    Closed,
    Cooldown {
        since: Instant,
        delay: Duration,
    },
    Open {
        since: Instant,
    },
    HalfOpen {
        opened_at: Instant,
    },
}

impl Health {
    fn label(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Cooldown { .. } => "cooldown",
            Self::Open { .. } => "open",
            Self::HalfOpen { .. } => "half-open",
        }
    }

    fn available(self, now: Instant) -> bool {
        match self {
            Self::Closed => true,
            Self::Cooldown { since, delay } => now.saturating_duration_since(since) >= delay,
            Self::Open { since } => now.saturating_duration_since(since) >= PROBE_DELAY,
            Self::HalfOpen { .. } => false,
        }
    }
}

impl ProviderHealth {
    fn transition(&mut self, state: Health) {
        self.state = state;
        // An earlier in-flight request must not close a newer circuit or probe.
        self.generation = self.generation.wrapping_add(1);
    }

    fn complete(&mut self, outcome: Outcome, now: Instant) {
        match outcome {
            Outcome::Success => {
                self.consecutive_failures = 0;
                self.rate_limit_streak = 0;
                if matches!(self.state, Health::HalfOpen { .. }) {
                    self.transition(Health::Closed);
                }
            }
            Outcome::RateLimited(retry_after) => {
                let backoff = Duration::from_secs(15 << self.rate_limit_streak);
                self.rate_limit_streak = (self.rate_limit_streak + 1).min(2);
                self.consecutive_failures = 0;
                self.transition(Health::Cooldown {
                    since: now,
                    delay: retry_after.unwrap_or(backoff).min(MAX_COOLDOWN),
                });
            }
            Outcome::GatewayFailure => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= FAILURE_THRESHOLD
                    || matches!(self.state, Health::HalfOpen { .. })
                {
                    self.transition(Health::Open { since: now });
                }
            }
        }
    }
}

pub enum Outcome {
    Success,
    RateLimited(Option<Duration>),
    GatewayFailure,
}

/// A selected upstream attempt. Dropping an unfinished probe releases its slot.
#[must_use]
pub struct Attempt<'a> {
    router: &'a Router,
    index: usize,
    generation: u64,
    probe: bool,
    finished: bool,
}

impl Attempt<'_> {
    pub fn provider(&self) -> &Provider {
        &self.router.providers[self.index]
    }

    pub fn finish(self, outcome: Outcome) -> &'static str {
        self.finish_at(outcome, Instant::now())
    }

    fn finish_at(mut self, outcome: Outcome, now: Instant) -> &'static str {
        self.finished = true;
        let mut state = self.router.state.lock();
        let health = &mut state.providers[self.index];
        if health.generation == self.generation {
            health.complete(outcome, now);
        }
        health.state.label()
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if self.finished || !self.probe {
            return;
        }

        let mut state = self.router.state.lock();
        let health = &mut state.providers[self.index];
        let Health::HalfOpen { opened_at } = health.state else {
            return;
        };
        if health.generation == self.generation {
            health.transition(Health::Open { since: opened_at });
        }
    }
}

impl Router {
    pub fn new(config: &Config) -> Self {
        let providers = config.providers.clone();
        let provider_indices: HashMap<_, _> = providers
            .iter()
            .enumerate()
            .map(|(index, provider)| (provider.name.as_str(), index))
            .collect();
        let mut pools = Vec::with_capacity(config.routes.len().max(1));
        let mut routes = Vec::with_capacity(config.routes.len());

        for route in &config.routes {
            let members: Vec<_> = route
                .providers
                .iter()
                .filter_map(|name| provider_indices.get(name.as_str()).copied())
                .collect();
            routes.push(RouteEntry {
                route: route.clone(),
                protocols: members.iter().map(|&i| providers[i].protocol).collect(),
            });
            pools.push(Self::weighted_pool(members, &providers));
        }

        let members = if routes.is_empty() {
            let all: Vec<_> = (0..providers.len()).collect();
            pools.push(Self::weighted_pool(all.clone(), &providers));
            all
        } else {
            let mut seen = HashSet::new();
            pools
                .iter()
                .flatten()
                .map(|entry| entry.index)
                .filter(|index| seen.insert(*index))
                .collect()
        };
        let discovery_pool = pools.len();
        let listing_protocols = members.iter().map(|&i| providers[i].protocol).collect();
        pools.push(Self::weighted_pool(members, &providers));

        let health = (0..providers.len())
            .map(|_| ProviderHealth::default())
            .collect();
        Self {
            providers,
            routes,
            discovery_pool,
            listing_protocols,
            state: Mutex::new(RoutingState {
                providers: health,
                pools,
            }),
        }
    }

    fn weighted_pool(mut indices: Vec<usize>, providers: &[Provider]) -> Vec<WeightedProvider> {
        // Stable sort by (tier, protocol == OpenAi) so native Anthropic precedes bridged OpenAi in the same tier.
        indices.sort_by_key(|&i| (providers[i].tier, providers[i].protocol == Protocol::OpenAi));
        indices
            .into_iter()
            .map(|index| WeightedProvider {
                index,
                current_weight: 0,
            })
            .collect()
    }

    pub fn select(
        &self,
        protocol: Protocol,
        model: &str,
        excluded: &HashSet<String>,
    ) -> Option<Attempt<'_>> {
        self.select_with_options(protocol, model, excluded, false, 1, Instant::now())
    }

    pub fn select_for_request(
        &self,
        protocol: Protocol,
        model: &str,
        excluded: &HashSet<String>,
        allow_bridge: bool,
        min_tier: u32,
    ) -> Option<Attempt<'_>> {
        self.select_with_options(
            protocol,
            model,
            excluded,
            allow_bridge,
            min_tier.max(1),
            Instant::now(),
        )
    }

    /// Returns whether this router can resolve a bridged OpenAI provider for an Anthropic request
    /// when no native Anthropic provider is available (used for count_tokens estimation).
    pub fn has_anthropic_bridge_only(&self, model: &str) -> bool {
        if self.routes.is_empty() {
            let has_anthropic = self
                .providers
                .iter()
                .any(|p| p.protocol == Protocol::Anthropic);
            let has_openai = self
                .providers
                .iter()
                .any(|p| p.protocol == Protocol::OpenAi);
            return !has_anthropic && has_openai;
        }
        let native = self.routes.iter().any(|entry| {
            entry.protocols.contains(&Protocol::Anthropic) && entry.route.matches(model)
        });
        let bridged = self
            .routes
            .iter()
            .any(|entry| entry.protocols.contains(&Protocol::OpenAi) && entry.route.matches(model));
        !native && bridged
    }

    #[cfg(test)]
    fn select_at(
        &self,
        protocol: Protocol,
        model: &str,
        excluded: &HashSet<String>,
        now: Instant,
    ) -> Option<Attempt<'_>> {
        self.select_with_options(protocol, model, excluded, false, 1, now)
    }

    fn select_with_options(
        &self,
        protocol: Protocol,
        model: &str,
        excluded: &HashSet<String>,
        allow_bridge: bool,
        min_tier: u32,
        now: Instant,
    ) -> Option<Attempt<'_>> {
        let bridge_enabled = allow_bridge && protocol == Protocol::Anthropic;
        // With explicit rules, prefer the first matching route with native protocol;
        // when bridging Anthropic -> OpenAI, allow mixed-protocol routes or OpenAI-only routes.
        let pool_index = if self.routes.is_empty() {
            0
        } else {
            self.routes
                .iter()
                .position(|entry| entry.protocols.contains(&protocol) && entry.route.matches(model))
                .or_else(|| {
                    bridge_enabled.then(|| {
                        self.routes.iter().position(|entry| {
                            entry.protocols.contains(&Protocol::OpenAi)
                                && entry.route.matches(model)
                        })
                    })?
                })?
        };

        let implicit = self.routes.is_empty();
        self.select_pool(
            pool_index,
            protocol,
            model,
            excluded,
            bridge_enabled,
            implicit,
            min_tier,
            now,
        )
    }

    pub fn select_listing(&self, excluded: &HashSet<String>) -> Option<Attempt<'_>> {
        self.select_listing_for(self.default_listing_protocol(), excluded)
    }

    pub(crate) fn default_listing_protocol(&self) -> Protocol {
        if self.supports_listing(Protocol::OpenAi) {
            Protocol::OpenAi
        } else if self.supports_listing(Protocol::Anthropic) {
            Protocol::Anthropic
        } else if self.supports_listing(Protocol::Gemini) {
            Protocol::Gemini
        } else {
            Protocol::OpenAi
        }
    }

    pub(crate) fn supports_listing(&self, protocol: Protocol) -> bool {
        self.listing_protocols.contains(&protocol)
    }

    pub(crate) fn select_listing_for(
        &self,
        protocol: Protocol,
        excluded: &HashSet<String>,
    ) -> Option<Attempt<'_>> {
        self.select_pool(
            self.discovery_pool,
            protocol,
            "",
            excluded,
            false,
            false,
            1,
            Instant::now(),
        )
    }

    pub fn health_snapshot(&self) -> Vec<(String, &'static str)> {
        let now = Instant::now();
        let state = self.state.lock();
        self.providers
            .iter()
            .zip(&state.providers)
            .map(|(provider, health)| {
                let label = match health.state {
                    Health::Cooldown { .. } if health.state.available(now) => "closed",
                    Health::Open { .. } if health.state.available(now) => "half-open",
                    value => value.label(),
                };
                (provider.name.clone(), label)
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn select_pool(
        &self,
        pool_index: usize,
        protocol: Protocol,
        model: &str,
        excluded: &HashSet<String>,
        bridge_enabled: bool,
        implicit: bool,
        min_tier: u32,
        now: Instant,
    ) -> Option<Attempt<'_>> {
        let mut state = self.state.lock();
        let RoutingState { providers, pools } = &mut *state;
        let pool = &mut pools[pool_index];

        let min_native_tier = if bridge_enabled && implicit {
            pool.iter()
                .map(|entry| &self.providers[entry.index])
                .filter(|p| p.protocol == Protocol::Anthropic)
                .map(|p| p.tier)
                .min()
        } else {
            None
        };

        let mut best: Option<usize> = None;
        let mut best_weight = i64::MIN;
        let mut chosen_rank: Option<(u32, bool)> = None;
        let mut total_weight = 0;

        for (slot, weighted) in pool.iter_mut().enumerate() {
            let provider = &self.providers[weighted.index];
            if provider.tier < min_tier {
                continue;
            }
            let is_bridged = provider.protocol != protocol;
            if is_bridged {
                if !bridge_enabled || provider.protocol != Protocol::OpenAi {
                    continue;
                }
                if implicit
                    && let Some(native_tier) = min_native_tier
                    && provider.tier <= native_tier
                    && min_tier == 1
                    && !provider.model_map.contains_key(model)
                {
                    continue;
                }
            }
            let rank = (provider.tier, is_bridged);
            if chosen_rank.is_some_and(|best_rank| rank > best_rank) {
                break;
            }
            if excluded.contains(&provider.name) || !providers[weighted.index].state.available(now)
            {
                continue;
            }

            chosen_rank = Some(rank);
            let weight = i64::from(provider.weight);
            weighted.current_weight += weight;
            total_weight += weight;
            if weighted.current_weight > best_weight {
                best = Some(slot);
                best_weight = weighted.current_weight;
            }
        }

        let chosen = &mut pool[best?];
        chosen.current_weight -= total_weight;
        let health = &mut providers[chosen.index];
        let mut probe = false;
        match health.state {
            Health::Cooldown { .. } => health.transition(Health::Closed),
            Health::Open { since } => {
                health.transition(Health::HalfOpen { opened_at: since });
                probe = true;
            }
            Health::Closed | Health::HalfOpen { .. } => {}
        }

        Some(Attempt {
            router: self,
            index: chosen.index,
            generation: health.generation,
            probe,
            finished: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_retry_after_and_reports_expired_states_without_another_request() {
        let router = single_provider();
        let excluded = HashSet::new();
        let now = Instant::now();
        let attempt = router
            .select_at(Protocol::Anthropic, "model", &excluded, now)
            .unwrap();
        attempt.finish_at(Outcome::RateLimited(Some(Duration::from_secs(86400))), now);
        assert_eq!(router.health_snapshot()[0].1, "cooldown");
        assert!(
            router
                .select_at(Protocol::Anthropic, "model", &excluded, now + MAX_COOLDOWN)
                .is_some()
        );

        let previous = now - Duration::from_secs(10);
        router
            .select_at(Protocol::Anthropic, "model", &excluded, now)
            .unwrap()
            .finish_at(Outcome::RateLimited(Some(Duration::from_secs(1))), previous);
        assert_eq!(router.health_snapshot()[0].1, "closed");
    }

    #[test]
    fn distributes_requests_with_smooth_weighted_round_robin() {
        let config = Config::from_yaml(
            "
providers:
  - { name: a, protocol: anthropic, base_url: 'http://localhost:8001', weight: 5 }
  - { name: b, protocol: anthropic, base_url: 'http://localhost:8002', weight: 2 }
  - { name: c, protocol: anthropic, base_url: 'http://localhost:8003', weight: 1 }
",
        )
        .unwrap();
        let router = Router::new(&config);
        let expected = ["a", "b", "a", "a", "c", "a", "b", "a"];
        for name in expected.into_iter().cycle().take(16) {
            let selected = router
                .select(Protocol::Anthropic, "model", &HashSet::new())
                .unwrap();
            assert_eq!(selected.provider().name, name);
            selected.finish(Outcome::Success);
        }
    }

    #[test]
    fn uses_next_tier_when_primary_is_excluded_or_cooling_down() {
        let config = Config::from_yaml(
            "
providers:
  - { name: backup, protocol: anthropic, base_url: 'http://localhost:8002', tier: 2, weight: 50 }
  - { name: main, protocol: anthropic, base_url: 'http://localhost:8001', tier: 1 }
",
        )
        .unwrap();
        let router = Router::new(&config);
        let exclusions = HashSet::new();
        let when = Instant::now();
        let selected = router
            .select_at(Protocol::Anthropic, "model", &exclusions, when)
            .unwrap();
        assert_eq!(selected.provider().name, "main");

        let fallback = router
            .select_at(
                Protocol::Anthropic,
                "model",
                &HashSet::from(["main".to_owned()]),
                when,
            )
            .unwrap();
        assert_eq!(fallback.provider().name, "backup");
        fallback.finish_at(Outcome::Success, when);

        selected.finish_at(Outcome::RateLimited(Some(Duration::from_secs(7))), when);
        let fallback = router
            .select_at(
                Protocol::Anthropic,
                "model",
                &exclusions,
                when + Duration::from_secs(6),
            )
            .unwrap();
        assert_eq!(fallback.provider().name, "backup");
        fallback.finish_at(Outcome::Success, when + Duration::from_secs(6));

        let recovered = router
            .select_at(
                Protocol::Anthropic,
                "model",
                &exclusions,
                when + Duration::from_secs(7),
            )
            .unwrap();
        assert_eq!(recovered.provider().name, "main");
        recovered.finish_at(Outcome::Success, when + Duration::from_secs(7));
    }

    #[test]
    fn explicit_routes_match_model_and_protocol_in_order() {
        let config = Config::from_yaml(
            "
providers:
  - { name: main, protocol: anthropic, base_url: 'http://localhost:8001' }
  - { name: peer, protocol: anthropic, base_url: 'http://localhost:8002' }
  - { name: backup, protocol: anthropic, base_url: 'http://localhost:8003' }
  - { name: relay, protocol: openai, base_url: 'http://localhost:8004' }
routes:
  - { match_model: 'claude-*', providers: [peer, main] }
  - { match_model: 'claude-*', providers: [backup] }
  - { match_model: 'claude-*', providers: [relay] }
",
        )
        .unwrap();
        let router = Router::new(&config);
        let no_exclusions = HashSet::new();
        let anthropic = router
            .select(Protocol::Anthropic, "claude-model", &no_exclusions)
            .unwrap();
        assert_eq!(anthropic.provider().name, "peer");
        anthropic.finish(Outcome::Success);
        let openai = router
            .select(Protocol::OpenAi, "claude-model", &no_exclusions)
            .unwrap();
        assert_eq!(openai.provider().name, "relay");
        openai.finish(Outcome::Success);

        let excluded = HashSet::from(["peer".to_owned(), "main".to_owned()]);
        assert!(
            router
                .select(Protocol::Anthropic, "claude-model", &excluded)
                .is_none()
        );
        assert!(
            router
                .select(Protocol::Anthropic, "other", &no_exclusions)
                .is_none()
        );
    }

    #[test]
    fn increases_cooldown_until_an_attempt_succeeds() {
        let router = single_provider();
        let excluded = HashSet::new();
        let mut when = Instant::now();
        let select = |when| router.select_at(Protocol::Anthropic, "model", &excluded, when);

        for delay in [15, 30, 60, 60] {
            select(when)
                .unwrap()
                .finish_at(Outcome::RateLimited(None), when);
            assert!(select(when + Duration::from_secs(delay - 1)).is_none());
            when += Duration::from_secs(delay);
        }

        select(when).unwrap().finish_at(Outcome::Success, when);
        select(when)
            .unwrap()
            .finish_at(Outcome::RateLimited(None), when);
        assert!(select(when + Duration::from_secs(14)).is_none());
        assert!(select(when + Duration::from_secs(15)).is_some());
    }

    #[test]
    fn probes_open_circuit_once_and_ignores_stale_success() {
        let router = single_provider();
        let excluded = HashSet::new();
        let when = Instant::now();
        let select = |when| router.select_at(Protocol::Anthropic, "model", &excluded, when);
        let stale = select(when).unwrap();

        for _ in 0..2 {
            select(when)
                .unwrap()
                .finish_at(Outcome::GatewayFailure, when);
        }
        select(when).unwrap().finish_at(Outcome::Success, when);
        for _ in 0..3 {
            select(when)
                .unwrap()
                .finish_at(Outcome::GatewayFailure, when);
        }
        stale.finish_at(Outcome::Success, when);
        assert!(select(when + Duration::from_secs(29)).is_none());

        let probe_time = when + PROBE_DELAY;
        let probe = select(probe_time).unwrap();
        assert!(select(probe_time).is_none());
        drop(probe);
        select(probe_time)
            .unwrap()
            .finish_at(Outcome::GatewayFailure, probe_time);
        assert!(select(probe_time + Duration::from_secs(29)).is_none());

        let recovery_time = probe_time + PROBE_DELAY;
        select(recovery_time)
            .unwrap()
            .finish_at(Outcome::Success, recovery_time);
        let first = select(recovery_time).unwrap();
        assert!(select(recovery_time).is_some());
        first.finish_at(Outcome::Success, recovery_time);
    }

    fn single_provider() -> Router {
        let config = Config::from_yaml(
            "providers: [{ name: main, protocol: anthropic, base_url: 'http://localhost:8001' }]",
        )
        .unwrap();
        Router::new(&config)
    }

    #[test]
    fn bridges_anthropic_to_openai_fallback_and_respects_min_tier() {
        let config = Config::from_yaml(
            "
providers:
  - { name: claude-main, protocol: anthropic, base_url: 'http://localhost:8001', tier: 1 }
  - { name: deepseek-fallback, protocol: openai, base_url: 'http://localhost:8002', tier: 2 }
routes:
  - { match_model: 'claude-*', providers: [claude-main, deepseek-fallback] }
",
        )
        .unwrap();
        let router = Router::new(&config);
        let excluded = HashSet::new();

        // Normal tier 1 selects native Anthropic
        let first = router
            .select_for_request(Protocol::Anthropic, "claude-sonnet-4-6", &excluded, true, 1)
            .unwrap();
        assert_eq!(first.provider().name, "claude-main");
        first.finish(Outcome::RateLimited(Some(Duration::from_secs(60))));

        // After 429 cooldown, automatically bridges to tier 2 OpenAI provider
        let fallback = router
            .select_for_request(Protocol::Anthropic, "claude-sonnet-4-6", &excluded, true, 1)
            .unwrap();
        assert_eq!(fallback.provider().name, "deepseek-fallback");
        assert_eq!(fallback.provider().protocol, Protocol::OpenAi);
        fallback.finish(Outcome::Success);

        // Budget fallback_min_tier = 2 skips healthy tier 1
        let router2 = Router::new(&config);
        let downgraded = router2
            .select_for_request(Protocol::Anthropic, "claude-sonnet-4-6", &excluded, true, 2)
            .unwrap();
        assert_eq!(downgraded.provider().name, "deepseek-fallback");
        downgraded.finish(Outcome::Success);
    }
}
