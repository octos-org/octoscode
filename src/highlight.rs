//! Fenced-code-block syntax highlighting for the transcript renderer
//! (`specs/task-code-syntax-highlight.spec`).
//!
//! syntect (pure-Rust `fancy-regex` engine) drives per-line token coloring.
//! Only FOREGROUND colors are taken from the theme: code blocks must keep
//! blending with the terminal's default background in the live tail, native
//! scrollback, and the pager (the repo-wide "no message backgrounds"
//! invariant). Unknown languages, missing fence tags, and oversized blocks
//! fall back to the caller's single-color style.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::sync::OnceLock;

use ratatui::style::{Color, Style};
use ratatui::text::Span;
use syntect::easy::HighlightLines;
use syntect::highlighting::{HighlightState, Highlighter, Theme, ThemeSet};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

/// Maximum highlighted lines per code block. With incremental line-checkpointed
/// streaming (`StreamingHighlightCache`), growing blocks highlight only the
/// changed tail line in O(1) per frame, comfortably supporting up to 2,000 lines.
pub const HIGHLIGHT_MAX_LINES: usize = 2_000;

fn syntax_set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

const FALLBACK_THEME: &str = "base16-eighties.dark";

fn theme_set() -> &'static ThemeSet {
    static SET: OnceLock<ThemeSet> = OnceLock::new();
    SET.get_or_init(ThemeSet::load_defaults)
}

/// Resolve a syntect theme by name (the UI palette maps each `/theme` choice
/// to one); unknown names fall back rather than panic.
fn theme(name: &str) -> &'static Theme {
    let themes = &theme_set().themes;
    themes
        .get(name)
        .or_else(|| themes.get(FALLBACK_THEME))
        .or_else(|| themes.values().next())
        .expect("syntect default theme set is never empty")
}

/// Per-block highlighter: holds syntect's line-to-line state so multi-line
/// constructs (block comments, raw strings) color correctly. `None` inside
/// means "no recognized language" — the caller's fallback style applies.
pub struct CodeHighlighter {
    inner: Option<HighlightLines<'static>>,
}

impl CodeHighlighter {
    /// Resolve the fence's language token (`rust`, `py`, `json`, …). An empty
    /// or unrecognized token yields a pass-through highlighter — never a
    /// guess, never a panic.
    pub fn for_language(token: &str, theme_name: &str) -> Self {
        let token = token.trim();
        let syntax: Option<&'static SyntaxReference> = if token.is_empty() || token == "code" {
            None
        } else {
            syntax_set().find_syntax_by_token(token)
        };
        Self {
            inner: syntax.map(|syntax| HighlightLines::new(syntax, theme(theme_name))),
        }
    }

    /// Highlight one code line into spans, taking ONLY foreground colors from
    /// the theme. Falls back to `fallback` (single style for the whole line)
    /// when no language is active or highlighting errors out mid-stream.
    pub fn highlight_line(&mut self, line: &str, fallback: Style) -> Vec<Span<'static>> {
        let Some(highlighter) = self.inner.as_mut() else {
            return vec![Span::styled(line.to_string(), fallback)];
        };
        // The `newlines` syntax set expects line terminators; feed one and
        // strip it from the produced spans.
        let with_newline = format!("{line}\n");
        match highlighter.highlight_line(&with_newline, syntax_set()) {
            Ok(regions) => regions
                .into_iter()
                .filter_map(|(style, text)| {
                    let text = text.trim_end_matches('\n');
                    if text.is_empty() {
                        return None;
                    }
                    let fg = style.foreground;
                    Some(Span::styled(
                        text.to_string(),
                        Style::default().fg(Color::Rgb(fg.r, fg.g, fg.b)),
                    ))
                })
                .collect(),
            Err(_) => vec![Span::styled(line.to_string(), fallback)],
        }
    }

    /// True when a recognized language is active (used by tests and the
    /// renderer's oversized-block fallback decision).
    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }
}

/// Upper bound on memoized blocks. When full, evicts only the oldest quarter
/// by access tick (LRU) so active sessions with >256 blocks never hit a
/// clear-all thrash cliff.
const BLOCK_CACHE_CAP: usize = 1024;
const BLOCK_CACHE_EVICT_BATCH: usize = 256;

type HighlightedBlock = Rc<Vec<Vec<Span<'static>>>>;

struct LruBlockCache {
    tick: u64,
    entries: HashMap<u64, (u64, HighlightedBlock)>,
}

impl LruBlockCache {
    fn new() -> Self {
        Self {
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: u64) -> Option<HighlightedBlock> {
        let entry = self.entries.get_mut(&key)?;
        self.tick = self.tick.wrapping_add(1);
        entry.0 = self.tick;
        Some(Rc::clone(&entry.1))
    }

    fn insert(&mut self, key: u64, value: HighlightedBlock) {
        if self.entries.len() >= BLOCK_CACHE_CAP && !self.entries.contains_key(&key) {
            let mut ages: Vec<(u64, u64)> = self
                .entries
                .iter()
                .map(|(&k, &(last_used, _))| (last_used, k))
                .collect();
            ages.sort_unstable_by_key(|&(last_used, _)| last_used);
            for &(_, old_key) in ages.iter().take(BLOCK_CACHE_EVICT_BATCH) {
                self.entries.remove(&old_key);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(key, (self.tick, value));
    }
}

struct StreamingBlockCheckpoint {
    language: String,
    theme_name: String,
    fallback: Style,
    /// Lines finalized up to `stable_len` (everything strictly before the
    /// still-mutating tail line).
    lines: Vec<String>,
    spans: Vec<Vec<Span<'static>>>,
    /// Syntect parser + highlight states right AFTER `lines[..stable_len]`.
    parse_state: ParseState,
    highlight_state: HighlightState,
}

const STREAMING_CACHE_SLOTS: usize = 4;

thread_local! {
    static BLOCK_CACHE: RefCell<LruBlockCache> = RefCell::new(LruBlockCache::new());
    static STREAMING_CACHE: RefCell<Vec<StreamingBlockCheckpoint>> = const { RefCell::new(Vec::new()) };
}

fn highlight_line_with_states(
    line: &str,
    parse_state: &mut ParseState,
    highlight_state: &mut HighlightState,
    highlighter: &Highlighter<'static>,
    fallback: Style,
) -> Vec<Span<'static>> {
    let with_newline = format!("{line}\n");
    let Ok(ops) = parse_state.parse_line(&with_newline, syntax_set()) else {
        return vec![Span::styled(line.to_string(), fallback)];
    };
    syntect::highlighting::HighlightIterator::new(highlight_state, &ops, &with_newline, highlighter)
        .filter_map(|(style, text)| {
            let text = text.trim_end_matches('\n');
            if text.is_empty() {
                return None;
            }
            let fg = style.foreground;
            Some(Span::styled(
                text.to_string(),
                Style::default().fg(Color::Rgb(fg.r, fg.g, fg.b)),
            ))
        })
        .collect()
}

/// Incremental line-checkpointed highlighting for a streaming (unclosed) code
/// block: reuses already-highlighted stable prefix lines and resumes syntect
/// from the checkpointed `(ParseState, HighlightState)`, turning streaming
/// highlights from O(L²) into O(Δlines).
fn highlight_streaming_incremental(
    language: &str,
    body: &[String],
    fallback: Style,
    theme_name: &str,
) -> Rc<Vec<Vec<Span<'static>>>> {
    let token = language.trim();
    let syntax = if token.is_empty() || token == "code" {
        None
    } else {
        syntax_set().find_syntax_by_token(token)
    };
    let Some(syntax) = syntax else {
        return Rc::new(
            body.iter()
                .map(|line| vec![Span::styled(line.clone(), fallback)])
                .collect(),
        );
    };
    let theme_ref = theme(theme_name);
    let highlighter = Highlighter::new(theme_ref);

    STREAMING_CACHE.with(|cache| {
        let mut slots = cache.borrow_mut();
        // Find a slot matching `(language, theme_name, fallback)` whose stored
        // stable lines are an exact prefix of `body`.
        let matched_idx = slots.iter().position(|slot| {
            slot.language == language
                && slot.theme_name == theme_name
                && slot.fallback == fallback
                && slot.lines.len() < body.len()
                && !slot.lines.is_empty()
                && body[..slot.lines.len()] == slot.lines[..]
        });

        let (mut stable_lines, mut stable_spans, mut parse_state, mut highlight_state) =
            if let Some(idx) = matched_idx {
                let slot = slots.remove(idx);
                (
                    slot.lines,
                    slot.spans,
                    slot.parse_state,
                    slot.highlight_state,
                )
            } else {
                (
                    Vec::new(),
                    Vec::new(),
                    ParseState::new(syntax),
                    HighlightState::new(&highlighter, ScopeStack::new()),
                )
            };

        // Advance stable checkpoint through all lines strictly before the
        // live last line (the last line may still be receiving tokens).
        let target_stable = body.len().saturating_sub(1);
        while stable_lines.len() < target_stable {
            let idx = stable_lines.len();
            let line = &body[idx];
            let rendered = if idx < HIGHLIGHT_MAX_LINES {
                highlight_line_with_states(
                    line,
                    &mut parse_state,
                    &mut highlight_state,
                    &highlighter,
                    fallback,
                )
            } else {
                vec![Span::styled(line.clone(), fallback)]
            };
            stable_lines.push(line.clone());
            stable_spans.push(rendered);
        }

        // Render the current tail line using a cloned state so the stable
        // checkpoint remains valid as more characters stream onto this line.
        let mut full_spans = stable_spans.clone();
        if let Some(tail) = body.last() {
            let idx = body.len() - 1;
            let rendered = if idx < HIGHLIGHT_MAX_LINES {
                let mut tmp_parse = parse_state.clone();
                let mut tmp_hl = highlight_state.clone();
                highlight_line_with_states(
                    tail,
                    &mut tmp_parse,
                    &mut tmp_hl,
                    &highlighter,
                    fallback,
                )
            } else {
                vec![Span::styled(tail.clone(), fallback)]
            };
            full_spans.push(rendered);
        }

        if !stable_lines.is_empty() {
            if slots.len() >= STREAMING_CACHE_SLOTS {
                slots.remove(0);
            }
            slots.push(StreamingBlockCheckpoint {
                language: language.to_string(),
                theme_name: theme_name.to_string(),
                fallback,
                lines: stable_lines,
                spans: stable_spans,
                parse_state,
                highlight_state,
            });
        }

        Rc::new(full_spans)
    })
}

/// Convenience wrapper for `&[&str]` slices (used by `crate::markdown`).
pub fn highlight_block_cached(
    language: &str,
    theme_name: &str,
    body: &[&str],
    fallback: Style,
) -> Rc<Vec<Vec<Span<'static>>>> {
    let owned: Vec<String> = body.iter().map(|s| (*s).to_string()).collect();
    highlight_block(language, &owned, fallback, true, theme_name)
}

thread_local! {
    /// goal_05 / OUTER_LOOP_REVIEW #11 candidate (a): when set, `highlight_block`
    /// renders every code block in the plain fallback style — no syntect work at
    /// all. The full-history rebuild on a hydrate/session-switch discontinuity
    /// (`finalized_history_lines`) sets this so the UI thread isn't blocked
    /// re-highlighting every code block in the history on a cold cache (measured:
    /// syntect was 88% of the rebuild, 31-38% of total load time). The scrollback
    /// snapshot therefore shows code blocks unhighlighted; the live viewport and
    /// the pager rebuild every frame and highlight normally.
    static DEFER_HIGHLIGHT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with code-block highlighting deferred (plain fallback rendering).
/// Restores the previous setting on return — safe to nest.
pub fn with_deferred_highlight<R>(f: impl FnOnce() -> R) -> R {
    DEFER_HIGHLIGHT.with(|c| {
        let previous = c.replace(true);
        let result = f();
        c.set(previous);
        result
    })
}

fn highlight_deferred() -> bool {
    DEFER_HIGHLIGHT.with(std::cell::Cell::get)
}

/// Highlight a complete fenced block, memoized by `(language, body)`.
///
/// Committed transcript blocks are immutable, yet the pager re-renders every
/// one of them on each scroll frame — memoization turns the per-frame
/// highlight cost from O(all history) into O(still-streaming code). Set
/// `cacheable: false` for a block whose fence has not closed yet: its body
/// grows every frame and would only churn the cache.
pub fn highlight_block(
    language: &str,
    body: &[String],
    fallback: Style,
    cacheable: bool,
    theme_name: &str,
) -> Rc<Vec<Vec<Span<'static>>>> {
    // goal_05 candidate (a): the hydrate/session-switch full rebuild defers all
    // syntect work — plain fallback rows, no cache read or write (a deferred
    // render must not poison the cache with unhighlighted rows).
    if highlight_deferred() {
        return Rc::new(
            body.iter()
                .map(|line| vec![Span::styled(line.clone(), fallback)])
                .collect(),
        );
    }
    let render = |language: &str, body: &[String]| -> Vec<Vec<Span<'static>>> {
        let mut highlighter = CodeHighlighter::for_language(language, theme_name);
        body.iter()
            .enumerate()
            .map(|(idx, line)| {
                if idx < HIGHLIGHT_MAX_LINES {
                    highlighter.highlight_line(line, fallback)
                } else {
                    vec![Span::styled(line.clone(), fallback)]
                }
            })
            .collect()
    };

    if !cacheable {
        return highlight_streaming_incremental(language, body, fallback, theme_name);
    }

    let mut hasher = DefaultHasher::new();
    language.hash(&mut hasher);
    body.hash(&mut hasher);
    // The fallback fg AND theme name participate: /theme switches must not
    // serve stale colors from the previous theme.
    fallback.fg.hash(&mut hasher);
    theme_name.hash(&mut hasher);
    let key = hasher.finish();

    BLOCK_CACHE.with(|cache| {
        if let Some(hit) = cache.borrow_mut().get(key) {
            return hit;
        }
        let rendered = Rc::new(render(language, body));
        cache.borrow_mut().insert(key, Rc::clone(&rendered));
        rendered
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_cache_evicts_oldest_batch_without_clearing_hot_entries() {
        let mut cache = LruBlockCache::new();
        let hot = Rc::new(vec![vec![Span::raw("hot")]]);
        cache.insert(999_999, Rc::clone(&hot));
        for k in 0..(BLOCK_CACHE_CAP as u64) {
            if k == (BLOCK_CACHE_CAP as u64) - 10 {
                assert!(cache.get(999_999).is_some());
            }
            cache.insert(k, Rc::new(vec![vec![Span::raw("cold")]]));
        }
        assert!(
            cache.get(999_999).is_some(),
            "hot entry must survive LRU batch eviction past cap"
        );
        assert!(
            cache.entries.len() <= BLOCK_CACHE_CAP,
            "cache size must stay bounded"
        );
        assert!(
            cache.get(0).is_none(),
            "oldest untouched entry should be evicted"
        );
    }

    #[test]
    fn streaming_checkpoint_does_not_duplicate_line_on_shorter_prefix_block() {
        let fallback = Style::default();
        let long_block: Vec<String> = vec![
            "fn main() {".into(),
            "    let x = 1;".into(),
            "    let y = x + 1;".into(),
        ];
        let _ = highlight_block("rs", &long_block, fallback, false, "base16-ocean.dark");

        let shorter: Vec<String> = vec!["fn main() {".into(), "    let x = 1;".into()];
        let streamed = highlight_block("rs", &shorter, fallback, false, "base16-ocean.dark");
        let direct = highlight_block("rs", &shorter, fallback, true, "base16-ocean.dark");
        assert_eq!(streamed.len(), 2);
        assert_eq!(streamed.as_ref(), direct.as_ref());
    }
}
