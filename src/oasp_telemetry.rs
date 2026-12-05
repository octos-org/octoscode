//! First-class OASP local-cluster & KV-cache telemetry.
//!
//! Tracks per-session `cache_read_tokens`, `cache_write_tokens`, `reasoning_tokens`,
//! server-reported / OASP-discovered context window (1M+ support), `ctx_id`
//! continuations, `ToolWait -> L1` residency, and `-32010` KV eviction alerts.

use octos_ui_protocol::ui_protocol::{EnvelopeTokenUsage, UiTokenCostUpdate};

/// Per-session OASP & prompt-cache telemetry summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OaspSessionTelemetry {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Authoritative context window reported by the backend or discovered from OASP.
    pub discovered_context_window: Option<u64>,
    /// Number of warm `ctx_id` / prefix-cache continuations observed in this session.
    pub ctx_continuations: u64,
    /// True when the active session is hitting L1/prefix KV cache across tool waits.
    pub tool_wait_l1_resident: bool,
    /// Number of OASP `-32010` or backend KV cache evictions observed in this session.
    pub eviction_count: u64,
    /// Most recent cache eviction or invalidation reason.
    pub last_eviction_reason: Option<String>,
    /// Most recent cache/context epoch identifier (e.g. OASP `ctx_id` / `cache_epoch_id`).
    pub last_ctx_epoch: Option<String>,
}

impl OaspSessionTelemetry {
    /// Merge a streaming `progress/updated` `UiTokenCostUpdate` payload.
    ///
    /// Note: `UiTokenCostUpdate` carries cumulative session counters (taking the
    /// max avoids double-counting repeated progress frames for the same turn).
    pub fn record_token_cost(&mut self, cost: &UiTokenCostUpdate) {
        if let Some(v) = cost.input_tokens {
            self.input_tokens = self.input_tokens.max(v);
        }
        if let Some(v) = cost.output_tokens {
            self.output_tokens = self.output_tokens.max(v);
        }
        if let Some(v) = cost.reasoning_tokens {
            self.reasoning_tokens = self.reasoning_tokens.max(v);
        }
        if let Some(v) = cost.cache_read_tokens {
            if v > self.cache_read_tokens {
                self.ctx_continuations = self.ctx_continuations.saturating_add(1);
                self.tool_wait_l1_resident = true;
            }
            self.cache_read_tokens = self.cache_read_tokens.max(v);
        }
        if let Some(v) = cost.cache_write_tokens {
            self.cache_write_tokens = self.cache_write_tokens.max(v);
        }
        if let Some(window) = cost.context_window.filter(|w| *w > 0) {
            self.discovered_context_window = Some(window);
        }
    }

    /// Accumulate exact per-turn usage from `TurnCompleted` / `PayloadV2::TurnTerminal`.
    pub fn record_envelope_usage(&mut self, usage: &EnvelopeTokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(usage.reasoning_tokens);
        if usage.cache_read_tokens > 0 {
            self.ctx_continuations = self.ctx_continuations.saturating_add(1);
            self.tool_wait_l1_resident = true;
        }
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(usage.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
    }

    /// Record context cache epoch & invalidation metadata from `ContextCacheDiagnostics`.
    pub fn record_cache_diagnostics(
        &mut self,
        cache_epoch_id: Option<&str>,
        invalidation_reason: Option<&str>,
    ) {
        if let Some(epoch) = cache_epoch_id.map(str::trim).filter(|s| !s.is_empty()) {
            if self.last_ctx_epoch.as_deref() == Some(epoch) {
                self.tool_wait_l1_resident = true;
            } else {
                self.last_ctx_epoch = Some(epoch.to_string());
            }
        }
        if let Some(reason) = invalidation_reason.map(str::trim).filter(|s| !s.is_empty()) {
            self.record_invalidation_reason(reason);
        }
    }

    /// Inspect an error or invalidation reason for OASP `-32010` / KV eviction events.
    pub fn record_error_if_eviction(&mut self, code: &str, message: &str) -> bool {
        let lower_code = code.to_ascii_lowercase();
        let lower_msg = message.to_ascii_lowercase();
        if code.contains("-32010")
            || lower_msg.contains("-32010")
            || lower_code.contains("evict")
            || lower_msg.contains("kv cache evicted")
            || lower_msg.contains("ctx_id evicted")
            || lower_msg.contains("context evicted")
        {
            self.record_invalidation_reason(message);
            true
        } else {
            false
        }
    }

    fn record_invalidation_reason(&mut self, reason: &str) {
        let lower = reason.to_ascii_lowercase();
        let is_eviction = lower.contains("evict") || lower.contains("-32010");
        if self.last_eviction_reason.as_deref() != Some(reason) || is_eviction {
            if is_eviction {
                self.eviction_count = self.eviction_count.saturating_add(1);
                self.tool_wait_l1_resident = false;
            }
            self.last_eviction_reason = Some(reason.to_string());
        }
    }

    /// Compute KV / prompt cache hit rate percentage in `[0.0, 100.0]`:
    /// `cache_read / (input + cache_read + cache_write) * 100`.
    pub fn kv_cache_hit_rate(&self) -> Option<f64> {
        let denom = self
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        if denom == 0 || (self.cache_read_tokens == 0 && self.cache_write_tokens == 0) {
            return None;
        }
        Some((self.cache_read_tokens as f64 / denom as f64) * 100.0)
    }

    /// Compact status-bar chip (returns `None` when no cache/eviction activity exists).
    pub fn status_badge(&self) -> Option<String> {
        let hit = self.kv_cache_hit_rate();
        match (hit, self.eviction_count) {
            (Some(pct), evictions) if evictions > 0 => {
                Some(format!("KV: {pct:.0}% · evict({evictions})"))
            }
            (Some(pct), 0) if self.tool_wait_l1_resident => Some(format!("KV: {pct:.0}% L1")),
            (Some(pct), 0) => Some(format!("KV: {pct:.0}%")),
            (None, evictions) if evictions > 0 => Some(format!("KV: evict({evictions})")),
            _ => None,
        }
    }

    /// True if any telemetry worth surfacing in `/cost` or `/context` has been collected.
    pub fn has_telemetry(&self) -> bool {
        self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
            || self.reasoning_tokens > 0
            || self.discovered_context_window.is_some()
            || self.ctx_continuations > 0
            || self.eviction_count > 0
    }

    /// Format a token count cleanly (`1.0M`, `128K`, `4,096`).
    pub fn format_tokens(count: u64) -> String {
        if count >= 1_000_000 {
            format!("{:.2}M", count as f64 / 1_000_000.0)
        } else if count >= 10_000 {
            format!("{:.1}K", count as f64 / 1_000.0)
        } else {
            count.to_string()
        }
    }

    /// Structured key/value rows for `/context` & `/cost` detail panes.
    pub fn telemetry_rows(&self) -> Vec<(String, String)> {
        let mut rows = Vec::new();
        if let Some(pct) = self.kv_cache_hit_rate() {
            rows.push(("KV cache hit rate".into(), format!("{pct:.1}%")));
        }
        if self.cache_read_tokens > 0 || self.cache_write_tokens > 0 {
            rows.push((
                "Cache read / write".into(),
                format!(
                    "{} / {}",
                    Self::format_tokens(self.cache_read_tokens),
                    Self::format_tokens(self.cache_write_tokens)
                ),
            ));
        }
        if self.reasoning_tokens > 0 {
            rows.push((
                "Reasoning tokens".into(),
                Self::format_tokens(self.reasoning_tokens),
            ));
        }
        if let Some(window) = self.discovered_context_window {
            rows.push((
                "Context window (server)".into(),
                format!("{} tokens", Self::format_tokens(window)),
            ));
        }
        if self.ctx_continuations > 0 {
            rows.push((
                "ctx_id continuations".into(),
                self.ctx_continuations.to_string(),
            ));
        }
        if self.tool_wait_l1_resident {
            rows.push(("ToolWait residency".into(), "L1 warm".into()));
        }
        if self.eviction_count > 0 {
            let reason = self
                .last_eviction_reason
                .as_deref()
                .unwrap_or("OASP -32010 eviction");
            rows.push((
                "KV evictions (-32010)".into(),
                format!("{} ({reason})", self.eviction_count),
            ));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_hit_rate_l1_residency_and_eviction_telemetry() {
        let mut t = OaspSessionTelemetry::default();
        assert_eq!(t.kv_cache_hit_rate(), None);
        assert_eq!(t.status_badge(), None);

        t.record_envelope_usage(&EnvelopeTokenUsage {
            input_tokens: 1_000,
            output_tokens: 250,
            reasoning_tokens: 400,
            cache_read_tokens: 8_000,
            cache_write_tokens: 1_000,
        });
        let hit = t.kv_cache_hit_rate().unwrap();
        assert!((hit - 80.0).abs() < 0.01);
        assert!(t.tool_wait_l1_resident);
        assert_eq!(t.ctx_continuations, 1);
        assert_eq!(t.status_badge().as_deref(), Some("KV: 80% L1"));

        // OASP -32010 eviction flips L1 residency off and surfaces alert badge.
        assert!(t.record_error_if_eviction("-32010", "OASP KV cache evicted ctx_id"));
        assert!(!t.tool_wait_l1_resident);
        assert_eq!(t.eviction_count, 1);
        assert_eq!(t.status_badge().as_deref(), Some("KV: 80% · evict(1)"));

        // Server-reported 1M context window recorded from token_cost update.
        t.record_token_cost(&UiTokenCostUpdate {
            input_tokens: Some(1_000),
            output_tokens: Some(250),
            reasoning_tokens: Some(400),
            cache_read_tokens: Some(9_000),
            cache_write_tokens: Some(1_000),
            total_tokens: None,
            response_cost: None,
            session_cost: None,
            currency: None,
            model: Some("deepseek-v4".into()),
            context_window: Some(1_048_576),
        });
        assert_eq!(t.discovered_context_window, Some(1_048_576));
        assert!(t.tool_wait_l1_resident);
        let rows = t.telemetry_rows();
        assert!(rows.iter().any(|(k, _)| k.contains("KV cache hit rate")));
        assert!(rows.iter().any(|(k, _)| k.contains("Context window")));
    }
}
