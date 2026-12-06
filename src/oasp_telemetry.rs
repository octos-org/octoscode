//! First-class OASP local-cluster & KV-cache telemetry.
//!
//! Tracks per-session `cache_read_tokens`, `cache_write_tokens`, `reasoning_tokens`,
//! server-reported / OASP-discovered context window (1M+ support), `ctx_id`
//! continuations, `ToolWait -> L1` residency, and `-32010` KV eviction alerts.

use std::collections::VecDeque;

use octos_ui_protocol::ui_protocol::{EnvelopeTokenUsage, TurnId, UiTokenCostUpdate};

const MAX_ACCOUNTED_TURNS: usize = 256;

/// Per-session OASP & prompt-cache telemetry summary.
///
/// Keeps cumulative `progress/updated` counters separate from per-turn terminal
/// accumulation (`record_turn_usage`), reconciling via `max(progress, turn)` so
/// a turn that emits both progress and terminal usage is never double-counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OaspSessionTelemetry {
    progress_input_tokens: u64,
    progress_output_tokens: u64,
    progress_reasoning_tokens: u64,
    progress_cache_read_tokens: u64,
    progress_cache_write_tokens: u64,
    turn_input_tokens: u64,
    turn_output_tokens: u64,
    turn_reasoning_tokens: u64,
    turn_cache_read_tokens: u64,
    turn_cache_write_tokens: u64,
    accounted_turns: VecDeque<TurnId>,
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
    pub fn input_tokens(&self) -> u64 {
        self.progress_input_tokens.max(self.turn_input_tokens)
    }

    pub fn output_tokens(&self) -> u64 {
        self.progress_output_tokens.max(self.turn_output_tokens)
    }

    pub fn reasoning_tokens(&self) -> u64 {
        self.progress_reasoning_tokens
            .max(self.turn_reasoning_tokens)
    }

    pub fn cache_read_tokens(&self) -> u64 {
        self.progress_cache_read_tokens
            .max(self.turn_cache_read_tokens)
    }

    pub fn cache_write_tokens(&self) -> u64 {
        self.progress_cache_write_tokens
            .max(self.turn_cache_write_tokens)
    }

    /// Merge a streaming `progress/updated` `UiTokenCostUpdate` payload.
    ///
    /// `UiTokenCostUpdate` carries cumulative session counters; storing them in
    /// the progress lane and reconciling against `turn_*` via `max` avoids
    /// double-counting when terminal `EnvelopeTokenUsage` also arrives.
    pub fn record_token_cost(&mut self, cost: &UiTokenCostUpdate) {
        if let Some(v) = cost.input_tokens {
            self.progress_input_tokens = self.progress_input_tokens.max(v);
        }
        if let Some(v) = cost.output_tokens {
            self.progress_output_tokens = self.progress_output_tokens.max(v);
        }
        if let Some(v) = cost.reasoning_tokens {
            self.progress_reasoning_tokens = self.progress_reasoning_tokens.max(v);
        }
        if let Some(v) = cost.cache_read_tokens {
            if v > self.cache_read_tokens() {
                self.ctx_continuations = self.ctx_continuations.saturating_add(1);
                self.tool_wait_l1_resident = true;
            }
            self.progress_cache_read_tokens = self.progress_cache_read_tokens.max(v);
        }
        if let Some(v) = cost.cache_write_tokens {
            self.progress_cache_write_tokens = self.progress_cache_write_tokens.max(v);
        }
        if let Some(window) = cost.context_window.filter(|w| *w > 0) {
            self.discovered_context_window = Some(window);
        }
    }

    /// Accumulate exact per-turn usage from `TurnCompleted` / `PayloadV2::TurnTerminal`,
    /// deduplicated by `turn_id` so reconnect replays never double-count.
    pub fn record_turn_usage(&mut self, turn_id: &TurnId, usage: &EnvelopeTokenUsage) {
        if self.accounted_turns.iter().any(|seen| seen == turn_id) {
            return;
        }
        self.accounted_turns.push_back(turn_id.clone());
        while self.accounted_turns.len() > MAX_ACCOUNTED_TURNS {
            self.accounted_turns.pop_front();
        }
        let prev_cache_read = self.cache_read_tokens();
        self.turn_input_tokens = self.turn_input_tokens.saturating_add(usage.input_tokens);
        self.turn_output_tokens = self.turn_output_tokens.saturating_add(usage.output_tokens);
        self.turn_reasoning_tokens = self
            .turn_reasoning_tokens
            .saturating_add(usage.reasoning_tokens);
        self.turn_cache_read_tokens = self
            .turn_cache_read_tokens
            .saturating_add(usage.cache_read_tokens);
        self.turn_cache_write_tokens = self
            .turn_cache_write_tokens
            .saturating_add(usage.cache_write_tokens);
        if usage.cache_read_tokens > 0 && self.cache_read_tokens() > prev_cache_read {
            self.ctx_continuations = self.ctx_continuations.saturating_add(1);
            self.tool_wait_l1_resident = true;
        }
    }

    /// Convenience helper for tests/callers that supply a standalone turn usage.
    pub fn record_envelope_usage(&mut self, usage: &EnvelopeTokenUsage) {
        self.record_turn_usage(&TurnId::new(), usage);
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
            self.record_invalidation_reason(reason, false);
        }
    }

    /// Inspect an error or invalidation reason for OASP `-32010` / KV eviction events.
    pub fn record_error_if_eviction(&mut self, code: &str, message: &str) -> bool {
        let lower_code = code.to_ascii_lowercase();
        let lower_msg = message.to_ascii_lowercase();
        if code.contains("-32010")
            || lower_msg.contains("-32010")
            || lower_code.contains("evict")
            || lower_code.contains("context_not_found")
            || lower_msg.contains("kv cache evicted")
            || lower_msg.contains("ctx_id evicted")
            || lower_msg.contains("context evicted")
        {
            self.record_invalidation_reason(message, true);
            true
        } else {
            false
        }
    }

    fn record_invalidation_reason(&mut self, reason: &str, force_eviction: bool) {
        let lower = reason.to_ascii_lowercase();
        let is_eviction = force_eviction || lower.contains("evict") || lower.contains("-32010");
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
        let input = self.input_tokens();
        let cache_read = self.cache_read_tokens();
        let cache_write = self.cache_write_tokens();
        let denom = input.saturating_add(cache_read).saturating_add(cache_write);
        if denom == 0 || (cache_read == 0 && cache_write == 0) {
            return None;
        }
        Some((cache_read as f64 / denom as f64) * 100.0)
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
        self.cache_read_tokens() > 0
            || self.cache_write_tokens() > 0
            || self.reasoning_tokens() > 0
            || self.discovered_context_window.is_some()
            || self.ctx_continuations > 0
            || self.eviction_count > 0
    }

    /// Format a token count cleanly (`1.00M`, `128.0K`, `4096`).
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
        let cache_read = self.cache_read_tokens();
        let cache_write = self.cache_write_tokens();
        if cache_read > 0 || cache_write > 0 {
            rows.push((
                "Cache read / write".into(),
                format!(
                    "{} / {}",
                    Self::format_tokens(cache_read),
                    Self::format_tokens(cache_write)
                ),
            ));
        }
        let reasoning = self.reasoning_tokens();
        if reasoning > 0 {
            rows.push(("Reasoning tokens".into(), Self::format_tokens(reasoning)));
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

        // First-turn progress update followed by terminal usage for the same turn MUST NOT double-count!
        t.record_token_cost(&UiTokenCostUpdate {
            input_tokens: Some(1_000),
            output_tokens: Some(250),
            reasoning_tokens: Some(400),
            cache_read_tokens: None,
            cache_write_tokens: None,
            total_tokens: None,
            response_cost: None,
            session_cost: None,
            currency: None,
            model: Some("deepseek-v4".into()),
            context_window: Some(1_048_576),
        });
        let tid = TurnId::new();
        let usage = EnvelopeTokenUsage {
            input_tokens: 1_000,
            output_tokens: 250,
            reasoning_tokens: 400,
            cache_read_tokens: 8_000,
            cache_write_tokens: 1_000,
        };
        t.record_turn_usage(&tid, &usage);
        // Replaying the same turn ID must be a no-op!
        t.record_turn_usage(&tid, &usage);

        assert_eq!(
            t.input_tokens(),
            1_000,
            "progress + terminal must not double-count"
        );
        assert_eq!(t.cache_read_tokens(), 8_000);
        assert_eq!(
            t.ctx_continuations, 1,
            "replayed turn must not increment continuations"
        );
        let hit = t.kv_cache_hit_rate().unwrap();
        assert!((hit - 80.0).abs() < 0.01);
        assert!(t.tool_wait_l1_resident);
        assert_eq!(t.status_badge().as_deref(), Some("KV: 80% L1"));
        assert_eq!(t.discovered_context_window, Some(1_048_576));

        // Code-based OASP -32010 eviction with message "ctx not found" (no "evict" word) MUST increment eviction_count!
        assert!(t.record_error_if_eviction("-32010", "ctx not found"));
        assert!(!t.tool_wait_l1_resident);
        assert_eq!(t.eviction_count, 1);
        assert_eq!(t.status_badge().as_deref(), Some("KV: 80% · evict(1)"));
    }
}
