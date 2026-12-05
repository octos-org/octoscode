//! CommonMark + GitHub Flavored Markdown (GFM) renderer backed by
//! `pulldown-cmark`.
//!
//! Handles GFM tables (Unicode-width box-drawn columns), real `[x]`/`[ ]` task
//! list checkboxes, nested lists & blockquotes, tilde (`~~~`) & multi-backtick
//! fences, inline formatting, and code-block extraction for one-key copying.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::theme::Palette;

/// A fenced/indented code block extracted from Markdown text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedCodeBlock {
    pub language: String,
    pub code: String,
}

/// Extract all fenced code blocks from `markdown` in document order.
pub fn extract_code_blocks(markdown: &str) -> Vec<ExtractedCodeBlock> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let mut blocks = Vec::new();
    let mut in_code = false;
    let mut lang = String::new();
    let mut buf = String::new();

    for event in Parser::new_ext(markdown, opts) {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                in_code = true;
                lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                buf.clear();
            }
            Event::End(TagEnd::CodeBlock) => {
                if in_code {
                    let trimmed = buf.trim_end_matches('\n').to_string();
                    blocks.push(ExtractedCodeBlock {
                        language: std::mem::take(&mut lang),
                        code: trimmed,
                    });
                    buf.clear();
                    in_code = false;
                }
            }
            Event::Text(text) if in_code => buf.push_str(&text),
            _ => {}
        }
    }
    blocks
}

/// Quick check whether `markdown` contains GFM features that benefit from full
/// `pulldown-cmark` block rendering (GFM pipe tables or task-list checkboxes).
pub fn contains_gfm_table_or_tasklist(markdown: &str) -> bool {
    let mut prev_has_pipe = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("- [ ] ")
            || trimmed.starts_with("- [x] ")
            || trimmed.starts_with("- [X] ")
            || trimmed.starts_with("* [ ] ")
            || trimmed.starts_with("* [x] ")
            || trimmed.starts_with("* [X] ")
        {
            return true;
        }
        let is_table_sep = prev_has_pipe
            && trimmed.contains('-')
            && trimmed.contains('|')
            && trimmed
                .chars()
                .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'));
        if is_table_sep {
            return true;
        }
        prev_has_pipe = trimmed.contains('|');
    }
    false
}

/// Render Markdown (including GFM tables, checkboxes, nested lists, blockquotes,
/// and syntax-highlighted code blocks) to styled ratatui `Line<'static>`s.
pub fn render_gfm_markdown(
    markdown: &str,
    max_width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let mut out: Vec<Line<'static>> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut style_stack: Vec<Style> = vec![Style::default().fg(palette.text)];
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut blockquote_depth: usize = 0;

    // Code block accumulator
    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();

    // Table accumulator
    let mut in_table = false;
    let mut table_head: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_cell = String::new();
    let mut in_table_head = false;
    let mut in_cell = false;

    let flush_line =
        |out: &mut Vec<Line<'static>>, cur_spans: &mut Vec<Span<'static>>, bq: usize| {
            if cur_spans.is_empty() {
                return;
            }
            let mut line_spans = Vec::new();
            for _ in 0..bq {
                line_spans.push(Span::styled("│ ", Style::default().fg(palette.frame)));
            }
            line_spans.append(cur_spans);
            out.push(Line::from(line_spans));
        };

    for event in Parser::new_ext(markdown, opts) {
        if in_table {
            match event {
                Event::Start(Tag::TableHead) => {
                    in_table_head = true;
                    cur_row.clear();
                }
                Event::End(TagEnd::TableHead) => {
                    table_head = std::mem::take(&mut cur_row);
                    in_table_head = false;
                }
                Event::Start(Tag::TableRow) => cur_row.clear(),
                Event::End(TagEnd::TableRow) => {
                    if !in_table_head {
                        table_rows.push(std::mem::take(&mut cur_row));
                    }
                }
                Event::Start(Tag::TableCell) => {
                    in_cell = true;
                    cur_cell.clear();
                }
                Event::End(TagEnd::TableCell) => {
                    in_cell = false;
                    cur_row.push(std::mem::take(&mut cur_cell).trim().to_string());
                }
                Event::End(TagEnd::Table) => {
                    in_table = false;
                    out.extend(render_table(&table_head, &table_rows, max_width, palette));
                    out.push(Line::default());
                    table_head.clear();
                    table_rows.clear();
                }
                Event::Text(t) | Event::Code(t) if in_cell => cur_cell.push_str(&t),
                Event::SoftBreak | Event::HardBreak if in_cell => cur_cell.push(' '),
                _ => {}
            }
            continue;
        }

        if in_code_block {
            match event {
                Event::Text(t) => code_buf.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    in_code_block = false;
                    let header = if code_lang.is_empty() {
                        "─── code ───".to_string()
                    } else {
                        format!("─── {code_lang} ───")
                    };
                    out.push(Line::from(Span::styled(
                        header,
                        Style::default().fg(palette.muted),
                    )));
                    let code_lines: Vec<&str> = code_buf.trim_end_matches('\n').lines().collect();
                    let highlighted = crate::highlight::highlight_block_cached(
                        &code_lang,
                        palette.code_theme,
                        &code_lines,
                        Style::default().fg(palette.text),
                    );
                    for spans in highlighted.iter() {
                        let mut row = vec![Span::styled("  ", Style::default())];
                        row.extend(spans.iter().cloned());
                        out.push(Line::from(row));
                    }
                    out.push(Line::default());
                    code_lang.clear();
                    code_buf.clear();
                }
                _ => {}
            }
            continue;
        }

        let current_style = *style_stack.last().unwrap_or(&Style::default());
        match event {
            Event::Start(Tag::Table(_)) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                in_table = true;
                table_head.clear();
                table_rows.clear();
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                in_code_block = true;
                code_lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                code_buf.clear();
            }
            Event::Start(Tag::Heading { level, .. }) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                let color = match level {
                    HeadingLevel::H1 | HeadingLevel::H2 => palette.accent,
                    _ => palette.highlight,
                };
                style_stack.push(Style::default().fg(color).add_modifier(Modifier::BOLD));
            }
            Event::End(TagEnd::Heading(_)) => {
                style_stack.pop();
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                out.push(Line::default());
            }
            Event::Start(Tag::Paragraph) => {}
            Event::End(TagEnd::Paragraph) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                if list_stack.is_empty() {
                    out.push(Line::default());
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                blockquote_depth += 1;
                style_stack.push(
                    Style::default()
                        .fg(palette.muted)
                        .add_modifier(Modifier::ITALIC),
                );
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                blockquote_depth = blockquote_depth.saturating_sub(1);
                style_stack.pop();
            }
            Event::Start(Tag::List(start)) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                list_stack.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                list_stack.pop();
                if list_stack.is_empty() {
                    out.push(Line::default());
                }
            }
            Event::Start(Tag::Item) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                let marker = match list_stack.last_mut() {
                    Some(Some(num)) => {
                        let s = format!("{indent}{num}. ");
                        *num += 1;
                        s
                    }
                    _ => format!("{indent}• "),
                };
                cur_spans.push(Span::styled(marker, Style::default().fg(palette.accent)));
            }
            Event::End(TagEnd::Item) => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
            }
            Event::TaskListMarker(checked) => {
                // Replace the generic bullet marker with a crisp checkbox glyph.
                if let Some(last) = cur_spans.last_mut() {
                    if last.content.ends_with("• ") {
                        let indent = last.content.trim_end_matches("• ").to_string();
                        let (glyph, color) = if checked {
                            ("☑ ", palette.success)
                        } else {
                            ("☐ ", palette.muted)
                        };
                        *last =
                            Span::styled(format!("{indent}{glyph}"), Style::default().fg(color));
                    }
                }
            }
            Event::Start(Tag::Strong) => {
                style_stack.push(current_style.add_modifier(Modifier::BOLD));
            }
            Event::End(TagEnd::Strong) => {
                style_stack.pop();
            }
            Event::Start(Tag::Emphasis) => {
                style_stack.push(current_style.add_modifier(Modifier::ITALIC));
            }
            Event::End(TagEnd::Emphasis) => {
                style_stack.pop();
            }
            Event::Start(Tag::Strikethrough) => {
                style_stack.push(current_style.add_modifier(Modifier::CROSSED_OUT));
            }
            Event::End(TagEnd::Strikethrough) => {
                style_stack.pop();
            }
            Event::Start(Tag::Link { .. }) => {
                style_stack.push(
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::UNDERLINED),
                );
            }
            Event::End(TagEnd::Link) => {
                style_stack.pop();
            }
            Event::Code(inline) => {
                cur_spans.push(Span::styled(
                    format!("`{inline}`"),
                    Style::default().fg(palette.highlight),
                ));
            }
            Event::Text(text) => {
                cur_spans.push(Span::styled(text.into_string(), current_style));
            }
            Event::SoftBreak => {
                cur_spans.push(Span::styled(" ", current_style));
            }
            Event::HardBreak => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
            }
            Event::Rule => {
                flush_line(&mut out, &mut cur_spans, blockquote_depth);
                let rule_len = max_width.clamp(12, 60);
                out.push(Line::from(Span::styled(
                    "─".repeat(rule_len),
                    Style::default().fg(palette.frame),
                )));
            }
            _ => {}
        }
    }

    flush_line(&mut out, &mut cur_spans, blockquote_depth);
    while out.last().is_some_and(|l| l.spans.is_empty()) {
        out.pop();
    }
    out
}

fn pad_to_width(text: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(text);
    if w <= width {
        format!("{text}{}", " ".repeat(width - w))
    } else if width <= 1 {
        "…".repeat(width)
    } else {
        let mut out = String::new();
        let mut used = 0usize;
        for ch in text.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw + 1 > width {
                break;
            }
            out.push(ch);
            used += cw;
        }
        out.push('…');
        used += 1;
        if used < width {
            out.push_str(&" ".repeat(width - used));
        }
        out
    }
}

fn render_table(
    head: &[String],
    rows: &[Vec<String>],
    max_width: usize,
    palette: Palette,
) -> Vec<Line<'static>> {
    let ncols = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if ncols == 0 {
        return Vec::new();
    }
    let mut widths = vec![1usize; ncols];
    for (i, cell) in head.iter().enumerate() {
        widths[i] = widths[i].max(UnicodeWidthStr::width(cell.as_str()));
    }
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(UnicodeWidthStr::width(cell.as_str()));
        }
    }
    // Constrain total table width (`1 + sum(w + 3)`) within max_width.
    let budget = max_width.max(ncols * 4 + 1);
    let overhead = 1 + ncols * 3;
    let avail = budget.saturating_sub(overhead).max(ncols);
    let sum: usize = widths.iter().sum();
    if sum > avail {
        let mut remaining = sum - avail;
        while remaining > 0 {
            if let Some((idx, _)) = widths.iter().enumerate().max_by_key(|(_, w)| **w) {
                if widths[idx] <= 3 {
                    break;
                }
                widths[idx] -= 1;
                remaining -= 1;
            } else {
                break;
            }
        }
    }

    let border_style = Style::default().fg(palette.frame);
    let head_style = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let cell_style = Style::default().fg(palette.text);

    let border_line = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let segs: Vec<String> = widths.iter().map(|&w| "─".repeat(w + 2)).collect();
        Line::from(Span::styled(
            format!("{left}{}{right}", segs.join(mid)),
            border_style,
        ))
    };

    let mut lines = Vec::with_capacity(rows.len() + 4);
    lines.push(border_line("┌", "┬", "┐"));
    if !head.is_empty() {
        let mut spans = vec![Span::styled("│", border_style)];
        for (i, &w) in widths.iter().enumerate() {
            let text = head.get(i).map(String::as_str).unwrap_or("");
            spans.push(Span::styled(
                format!(" {} ", pad_to_width(text, w)),
                head_style,
            ));
            spans.push(Span::styled("│", border_style));
        }
        lines.push(Line::from(spans));
        lines.push(border_line("├", "┼", "┤"));
    }
    for row in rows {
        let mut spans = vec![Span::styled("│", border_style)];
        for (i, &w) in widths.iter().enumerate() {
            let text = row.get(i).map(String::as_str).unwrap_or("");
            spans.push(Span::styled(
                format!(" {} ", pad_to_width(text, w)),
                cell_style,
            ));
            spans.push(Span::styled("│", border_style));
        }
        lines.push(Line::from(spans));
    }
    lines.push(border_line("└", "┴", "┘"));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::ThemeName;

    #[test]
    fn renders_gfm_table_and_tasklist_checkboxes() {
        let md = "| Tool | Status |\n| --- | --- |\n| build | ok |\n\n- [x] done\n- [ ] todo\n";
        assert!(contains_gfm_table_or_tasklist(md));
        let lines = render_gfm_markdown(md, 60, Palette::for_theme(ThemeName::Codex));
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("┌"), "missing box border:\n{joined}");
        assert!(joined.contains("Tool"), "missing header:\n{joined}");
        assert!(joined.contains("☑ done"), "missing checked box:\n{joined}");
        assert!(
            joined.contains("☐ todo"),
            "missing unchecked box:\n{joined}"
        );
    }

    #[test]
    fn extracts_tilde_and_backtick_code_blocks() {
        let md = "intro\n```rust\nfn main() {}\n```\n~~~python\nprint(1)\n~~~\n";
        let blocks = extract_code_blocks(md);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].language, "rust");
        assert_eq!(blocks[0].code, "fn main() {}");
        assert_eq!(blocks[1].language, "python");
        assert_eq!(blocks[1].code, "print(1)");
    }
}
