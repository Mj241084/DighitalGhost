//! Usage normalization, cost calculation, and usage reports (§7.5).

use serde::{Deserialize, Serialize};

/// Normalized token counts for one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RawUsage {
    /// Input tokens not served from cache.
    pub input_uncached: u64,
    /// Input tokens read from cache.
    pub cache_read: u64,
    /// Input tokens written to cache.
    pub cache_write: u64,
    /// Output tokens (including reasoning/thinking tokens).
    pub output: u64,
    /// Informational subset of `output`.
    pub reasoning: u64,
}

impl RawUsage {
    /// Total input tokens (uncached + cache read + cache write).
    #[must_use]
    pub fn input_total(&self) -> u64 {
        self.input_uncached
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// Cache hit rate in `[0, 1]`; 0 when there is no input.
    #[must_use]
    pub fn cache_hit_rate(&self) -> f64 {
        let total = self.input_total();
        if total == 0 {
            return 0.0;
        }
        self.cache_read as f64 / total as f64
    }
}

/// Per-model prices in USD per 1M tokens (`None` = unknown).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Prices {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// Result of a cost computation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CostResult {
    /// `None` when `price_in` or `price_out` is not configured.
    pub cost_usd: Option<f64>,
    /// True when a cache price fell back to the input price.
    pub cache_price_fallback: bool,
}

/// Computes cost per §7.5:
///
/// `cost = (input_uncached*price_in + cache_read*price_cache_read + cache_write*price_cache_write + output*price_out) / 1_000_000`
///
/// Missing `price_in` or `price_out` yields `None` (unpriced call).
#[must_use]
pub fn compute_cost(usage: &RawUsage, prices: &Prices) -> CostResult {
    let (Some(price_in), Some(price_out)) = (prices.input, prices.output) else {
        return CostResult {
            cost_usd: None,
            cache_price_fallback: false,
        };
    };

    let mut fallback = false;
    let cache_read_price = match prices.cache_read {
        Some(p) => p,
        None => {
            if usage.cache_read > 0 {
                fallback = true;
            }
            price_in
        }
    };
    let cache_write_price = match prices.cache_write {
        Some(p) => p,
        None => {
            if usage.cache_write > 0 {
                fallback = true;
            }
            price_in
        }
    };

    let cost = (usage.input_uncached as f64 * price_in
        + usage.cache_read as f64 * cache_read_price
        + usage.cache_write as f64 * cache_write_price
        + usage.output as f64 * price_out)
        / 1_000_000.0;

    CostResult {
        cost_usd: Some(cost),
        cache_price_fallback: fallback,
    }
}

/// One persisted `usage` row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub id: i64,
    pub session_id: String,
    pub run_id: String,
    pub profile: String,
    pub ts: i64,
    pub endpoint_id: Option<String>,
    pub model_id: Option<String>,
    pub key_id: Option<String>,
    pub usage: RawUsage,
    pub cost_usd: Option<f64>,
    pub latency_ms: Option<u64>,
    pub ok: bool,
    pub error_class: Option<String>,
    pub attempt: u32,
    pub estimated: bool,
}

/// Aggregate totals for a group.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotals {
    pub calls: u64,
    pub ok_calls: u64,
    pub failed_calls: u64,
    pub unpriced_calls: u64,
    pub input_uncached: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cost_usd: f64,
    pub cache_fallback_calls: u64,
}

impl UsageTotals {
    /// Adds one usage row into the totals.
    pub fn add(&mut self, row: &UsageRecord, cache_fallback: bool) {
        self.calls += 1;
        if row.ok {
            self.ok_calls += 1;
        } else {
            self.failed_calls += 1;
        }
        match row.cost_usd {
            Some(cost) => self.cost_usd += cost,
            None => self.unpriced_calls += 1,
        }
        if cache_fallback {
            self.cache_fallback_calls += 1;
        }
        self.input_uncached += row.usage.input_uncached;
        self.cache_read += row.usage.cache_read;
        self.cache_write += row.usage.cache_write;
        self.output += row.usage.output;
        self.reasoning += row.usage.reasoning;
    }

    /// Total input tokens.
    #[must_use]
    pub fn input_total(&self) -> u64 {
        self.input_uncached
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// Cache hit rate in `[0, 1]`.
    #[must_use]
    pub fn cache_hit_rate(&self) -> f64 {
        let total = self.input_total();
        if total == 0 {
            return 0.0;
        }
        self.cache_read as f64 / total as f64
    }
}

/// One grouped breakdown row (by model, key, run, or profile).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageGroup {
    pub key: String,
    pub totals: UsageTotals,
}

/// Aggregated usage report (§7.5, §17.4).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub totals: UsageTotals,
    pub by_model: Vec<UsageGroup>,
    pub by_key: Vec<UsageGroup>,
    pub by_run: Vec<UsageGroup>,
    pub by_profile: Vec<UsageGroup>,
}

/// Query for [`UsageReport`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageQuery {
    pub session_id: Option<String>,
    pub from_ts: Option<i64>,
    pub to_ts: Option<i64>,
}

/// Builds a full report from raw usage rows.
#[must_use]
pub fn build_usage_report(
    rows: &[UsageRecord],
    prices_by_model: &dyn Fn(&str) -> Option<Prices>,
) -> UsageReport {
    use std::collections::BTreeMap;

    let mut report = UsageReport::default();
    let mut by_model: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let mut by_key: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let mut by_run: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let mut by_profile: BTreeMap<String, UsageTotals> = BTreeMap::new();

    for row in rows {
        let fallback = row
            .model_id
            .as_deref()
            .and_then(prices_by_model)
            .is_some_and(|p| compute_cost(&row.usage, &p).cache_price_fallback);
        report.totals.add(row, fallback);
        by_model
            .entry(
                row.model_id
                    .clone()
                    .unwrap_or_else(|| "(unknown)".to_owned()),
            )
            .or_default()
            .add(row, fallback);
        by_key
            .entry(row.key_id.clone().unwrap_or_else(|| "(unknown)".to_owned()))
            .or_default()
            .add(row, fallback);
        by_run
            .entry(row.run_id.clone())
            .or_default()
            .add(row, fallback);
        by_profile
            .entry(row.profile.clone())
            .or_default()
            .add(row, fallback);
    }

    let to_groups = |map: BTreeMap<String, UsageTotals>| -> Vec<UsageGroup> {
        map.into_iter()
            .map(|(key, totals)| UsageGroup { key, totals })
            .collect()
    };
    report.by_model = to_groups(by_model);
    report.by_key = to_groups(by_key);
    report.by_run = to_groups(by_run);
    report.by_profile = to_groups(by_profile);
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_matches_manual_calculation() {
        let usage = RawUsage {
            input_uncached: 1000,
            cache_read: 2000,
            cache_write: 500,
            output: 300,
            reasoning: 100,
        };
        let prices = Prices {
            input: Some(3.0),
            output: Some(15.0),
            cache_read: Some(0.3),
            cache_write: Some(3.75),
        };
        let r = compute_cost(&usage, &prices);
        let expected = (1000.0 * 3.0 + 2000.0 * 0.3 + 500.0 * 3.75 + 300.0 * 15.0) / 1_000_000.0;
        assert!((r.cost_usd.unwrap() - expected).abs() < 1e-12);
        assert!(!r.cache_price_fallback);
    }

    #[test]
    fn missing_prices_yield_none_and_cache_falls_back_to_input() {
        let usage = RawUsage {
            input_uncached: 100,
            cache_read: 100,
            cache_write: 0,
            output: 10,
            reasoning: 0,
        };
        assert!(compute_cost(&usage, &Prices::default()).cost_usd.is_none());

        let prices = Prices {
            input: Some(2.0),
            output: Some(4.0),
            cache_read: None,
            cache_write: None,
        };
        let r = compute_cost(&usage, &prices);
        assert!(r.cache_price_fallback);
        let expected = (100.0 * 2.0 + 100.0 * 2.0 + 10.0 * 4.0) / 1_000_000.0;
        assert!((r.cost_usd.unwrap() - expected).abs() < 1e-12);
    }

    #[test]
    fn report_counts_unpriced_calls_separately() {
        let rows = vec![
            UsageRecord {
                id: 1,
                session_id: "s".into(),
                run_id: "r".into(),
                profile: "main".into(),
                ts: 0,
                endpoint_id: None,
                model_id: Some("m1".into()),
                key_id: None,
                usage: RawUsage {
                    input_uncached: 100,
                    output: 50,
                    ..Default::default()
                },
                cost_usd: Some(0.001),
                latency_ms: Some(10),
                ok: true,
                error_class: None,
                attempt: 1,
                estimated: false,
            },
            UsageRecord {
                id: 2,
                session_id: "s".into(),
                run_id: "r".into(),
                profile: "main".into(),
                ts: 0,
                endpoint_id: None,
                model_id: Some("m2".into()),
                key_id: None,
                usage: RawUsage::default(),
                cost_usd: None,
                latency_ms: Some(10),
                ok: false,
                error_class: Some("rate_limit".into()),
                attempt: 1,
                estimated: false,
            },
        ];
        let report = build_usage_report(&rows, &|_| None);
        assert_eq!(report.totals.calls, 2);
        assert_eq!(report.totals.ok_calls, 1);
        assert_eq!(report.totals.unpriced_calls, 1);
        assert!((report.totals.cost_usd - 0.001).abs() < 1e-12);
    }
}
