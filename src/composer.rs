//! Grapheme-safe composer editing primitives: Unicode grapheme cluster cursor
//! navigation, sticky-column vertical motion, bounded undo/redo stack, Emacs
//! kill ring, and `$EDITOR` external buffer handoff (`Ctrl+X E`).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Command;

use eyre::{Result, WrapErr};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MAX_UNDO_SNAPSHOTS: usize = 128;
const MAX_KILL_RING_ENTRIES: usize = 16;

/// Step one extended grapheme cluster left from byte offset `cursor`.
pub fn prev_grapheme_boundary(text: &str, cursor: usize) -> usize {
    let clamped = clamp_char_boundary(text, cursor);
    if clamped == 0 {
        return 0;
    }
    text[..clamped]
        .grapheme_indices(true)
        .next_back()
        .map(|(idx, _)| idx)
        .unwrap_or(0)
}

/// Step one extended grapheme cluster right from byte offset `cursor`.
pub fn next_grapheme_boundary(text: &str, cursor: usize) -> usize {
    let clamped = clamp_char_boundary(text, cursor);
    if clamped >= text.len() {
        return text.len();
    }
    let mut iter = text[clamped..].grapheme_indices(true);
    let Some((_, first)) = iter.next() else {
        return text.len();
    };
    clamped + first.len()
}

/// Find a byte index <= `idx` on a valid UTF-8 char boundary (MSRV 1.85 safe).
#[inline]
pub fn clamp_char_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Move cursor up (`delta = -1`) or down (`delta = 1`) by one logical line,
/// targeting `desired_col` display columns (CJK & emoji width-aware).
/// Returns `(new_byte_cursor, new_sticky_col)` or `None` if already on the
/// first/last line.
pub fn move_vertical_with_sticky_col(
    text: &str,
    cursor: usize,
    delta: isize,
    sticky_col: Option<usize>,
) -> Option<(usize, usize)> {
    let cursor = clamp_char_boundary(text, cursor);
    // Split into (start_byte, line_str)
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0usize;
    for seg in text.split('\n') {
        lines.push((offset, seg));
        offset += seg.len() + 1;
    }
    let cur_line = lines
        .iter()
        .rposition(|(start, _)| *start <= cursor)
        .unwrap_or(0);
    let target_line = if delta < 0 {
        cur_line.checked_sub(delta.unsigned_abs())?
    } else {
        let next = cur_line + delta as usize;
        if next >= lines.len() {
            return None;
        }
        next
    };
    let (cur_start, _) = lines[cur_line];
    let cur_col = UnicodeWidthStr::width(&text[cur_start..cursor]);
    let goal_col = sticky_col.unwrap_or(cur_col);

    let (target_start, target_str) = lines[target_line];
    let mut col = 0usize;
    let mut byte_in_line = 0usize;
    for (idx, g) in target_str.grapheme_indices(true) {
        let gw = UnicodeWidthStr::width(g);
        if col + gw > goal_col {
            break;
        }
        col += gw;
        byte_in_line = idx + g.len();
    }
    Some((target_start + byte_in_line, goal_col))
}

/// Snapshot captured for composer undo/redo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerSnapshot {
    pub text: String,
    pub cursor: usize,
}

/// Bounded undo/redo history for the composer buffer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposerUndoStack {
    undo: VecDeque<ComposerSnapshot>,
    redo: Vec<ComposerSnapshot>,
}

impl ComposerUndoStack {
    pub fn record(&mut self, text: &str, cursor: usize) {
        if self.undo.back().is_some_and(|s| s.text == text) {
            return;
        }
        if self.undo.len() >= MAX_UNDO_SNAPSHOTS {
            self.undo.pop_front();
        }
        self.undo.push_back(ComposerSnapshot {
            text: text.to_owned(),
            cursor,
        });
        self.redo.clear();
    }

    pub fn undo(&mut self, current_text: &str, current_cursor: usize) -> Option<ComposerSnapshot> {
        let prev = self.undo.pop_back()?;
        self.redo.push(ComposerSnapshot {
            text: current_text.to_owned(),
            cursor: current_cursor,
        });
        Some(prev)
    }

    pub fn redo(&mut self, current_text: &str, current_cursor: usize) -> Option<ComposerSnapshot> {
        let next = self.redo.pop()?;
        if self.undo.len() >= MAX_UNDO_SNAPSHOTS {
            self.undo.pop_front();
        }
        self.undo.push_back(ComposerSnapshot {
            text: current_text.to_owned(),
            cursor: current_cursor,
        });
        Some(next)
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}

/// Bounded Emacs-style kill ring (`Ctrl+K` / `Ctrl+U` / `Ctrl+W` / `Ctrl+Y`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComposerKillRing {
    entries: VecDeque<String>,
}

impl ComposerKillRing {
    pub fn push(&mut self, killed: String) {
        if killed.is_empty() {
            return;
        }
        if self.entries.len() >= MAX_KILL_RING_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(killed);
    }

    pub fn latest(&self) -> Option<&str> {
        self.entries.back().map(String::as_str)
    }
}

/// Resolve the user's preferred external editor (`$VISUAL`, then `$EDITOR`,
/// falling back to `vi` on Unix or `notepad` on Windows).
pub fn resolve_external_editor() -> String {
    std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "notepad".into()
            } else {
                "vi".into()
            }
        })
}

/// Open `initial_text` in the user's external `$VISUAL`/`$EDITOR` using a
/// temporary `.md` file. The caller MUST suspend raw mode & alternate screen
/// before invoking this and restore them afterward.
///
/// Returns `Ok(Some(edited))` when the editor exited with status 0 and the
/// content changed, or `Ok(None)` when unchanged or aborted.
pub fn edit_in_external_editor(initial_text: &str) -> Result<Option<String>> {
    let editor = resolve_external_editor();
    let tokens = crate::profiles::command_tokens(&editor);
    let Some((prog, fixed_args)) = tokens.split_first() else {
        return Ok(None);
    };
    let mut temp = tempfile::Builder::new()
        .prefix("octoscode-prompt-")
        .suffix(".md")
        .tempfile()
        .wrap_err("create temporary prompt file for $EDITOR")?;
    std::io::Write::write_all(&mut temp, initial_text.as_bytes())
        .wrap_err("write initial prompt to temp file")?;
    let path: PathBuf = temp.path().to_path_buf();

    let status = Command::new(prog)
        .args(fixed_args)
        .arg(&path)
        .status()
        .wrap_err_with(|| format!("launch external editor `{editor}`"))?;
    if !status.success() {
        return Ok(None);
    }
    let edited = std::fs::read_to_string(&path).wrap_err("read edited prompt from temp file")?;
    let trimmed_end = edited.trim_end_matches(['\r', '\n']);
    if trimmed_end == initial_text {
        Ok(None)
    } else {
        Ok(Some(trimmed_end.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grapheme_boundaries_never_split_zwj_emoji_or_cjk() {
        let s = "a👨‍👩‍👧‍👦中b";
        let p1 = next_grapheme_boundary(s, 0);
        assert_eq!(&s[0..p1], "a");
        let p2 = next_grapheme_boundary(s, p1);
        assert_eq!(&s[p1..p2], "👨‍👩‍👧‍👦");
        let p3 = next_grapheme_boundary(s, p2);
        assert_eq!(&s[p2..p3], "中");
        assert_eq!(prev_grapheme_boundary(s, p2), p1);
        assert_eq!(prev_grapheme_boundary(s, p3), p2);
    }

    #[test]
    fn sticky_column_preserves_display_column_across_short_line() {
        let text = "abcdef\nx\n123456";
        let (down1, sticky) = move_vertical_with_sticky_col(text, 5, 1, None).expect("line 1");
        assert_eq!(sticky, 5);
        assert_eq!(down1, 8); // end of "x"
        let (down2, sticky2) =
            move_vertical_with_sticky_col(text, down1, 1, Some(sticky)).expect("line 2");
        assert_eq!(sticky2, 5);
        assert_eq!(&text[down2..down2 + 1], "6");
    }

    #[test]
    fn undo_redo_and_kill_ring_round_trip() {
        let mut stack = ComposerUndoStack::default();
        stack.record("one", 3);
        stack.record("one two", 7);
        let u1 = stack.undo("one two three", 13).expect("undo");
        assert_eq!(u1.text, "one two");
        let r1 = stack.redo(&u1.text, u1.cursor).expect("redo");
        assert_eq!(r1.text, "one two three");

        let mut ring = ComposerKillRing::default();
        ring.push("alpha".into());
        ring.push("beta".into());
        assert_eq!(ring.latest(), Some("beta"));
    }
}
