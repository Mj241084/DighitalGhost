//! Per-endpoint circuit breaker (§24.2).

use std::collections::HashMap;
use std::sync::Mutex;

/// Circuit state of one endpoint / host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Healthy: requests are attempted normally.
    Closed,
    /// Tripped: requests fail fast until the open window elapses.
    Open,
    /// Open window elapsed: the next request is used as a test.
    HalfOpen,
}

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    failures: u32,
    opened_at: Option<i64>,
}

/// Tracks consecutive network failures per endpoint (§24.2).
#[derive(Debug)]
pub struct CircuitRegistry {
    entries: Mutex<HashMap<String, Entry>>,
    failure_threshold: u32,
    open_ms: i64,
}

impl CircuitRegistry {
    /// Creates a registry with `net.circuit_failures` / `net.circuit_open_s` (§28.11).
    #[must_use]
    pub fn new(failure_threshold: u32, open_s: u64) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            failure_threshold: failure_threshold.max(1),
            open_ms: i64::try_from(open_s)
                .unwrap_or(i64::MAX)
                .saturating_mul(1000),
        }
    }

    fn state_of(&self, entry: &Entry, now: i64) -> CircuitState {
        if entry.failures < self.failure_threshold {
            return CircuitState::Closed;
        }
        match entry.opened_at {
            Some(opened_at) if now.saturating_sub(opened_at) >= self.open_ms => {
                CircuitState::HalfOpen
            }
            Some(_) => CircuitState::Open,
            None => CircuitState::Closed,
        }
    }

    /// Current state of a key (endpoint id).
    #[must_use]
    pub fn state(&self, key: &str, now: i64) -> CircuitState {
        let entries = self.entries.lock().expect("circuit registry poisoned");
        entries
            .get(key)
            .map_or(CircuitState::Closed, |entry| self.state_of(entry, now))
    }

    /// True when requests to this key must fail fast.
    #[must_use]
    pub fn is_open(&self, key: &str, now: i64) -> bool {
        self.state(key, now) == CircuitState::Open
    }

    /// Records a success, closing the circuit.
    pub fn record_success(&self, key: &str) {
        let mut entries = self.entries.lock().expect("circuit registry poisoned");
        entries.remove(key);
    }

    /// Records a network failure and returns the resulting state.
    pub fn record_failure(&self, key: &str, now: i64) -> CircuitState {
        let mut entries = self.entries.lock().expect("circuit registry poisoned");
        let entry = entries.entry(key.to_owned()).or_default();
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= self.failure_threshold && entry.opened_at.is_none() {
            entry.opened_at = Some(now);
        }
        self.state_of(entry, now)
    }

    /// True when every key is currently open (drives `waiting_network`, §24.3).
    #[must_use]
    pub fn all_open(&self, keys: &[String], now: i64) -> bool {
        !keys.is_empty()
            && keys
                .iter()
                .all(|key| self.state(key, now) == CircuitState::Open)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_threshold_and_half_opens_after_window() {
        let registry = CircuitRegistry::new(3, 30);
        let now = 1_000_000;
        assert_eq!(registry.state("ep", now), CircuitState::Closed);
        assert_eq!(registry.record_failure("ep", now), CircuitState::Closed);
        assert_eq!(registry.record_failure("ep", now), CircuitState::Closed);
        assert_eq!(registry.record_failure("ep", now), CircuitState::Open);
        assert!(registry.is_open("ep", now));
        // Still inside the open window.
        assert!(registry.is_open("ep", now + 29_000));
        assert_eq!(registry.state("ep", now + 30_000), CircuitState::HalfOpen);
        assert!(!registry.is_open("ep", now + 30_000));

        registry.record_success("ep");
        assert_eq!(registry.state("ep", now + 30_000), CircuitState::Closed);
    }

    #[test]
    fn all_open_requires_every_key_open() {
        let registry = CircuitRegistry::new(1, 30);
        let now = 0;
        let keys = vec!["a".to_owned(), "b".to_owned()];
        assert!(!registry.all_open(&keys, now));
        registry.record_failure("a", now);
        assert!(!registry.all_open(&keys, now));
        registry.record_failure("b", now);
        assert!(registry.all_open(&keys, now));
        assert!(!registry.all_open(&[], now));
    }
}
