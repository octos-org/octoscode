//! Modern terminal protocol helpers: OSC 8 hyperlinks, OSC 0/2 dynamic window
//! titles, OSC 9/777 unfocused desktop notifications, DECSCUSR cursor shapes,
//! and Kitty Keyboard Protocol (CSI-u) push/pop wrappers.
//!
//! Every control-string builder sanitizes its payloads to prevent escape-
//! sequence injection from untrusted tool output, session titles, or URLs.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static KITTY_KEYBOARD_ACTIVE: AtomicBool = AtomicBool::new(false);

use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;

/// DECSCUSR cursor shape modes supported by xterm, Kitty, WezTerm, Ghostty,
/// iTerm2, Alacritty, and Windows Terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Default,
    SteadyBlock,
    SteadyBar,
}

impl CursorShape {
    pub fn decscusr_sequence(self) -> &'static str {
        match self {
            Self::Default => "\x1b[0 q",
            Self::SteadyBlock => "\x1b[2 q",
            Self::SteadyBar => "\x1b[6 q",
        }
    }
}

fn sanitize_osc_text(raw: &str, max_chars: usize) -> String {
    let stripped = crate::sanitize::strip_terminal_controls(raw);
    let cleaned: String = stripped
        .chars()
        .filter(|&c| !c.is_control() && c != '\x07' && c != '\x1b')
        .take(max_chars)
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Format an OSC 8 terminal hyperlink (`ESC ] 8 ; ; url BEL label ESC ] 8 ; ; BEL`).
/// Only allows `http://`, `https://`, and `file://` schemes; returns plain
/// sanitized `label` for disallowed/unsafe URLs.
pub fn osc8_hyperlink(url: &str, label: &str) -> String {
    let safe_label = sanitize_osc_text(label, 256);
    let trimmed_url = url.trim();
    let allowed = trimmed_url.starts_with("https://")
        || trimmed_url.starts_with("http://")
        || trimmed_url.starts_with("file://");
    if !allowed
        || trimmed_url
            .chars()
            .any(|c| c.is_control() || c == '\x1b' || c == '\x07' || c.is_whitespace())
    {
        return safe_label;
    }
    format!("\x1b]8;;{trimmed_url}\x07{safe_label}\x1b]8;;\x07")
}

/// Build an OSC 0 dynamic terminal window/tab title sequence.
pub fn osc_window_title(project: &str, working: bool) -> String {
    let safe_project = sanitize_osc_text(project, 64);
    let state = if working { "working" } else { "idle" };
    let title = if safe_project.is_empty() {
        format!("octoscode · {state}")
    } else {
        format!("octoscode · {safe_project} [{state}]")
    };
    format!("\x1b]0;{title}\x07")
}

/// Reset window title on clean exit.
pub fn osc_reset_title() -> &'static str {
    "\x1b]0;\x07"
}

/// Build an OSC 9 / OSC 777 desktop attention notification sequence (emitted
/// only when the terminal is unfocused). Uses OSC 777 (`notify;title;body`)
/// which Ghostty, WezTerm, foot, rxvt-unicode, and iTerm2 bridges recognize,
/// and falls back cleanly on OSC 9 terminals when `use_osc9` is true.
pub fn osc_desktop_notification(title: &str, body: &str, use_osc9: bool) -> String {
    let safe_title = sanitize_osc_text(title, 64).replace(';', " ");
    let safe_body = sanitize_osc_text(body, 160).replace(';', " ");
    if use_osc9 {
        if safe_body.is_empty() {
            format!("\x1b]9;{safe_title}\x07")
        } else {
            format!("\x1b]9;{safe_title}: {safe_body}\x07")
        }
    } else {
        format!("\x1b]777;notify;{safe_title};{safe_body}\x07")
    }
}

/// Heuristic check whether the current terminal is known to support Kitty
/// keyboard enhancement flags safely without garbling input.
pub fn kitty_keyboard_env_supported() -> bool {
    if std::env::var_os("TERM").is_some_and(|t| t == "dumb") {
        return false;
    }
    std::env::var_os("KITTY_WINDOW_ID").is_some()
        || std::env::var_os("WEZTERM_EXECUTABLE").is_some()
        || std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some()
        || std::env::var("TERM_PROGRAM")
            .ok()
            .is_some_and(|p| matches!(p.as_str(), "WezTerm" | "ghostty" | "iTerm.app" | "rio"))
}

/// Push Kitty Keyboard Protocol flags if supported; returns `true` if pushed
/// so teardown knows to pop them symmetrically.
pub fn try_push_kitty_keyboard<W: Write>(out: &mut W) -> bool {
    if !kitty_keyboard_env_supported() {
        return false;
    }
    let ok = execute!(
        out,
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        )
    )
    .is_ok();
    if ok {
        KITTY_KEYBOARD_ACTIVE.store(true, Ordering::Release);
    }
    ok
}

/// Symmetrically pop Kitty Keyboard Protocol flags when previously pushed.
pub fn try_pop_kitty_keyboard<W: Write>(out: &mut W, was_pushed: bool) {
    if was_pushed {
        KITTY_KEYBOARD_ACTIVE.store(false, Ordering::Release);
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
}

/// Best-effort panic-hook cleanup: pops Kitty keyboard mode only if this
/// process actually pushed it.
pub fn pop_kitty_keyboard_if_active<W: Write>(out: &mut W) {
    if KITTY_KEYBOARD_ACTIVE.swap(false, Ordering::AcqRel) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc8_allows_https_and_rejects_javascript_or_escapes() {
        let link = osc8_hyperlink("https://example.com/a", "docs");
        assert_eq!(link, "\x1b]8;;https://example.com/a\x07docs\x1b]8;;\x07");
        assert_eq!(osc8_hyperlink("javascript:alert(1)", "bad"), "bad");
        assert_eq!(osc8_hyperlink("https://a.test/\x07injected", "bad"), "bad");
    }

    #[test]
    fn osc_title_and_notification_strip_control_injection() {
        let title = osc_window_title("proj\x1b]52;c;evil\x07", true);
        assert!(title.starts_with("\x1b]0;octoscode · "));
        assert!(title.ends_with("[working]\x07"));
        assert_eq!(title.matches('\x1b').count(), 1);

        let notif = osc_desktop_notification("Done;now", "body\x07;tail", false);
        assert_eq!(notif, "\x1b]777;notify;Done now;body tail\x07");
        let osc9 = osc_desktop_notification("Done", "ready", true);
        assert_eq!(osc9, "\x1b]9;Done: ready\x07");
    }

    #[test]
    fn decscusr_emits_standard_csi_q_codes() {
        assert_eq!(CursorShape::SteadyBar.decscusr_sequence(), "\x1b[6 q");
        assert_eq!(CursorShape::SteadyBlock.decscusr_sequence(), "\x1b[2 q");
        assert_eq!(CursorShape::Default.decscusr_sequence(), "\x1b[0 q");
    }
}
