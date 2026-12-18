//! Count-based circuit breaker for synchronous calls to a remote dependency,
//! with resilience4j's states, settings and metric names.
//!
//! The caller holds a [`Permit`] for one call and records a success, a
//! failure, or an ignored outcome (a 4xx); a permit dropped without any of
//! them (a cancelled call) records nothing.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Deserialize;

/// Breaker settings, `<section>.breaker` in a service's configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BreakerConfig {
    pub enabled: bool,
    /// Percent of failed calls, 1 to 100, that opens the circuit.
    pub failure_rate: u8,
    /// Outcomes kept while closed.
    pub window: usize,
    /// Outcomes needed before the failure rate counts.
    pub min_calls: usize,
    /// How long the circuit stays open.
    pub open_ms: u64,
    /// Calls let through while half-open.
    pub half_open_calls: usize,
}

/// The circuit is open or its half-open calls are taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("circuit open")]
pub struct Rejected {
    /// When a call may be tried again.
    pub retry_after: Duration,
}

/// What a refused half-open call is told to wait: one probe's worth.
const HALF_OPEN_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Closed,
    Open { until: Instant },
    HalfOpen,
}

impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open { .. } => "open",
            Self::HalfOpen => "half_open",
        }
    }
}

#[derive(Debug)]
struct State {
    phase: Phase,
    /// `true` for a failure; closed: the window, half-open: the probes.
    outcomes: VecDeque<bool>,
    /// Half-open calls let through and not yet recorded or dropped.
    in_flight: usize,
    /// Counts phase changes; a permit from an earlier phase records nothing.
    generation: u64,
}

#[derive(Debug)]
pub struct CircuitBreaker {
    name: &'static str,
    cfg: BreakerConfig,
    state: Mutex<State>,
}

const STATES: [&str; 3] = ["closed", "open", "half_open"];

impl CircuitBreaker {
    pub fn new(name: &'static str, cfg: BreakerConfig) -> Arc<Self> {
        let given = cfg.clone();
        let cfg = BreakerConfig {
            failure_rate: cfg.failure_rate.clamp(1, 100),
            window: cfg.window.max(1),
            min_calls: cfg.min_calls.clamp(1, cfg.window.max(1)),
            half_open_calls: cfg.half_open_calls.max(1),
            ..cfg
        };
        if cfg != given {
            tracing::warn!(breaker = name, ?given, used = ?cfg, "breaker settings out of range");
        }
        let breaker = Arc::new(Self {
            name,
            cfg,
            state: Mutex::new(State {
                phase: Phase::Closed,
                outcomes: VecDeque::new(),
                in_flight: 0,
                generation: 0,
            }),
        });
        if breaker.cfg.enabled {
            breaker.export(Phase::Closed);
        }
        breaker
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Lets one call through, or refuses it while the circuit is open.
    pub fn try_acquire(self: &Arc<Self>) -> Result<Permit, Rejected> {
        self.acquire_at(Instant::now())
    }

    /// How long a call made now would have to wait to be let through:
    /// the time left while open, a probe's worth while the half-open calls
    /// are taken, nothing otherwise.
    pub fn retry_hint(&self) -> Option<Duration> {
        self.hint_at(&self.lock(), Instant::now())
    }

    fn hint_at(&self, state: &State, now: Instant) -> Option<Duration> {
        if !self.cfg.enabled {
            return None;
        }
        match state.phase {
            Phase::Open { until } if now < until => Some(until - now),
            Phase::HalfOpen
                if state.outcomes.len() + state.in_flight >= self.cfg.half_open_calls =>
            {
                Some(HALF_OPEN_RETRY)
            }
            _ => None,
        }
    }

    fn acquire_at(self: &Arc<Self>, now: Instant) -> Result<Permit, Rejected> {
        if !self.cfg.enabled {
            return Ok(Permit::untracked());
        }
        let mut state = self.lock();
        if let Some(retry_after) = self.hint_at(&state, now) {
            drop(state);
            self.refused();
            return Err(Rejected { retry_after });
        }
        if matches!(state.phase, Phase::Open { .. }) {
            self.enter(&mut state, Phase::HalfOpen);
        }
        if state.phase == Phase::HalfOpen {
            state.in_flight += 1;
        }
        Ok(Permit::tracked(self, state.generation))
    }

    fn record_at(&self, generation: u64, failed: Option<bool>, now: Instant) {
        let mut state = self.lock();
        if generation != state.generation {
            return;
        }
        match state.phase {
            Phase::HalfOpen => {
                state.in_flight = state.in_flight.saturating_sub(1);
                let Some(failed) = failed else { return };
                state.outcomes.push_back(failed);
                if state.outcomes.len() >= self.cfg.half_open_calls {
                    let next = if self.over_threshold(&state.outcomes) {
                        Phase::Open {
                            until: now + Duration::from_millis(self.cfg.open_ms),
                        }
                    } else {
                        Phase::Closed
                    };
                    self.enter(&mut state, next);
                }
            }
            Phase::Closed => {
                let Some(failed) = failed else { return };
                state.outcomes.push_back(failed);
                while state.outcomes.len() > self.cfg.window {
                    state.outcomes.pop_front();
                }
                if state.outcomes.len() >= self.cfg.min_calls
                    && self.over_threshold(&state.outcomes)
                {
                    let until = now + Duration::from_millis(self.cfg.open_ms);
                    self.enter(&mut state, Phase::Open { until });
                }
            }
            // Calls are refused while open, so none carries this generation.
            Phase::Open { .. } => {}
        }
    }

    fn over_threshold(&self, outcomes: &VecDeque<bool>) -> bool {
        let failed = outcomes.iter().filter(|f| **f).count();
        failed * 100 >= usize::from(self.cfg.failure_rate) * outcomes.len()
    }

    fn enter(&self, state: &mut State, phase: Phase) {
        let rate = rate(&state.outcomes);
        state.phase = phase;
        state.generation += 1;
        state.outcomes.clear();
        state.in_flight = 0;
        match phase {
            Phase::Open { .. } => tracing::warn!(
                breaker = self.name,
                failure_rate = rate,
                open_ms = self.cfg.open_ms,
                "circuit opened"
            ),
            Phase::HalfOpen => tracing::info!(breaker = self.name, "circuit half-open"),
            Phase::Closed => tracing::info!(breaker = self.name, "circuit closed"),
        }
        self.export(phase);
    }

    fn export(&self, phase: Phase) {
        for state in STATES {
            let value = if state == phase.label() { 1.0 } else { 0.0 };
            metrics::gauge!("resilience4j_circuitbreaker_state", "name" => self.name, "state" => state)
                .set(value);
        }
    }

    fn refused(&self) {
        metrics::counter!(
            "resilience4j_circuitbreaker_not_permitted_calls_total",
            "name" => self.name,
            "kind" => "not_permitted"
        )
        .increment(1);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The state stays consistent at every step, so a panic elsewhere leaves it usable.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn rate(outcomes: &VecDeque<bool>) -> u64 {
    if outcomes.is_empty() {
        return 0;
    }
    (outcomes.iter().filter(|f| **f).count() * 100 / outcomes.len()) as u64
}

/// One call let through. Record its outcome, or drop it to record nothing.
#[must_use = "record the outcome with success() or failure()"]
#[derive(Debug)]
pub struct Permit {
    breaker: Option<Arc<CircuitBreaker>>,
    generation: u64,
    started: Instant,
}

impl Permit {
    fn tracked(breaker: &Arc<CircuitBreaker>, generation: u64) -> Self {
        Self {
            breaker: Some(breaker.clone()),
            generation,
            started: Instant::now(),
        }
    }

    fn untracked() -> Self {
        Self {
            breaker: None,
            generation: 0,
            started: Instant::now(),
        }
    }

    pub fn success(mut self) {
        self.finish(Outcome::Successful, Instant::now());
    }

    pub fn failure(mut self) {
        self.finish(Outcome::Failed, Instant::now());
    }

    /// An answer that says nothing about the dependency's health, such as a 4xx.
    pub fn ignore(mut self) {
        self.finish(Outcome::Ignored, Instant::now());
    }

    fn finish(&mut self, outcome: Outcome, now: Instant) {
        if let Some(breaker) = self.breaker.take() {
            if let Some(kind) = outcome.kind() {
                metrics::histogram!(
                    "resilience4j_circuitbreaker_calls_seconds",
                    "name" => breaker.name,
                    "kind" => kind
                )
                .record(now.saturating_duration_since(self.started).as_secs_f64());
            }
            breaker.record_at(self.generation, outcome.failed(), now);
        }
    }
}

/// How a call let through ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Successful,
    Failed,
    Ignored,
    Cancelled,
}

impl Outcome {
    /// resilience4j's `kind` label of the calls timer; a cancelled call is not timed.
    fn kind(self) -> Option<&'static str> {
        match self {
            Self::Successful => Some("successful"),
            Self::Failed => Some("failed"),
            Self::Ignored => Some("ignored"),
            Self::Cancelled => None,
        }
    }

    /// What the window keeps: `None` for an outcome it does not count.
    fn failed(self) -> Option<bool> {
        match self {
            Self::Successful => Some(false),
            Self::Failed => Some(true),
            Self::Ignored | Self::Cancelled => None,
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.finish(Outcome::Cancelled, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> BreakerConfig {
        BreakerConfig {
            enabled: true,
            failure_rate: 50,
            window: 4,
            min_calls: 4,
            open_ms: 1_000,
            half_open_calls: 2,
        }
    }

    fn record(b: &Arc<CircuitBreaker>, now: Instant, failed: bool) {
        let mut p = b.acquire_at(now).expect("let through");
        p.finish(
            if failed {
                Outcome::Failed
            } else {
                Outcome::Successful
            },
            now,
        );
    }

    fn phase(b: &CircuitBreaker) -> Phase {
        b.lock().phase
    }

    #[test]
    fn stays_closed_until_the_minimum_number_of_calls() {
        let b = CircuitBreaker::new("t", cfg());
        let now = Instant::now();
        for _ in 0..3 {
            record(&b, now, true);
        }
        assert_eq!(phase(&b), Phase::Closed);
        record(&b, now, true);
        assert!(matches!(phase(&b), Phase::Open { .. }));
    }

    #[test]
    fn opens_at_the_failure_rate_and_refuses_with_the_time_left() {
        let b = CircuitBreaker::new("t", cfg());
        let now = Instant::now();
        for failed in [false, false, true, true] {
            record(&b, now, failed);
        }
        let later = now + Duration::from_millis(400);
        let refused = b.acquire_at(later).unwrap_err();
        assert_eq!(refused.retry_after, Duration::from_millis(600));
    }

    #[test]
    fn a_rate_below_the_threshold_keeps_it_closed() {
        let b = CircuitBreaker::new("t", cfg());
        let now = Instant::now();
        for failed in [false, false, false, true, false, false] {
            record(&b, now, failed);
        }
        assert_eq!(phase(&b), Phase::Closed);
    }

    fn opened() -> (Arc<CircuitBreaker>, Instant) {
        let b = CircuitBreaker::new("t", cfg());
        let now = Instant::now();
        for _ in 0..4 {
            record(&b, now, true);
        }
        (b, now + Duration::from_millis(1_000))
    }

    #[test]
    fn half_open_lets_a_few_calls_through_and_closes_on_success() {
        let (b, after) = opened();
        let mut first = b.acquire_at(after).unwrap();
        assert_eq!(phase(&b), Phase::HalfOpen);
        let mut second = b.acquire_at(after).unwrap();
        assert_eq!(
            b.acquire_at(after).unwrap_err().retry_after,
            HALF_OPEN_RETRY
        );
        first.finish(Outcome::Successful, after);
        second.finish(Outcome::Successful, after);
        assert_eq!(phase(&b), Phase::Closed);
        assert!(
            b.lock().outcomes.is_empty(),
            "a closed circuit starts afresh"
        );
    }

    #[test]
    fn half_open_opens_again_on_failures() {
        let (b, after) = opened();
        record(&b, after, true);
        record(&b, after, false);
        assert!(
            matches!(phase(&b), Phase::Open { until } if until == after + Duration::from_millis(1_000))
        );
    }

    #[test]
    fn a_dropped_permit_records_nothing_and_frees_its_half_open_place() {
        let b = CircuitBreaker::new("t", cfg());
        let now = Instant::now();
        for _ in 0..10 {
            drop(b.acquire_at(now).unwrap());
        }
        assert!(b.lock().outcomes.is_empty());

        let (b, after) = opened();
        drop(b.acquire_at(after).unwrap());
        drop(b.acquire_at(after).unwrap());
        assert!(b.acquire_at(after).is_ok(), "both places are free again");
    }

    #[test]
    fn a_call_from_before_the_circuit_opened_is_not_counted_after() {
        let b = CircuitBreaker::new("t", cfg());
        let now = Instant::now();
        let mut late = b.acquire_at(now).unwrap();
        for _ in 0..4 {
            record(&b, now, true);
        }
        let after = now + Duration::from_millis(1_000);
        let _probe = b.acquire_at(after).unwrap();
        late.finish(Outcome::Successful, after);
        assert_eq!(phase(&b), Phase::HalfOpen);
        assert_eq!(b.lock().in_flight, 1);
    }

    #[test]
    fn a_disabled_breaker_lets_everything_through() {
        let b = CircuitBreaker::new(
            "t",
            BreakerConfig {
                enabled: false,
                ..cfg()
            },
        );
        let now = Instant::now();
        for _ in 0..10 {
            record(&b, now, true);
        }
        assert_eq!(phase(&b), Phase::Closed);
    }

    #[test]
    fn retry_hint_reports_only_while_calls_are_refused() {
        let b = CircuitBreaker::new("t", cfg());
        assert_eq!(b.retry_hint(), None);
        let now = Instant::now();
        for _ in 0..4 {
            record(&b, now, true);
        }
        assert!(
            b.retry_hint()
                .is_some_and(|d| d <= Duration::from_millis(1_000))
        );

        let (b, after) = opened();
        let _first = b.acquire_at(after).unwrap();
        let _second = b.acquire_at(after).unwrap();
        assert_eq!(b.hint_at(&b.lock(), after), Some(HALF_OPEN_RETRY));
    }

    #[test]
    fn the_state_is_exported_before_any_change() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let _b = CircuitBreaker::new("exported", cfg());
            let _off = CircuitBreaker::new(
                "off",
                BreakerConfig {
                    enabled: false,
                    ..cfg()
                },
            );
        });
        let text = handle.render();
        assert!(
            text.contains(r#"resilience4j_circuitbreaker_state{name="exported",state="closed"} 1"#),
            "{text}"
        );
        assert!(text.contains(r#"state="open"} 0"#), "{text}");
        assert!(!text.contains(r#"name="off""#), "{text}");
    }

    #[test]
    fn calls_are_timed_by_outcome_under_the_resilience4j_name() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let b = CircuitBreaker::new("timed", cfg());
            b.try_acquire().unwrap().success();
            b.try_acquire().unwrap().success();
            b.try_acquire().unwrap().failure();
            b.try_acquire().unwrap().ignore();
            drop(b.try_acquire().unwrap());
            assert_eq!(b.lock().outcomes.len(), 3, "an ignored call is not counted");
        });
        let text = handle.render();
        let count = |kind: &str| {
            format!(
                r#"resilience4j_circuitbreaker_calls_seconds_count{{name="timed",kind="{kind}"}} "#
            )
        };
        assert!(text.contains(&(count("successful") + "2")), "{text}");
        assert!(text.contains(&(count("failed") + "1")), "{text}");
        assert!(
            text.contains(&(count("ignored") + "1")),
            "a cancelled call is not timed: {text}"
        );
    }

    #[test]
    fn refused_calls_are_counted_under_the_resilience4j_name() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let (b, _) = opened();
            let _ = b.acquire_at(Instant::now());
        });
        let text = handle.render();
        assert!(
            text.contains(
                r#"resilience4j_circuitbreaker_not_permitted_calls_total{name="t",kind="not_permitted"} 1"#
            ),
            "{text}"
        );
    }
}
