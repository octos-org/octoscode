//! Pure, zero-TUI client protocol & memory-bound primitives shared by
//! `octoscode` frontends (TUI, headless CLI, ACP server).

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;

use octos_core::SessionKey;

/// Default maximum retained bytes for a single task or sub-agent output buffer
/// (256 KiB). Multi-hour autonomous runs cannot OOM the client when every
/// streaming output cache enforces this bound.
pub const MAX_TASK_OUTPUT_BYTES: usize = 256 * 1024;

/// Default maximum tracked entries in per-turn deduplication/lifecycle maps
/// (`completed_turns`, `errored_turns`, `v2_turn_ids`, `applied_hydrate_tool_envelopes`,
/// `loop_fire_counts`, `turn_started_at`, etc.).
pub const MAX_TRACKED_TURNS: usize = 2_048;

/// Prefix inserted when a streaming output buffer trims older bytes from the
/// head to stay within [`MAX_TASK_OUTPUT_BYTES`].
pub const TRUNCATED_OUTPUT_NOTICE: &str = "…[earlier output truncated]\n";

/// Typed RPC error attributed by the transport directly from its tracked
/// pending-request entry (`method`, `request_id`, optional `session_id`),
/// eliminating fragile error-message substring parsing in the state reducer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcErrorAttribution {
    pub code: String,
    pub message: String,
    pub method: String,
    pub request_id: Option<String>,
    pub session_id: Option<SessionKey>,
}

/// Find the smallest byte index `>= target` that lies on a UTF-8 char boundary
/// (MSRV 1.85 compatible; does not rely on Rust 1.91 `str::ceil_char_boundary`).
#[inline]
pub fn ceil_utf8_boundary(text: &str, target: usize) -> usize {
    let mut idx = target.min(text.len());
    while idx < text.len() && !text.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Append `chunk` to `buf` while bounding `buf.len() <= max_bytes` by trimming
/// the oldest prefix on a UTF-8 char boundary (preferring a newline boundary
/// when one is nearby so the first retained line stays intact).
pub fn append_bounded_utf8(buf: &mut String, chunk: &str, max_bytes: usize) {
    if chunk.is_empty() {
        return;
    }
    buf.push_str(chunk);
    clamp_bounded_utf8(buf, max_bytes);
}

/// Clamp `buf` in place so `buf.len() <= max_bytes`, preserving the most recent
/// tail on a valid UTF-8 boundary and prepending [`TRUNCATED_OUTPUT_NOTICE`]
/// when `max_bytes` is large enough to hold it.
pub fn clamp_bounded_utf8(buf: &mut String, max_bytes: usize) {
    if buf.len() <= max_bytes {
        return;
    }
    if max_bytes == 0 {
        buf.clear();
        return;
    }
    let notice = if max_bytes > TRUNCATED_OUTPUT_NOTICE.len() + 32 {
        TRUNCATED_OUTPUT_NOTICE
    } else {
        ""
    };
    let tail_budget = max_bytes.saturating_sub(notice.len());
    let raw_cut = buf.len().saturating_sub(tail_budget);
    let mut cut = ceil_utf8_boundary(buf, raw_cut);
    // Prefer starting on the next line boundary within 256 bytes so the
    // retained tail does not start mid-ANSI or mid-token.
    let search_end = ceil_utf8_boundary(buf, cut.saturating_add(256));
    if let Some(rel_nl) = buf[cut..search_end].find('\n') {
        let next_line = cut + rel_nl + 1;
        if buf.len().saturating_sub(next_line) > 0 {
            cut = next_line;
        }
    }
    let tail = buf[cut..].to_owned();
    buf.clear();
    buf.push_str(notice);
    buf.push_str(&tail);
}

/// Evict excess entries from a `HashSet` when its length exceeds `cap`,
/// skipping any element where `preserve(item)` is true (e.g. active turns).
pub fn bound_hash_set_preserving<T: Eq + Hash + Clone>(
    set: &mut HashSet<T>,
    cap: usize,
    preserve: impl Fn(&T) -> bool,
) {
    if set.len() <= cap {
        return;
    }
    let excess = set.len().saturating_sub(cap);
    let victims: Vec<T> = set
        .iter()
        .filter(|item| !preserve(item))
        .take(excess)
        .cloned()
        .collect();
    for victim in victims {
        set.remove(&victim);
    }
}

/// Evict excess entries from a `HashSet` when its length exceeds `cap`.
pub fn bound_hash_set<T: Eq + Hash + Clone>(set: &mut HashSet<T>, cap: usize) {
    bound_hash_set_preserving(set, cap, |_| false);
}

/// Evict excess entries from a `HashMap` when its length exceeds `cap`,
/// skipping any entry where `preserve(k, v)` is true (e.g. active streaming
/// turn aliases that must never be invalidated mid-turn).
pub fn bound_hash_map_preserving<K: Eq + Hash + Clone, V>(
    map: &mut HashMap<K, V>,
    cap: usize,
    preserve: impl Fn(&K, &V) -> bool,
) {
    if map.len() <= cap {
        return;
    }
    let excess = map.len().saturating_sub(cap);
    let victims: Vec<K> = map
        .iter()
        .filter(|(k, v)| !preserve(k, v))
        .take(excess)
        .map(|(k, _)| k.clone())
        .collect();
    for victim in victims {
        map.remove(&victim);
    }
}

/// Evict excess entries from a `HashMap` when its length exceeds `cap`.
pub fn bound_hash_map<K: Eq + Hash + Clone, V>(map: &mut HashMap<K, V>, cap: usize) {
    bound_hash_map_preserving(map, cap, |_, _| false);
}

/// FIFO-bounded set with O(1) lookup and O(1) amortized eviction.
#[derive(Debug, Clone)]
pub struct BoundedFifoSet<T> {
    cap: usize,
    set: HashSet<T>,
    order: VecDeque<T>,
}

impl<T: Eq + Hash + Clone> BoundedFifoSet<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    pub fn insert(&mut self, value: T) -> bool {
        if !self.set.insert(value.clone()) {
            return false;
        }
        self.order.push_back(value);
        while self.set.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            } else {
                break;
            }
        }
        true
    }

    pub fn contains(&self, value: &T) -> bool {
        self.set.contains(value)
    }

    pub fn len(&self) -> usize {
        self.set.len()
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_utf8_trims_head_at_char_and_newline_boundary() {
        let mut buf = String::new();
        for i in 0..200 {
            append_bounded_utf8(&mut buf, &format!("line-{i:03} 中文输出\n"), 512);
        }
        assert!(buf.len() <= 512, "len was {}", buf.len());
        assert!(buf.starts_with(TRUNCATED_OUTPUT_NOTICE));
        assert!(buf.contains("line-199 中文输出\n"));
        assert!(!buf.contains("line-000"));
    }

    #[test]
    fn bounded_utf8_handles_multibyte_without_newline() {
        let mut buf = "🔥".repeat(200); // 800 bytes
        clamp_bounded_utf8(&mut buf, 128);
        assert!(buf.len() <= 128);
        assert!(buf.ends_with("🔥🔥"));
    }

    #[test]
    fn bounded_fifo_set_evicts_oldest_in_order() {
        let mut set = BoundedFifoSet::new(3);
        assert!(set.insert("a"));
        assert!(set.insert("b"));
        assert!(set.insert("c"));
        assert!(!set.insert("b")); // duplicate does not evict
        assert!(set.insert("d"));
        assert!(!set.contains(&"a"));
        assert!(set.contains(&"b"));
        assert!(set.contains(&"c"));
        assert!(set.contains(&"d"));
        assert_eq!(set.len(), 3);
    }
}
