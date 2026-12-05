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
use syntect::highlighting::{Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};

/// Blocks longer than this fall back to single-color rendering: the live tail
/// re-renders every frame while a block is still streaming, and the frame
/// budget must not scale with pathological block sizes.
pub const HIGHLIGHT_MAX_LINES: usize = 300;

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

thread_local! {
    static BLOCK_CACHE: RefCell<LruBlockCache> = RefCell::new(LruBlockCache::new());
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
        return Rc::new(render(language, body));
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
}
