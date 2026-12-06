//! Diff-viewer presentation helpers: intra-line word-level diff highlighting
//! powered by `similar::TextDiff::from_words`, syntax-extension mapping, and
//! Unicode-width-aware horizontal span slicing.

use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use similar::{ChangeTag, TextDiff};
use unicode_width::UnicodeWidthChar;

use crate::theme::Palette;

/// Compute paired intra-line word-diff spans for a deleted (`old_line`) and
/// inserted (`new_line`) line inside a unified diff hunk. Unchanged words use
/// the base diff style; exact changed tokens get bold emphasis so the reader's
/// eye snaps straight to the edit.
fn tokenize_code_words(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut iter = line.char_indices().peekable();
    while let Some((start, ch)) = iter.next() {
        let mut end = start + ch.len_utf8();
        if ch.is_alphanumeric() || ch == '_' {
            while let Some(&(i, next)) = iter.peek() {
                if next.is_alphanumeric() || next == '_' {
                    end = i + next.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
        } else if ch.is_whitespace() {
            while let Some(&(i, next)) = iter.peek() {
                if next.is_whitespace() {
                    end = i + next.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
        }
        tokens.push(&line[start..end]);
    }
    tokens
}

pub fn highlight_word_diff_pair(
    old_line: &str,
    new_line: &str,
    palette: Palette,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let old_tokens = tokenize_code_words(old_line);
    let new_tokens = tokenize_code_words(new_line);
    let diff = TextDiff::from_slices(&old_tokens, &new_tokens);
    let del_base = Style::default().fg(palette.danger).bg(palette.danger_bg);
    let del_emph = del_base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let add_base = Style::default().fg(palette.success).bg(palette.success_bg);
    let add_emph = add_base.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);

    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();
    for change in diff.iter_all_changes() {
        let value = (*change.value()).to_string();
        match change.tag() {
            ChangeTag::Equal => {
                old_spans.push(Span::styled(value.clone(), del_base));
                new_spans.push(Span::styled(value, add_base));
            }
            ChangeTag::Delete => {
                old_spans.push(Span::styled(value, del_emph));
            }
            ChangeTag::Insert => {
                new_spans.push(Span::styled(value, add_emph));
            }
        }
    }
    (old_spans, new_spans)
}

/// Slice a sequence of styled spans horizontally by `scroll_cols` display
/// columns and bound the output to at most `max_cols` columns (never splitting
/// multi-byte UTF-8 or wide CJK characters).
pub fn slice_spans_horizontal(
    spans: &[Span<'static>],
    scroll_cols: usize,
    max_cols: usize,
) -> Vec<Span<'static>> {
    if max_cols == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut col = 0usize;
    let mut emitted = 0usize;

    'spans: for span in spans {
        let mut piece = String::new();
        for ch in span.content.chars() {
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if col + cw <= scroll_cols {
                col += cw;
                continue;
            }
            // Character straddles scroll_cols: emit a space placeholder to
            // keep column alignment intact.
            if col < scroll_cols {
                let overflow = (col + cw) - scroll_cols;
                let take = overflow.min(max_cols.saturating_sub(emitted));
                for _ in 0..take {
                    piece.push(' ');
                }
                emitted += take;
                col += cw;
                continue;
            }
            if emitted + cw > max_cols {
                if !piece.is_empty() {
                    out.push(Span::styled(piece, span.style));
                }
                break 'spans;
            }
            piece.push(ch);
            emitted += cw;
            col += cw;
        }
        if !piece.is_empty() {
            out.push(Span::styled(piece, span.style));
        }
        if emitted >= max_cols {
            break;
        }
    }
    out
}

/// Infer a syntect language token from a file path extension.
pub fn language_token_for_path(path: &str) -> &str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "rs" => "rs",
        "ts" | "tsx" => "ts",
        "js" | "jsx" | "mjs" | "cjs" => "js",
        "py" => "py",
        "go" => "go",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "md",
        "sh" | "bash" | "zsh" => "sh",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "sql" => "sql",
        "html" | "htm" => "html",
        "css" => "css",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ThemeName;

    #[test]
    fn word_diff_highlights_only_changed_tokens() {
        let palette = Palette::for_theme(ThemeName::Codex);
        let (old_s, new_s) =
            highlight_word_diff_pair("let count = 10;", "let count = 42;", palette);
        let del_bold: String = old_s
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
            .map(|s| s.content.as_ref())
            .collect();
        let add_bold: String = new_s
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(del_bold, "10");
        assert_eq!(add_bold, "42");
    }

    #[test]
    fn horizontal_slice_respects_cjk_widths() {
        let spans = vec![Span::raw("ab中文cd")];
        let sliced = slice_spans_horizontal(&spans, 3, 4);
        let text: String = sliced.iter().map(|s| s.content.as_ref()).collect();
        // col 0='a', 1='b', 2..4='中' (straddles scroll=3 -> 1 space), 4..6='文', 6='c' -> " 文c"
        assert_eq!(text, " 文c");
    }

    #[test]
    fn horizontal_slice_stops_all_spans_when_wide_glyph_does_not_fit() {
        let spans = vec![Span::raw("xab中"), Span::raw(";")];
        let sliced = slice_spans_horizontal(&spans, 1, 3);
        let text: String = sliced.iter().map(|s| s.content.as_ref()).collect();
        // 'a' (1) + 'b' (1) = 2 cols; '中' needs 2 cols (> 3) so traversal stops
        // without leaking ';' from the following span.
        assert_eq!(text, "ab");
    }
}
