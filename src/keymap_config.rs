//! Declarative configurable keymap (`~/.config/octoscode/keymap.toml`) and
//! `Ctrl+X` leader-key chord resolver.
//!
//! Resolves Ctrl-key exhaustion by letting power users trigger secondary
//! commands via `Ctrl+X <letter>` (e.g. `Ctrl+X E` for `$EDITOR`, `Ctrl+X P`
//! for the fuzzy command palette, `Ctrl+X F` for transcript search, `Ctrl+X Y`
//! for copy-last-code-block, `Ctrl+X A` for the Swarm cockpit) and customize
//! bindings in TOML without recompiling.

use std::collections::HashMap;
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;

/// High-level bindable TUI shortcut actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoundAction {
    CommandPalette,
    ReverseHistorySearch,
    TranscriptSearch,
    OpenExternalEditor,
    CopyLastCodeBlock,
    SwarmCockpit,
    ToggleWorkMode,
    ComposerUndo,
    ComposerRedo,
    LeaderPrefix,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyChord {
    pub code: KeyCode,
    pub modifiers: KeyModifiers,
}

impl KeyChord {
    pub fn matches(&self, key: &KeyEvent) -> bool {
        let norm_code = match key.code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            other => other,
        };
        let norm_mods =
            key.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        self.code == norm_code && self.modifiers == norm_mods
    }

    /// Parse a human-readable key spec like `"ctrl+p"`, `"ctrl+shift+z"`, `"alt+e"`, `"shift+tab"`.
    pub fn parse(spec: &str) -> Option<Self> {
        let mut modifiers = KeyModifiers::NONE;
        let mut key_part: Option<&str> = None;
        for part in spec.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers |= KeyModifiers::CONTROL,
                "alt" | "meta" | "opt" => modifiers |= KeyModifiers::ALT,
                "shift" => modifiers |= KeyModifiers::SHIFT,
                _ => key_part = Some(part),
            }
        }
        let key_part = key_part?;
        let code = match key_part.to_ascii_lowercase().as_str() {
            "tab" => {
                if modifiers.contains(KeyModifiers::SHIFT) {
                    KeyCode::BackTab
                } else {
                    KeyCode::Tab
                }
            }
            "backtab" => KeyCode::BackTab,
            "enter" | "ret" => KeyCode::Enter,
            "esc" | "escape" => KeyCode::Esc,
            "space" => KeyCode::Char(' '),
            s if s.chars().count() == 1 => KeyCode::Char(s.chars().next()?),
            _ => return None,
        };
        Some(Self { code, modifiers })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct KeymapFile {
    #[serde(default)]
    bindings: HashMap<String, String>,
    #[serde(default)]
    leader: HashMap<String, String>,
}

/// Active keymap resolving direct chords and `Ctrl+X <char>` leader chords.
#[derive(Debug, Clone)]
pub struct KeymapConfig {
    direct: Vec<(KeyChord, BoundAction)>,
    custom_direct: Vec<(KeyChord, BoundAction)>,
    leader: HashMap<char, BoundAction>,
}

impl Default for KeymapConfig {
    fn default() -> Self {
        let mut direct = Vec::new();
        for (spec, action) in [
            ("ctrl+p", BoundAction::CommandPalette),
            ("ctrl+r", BoundAction::ReverseHistorySearch),
            ("ctrl+f", BoundAction::TranscriptSearch),
            ("ctrl+z", BoundAction::ComposerUndo),
            ("ctrl+shift+z", BoundAction::ComposerRedo),
            ("ctrl+x", BoundAction::LeaderPrefix),
            ("shift+tab", BoundAction::ToggleWorkMode),
        ] {
            if let Some(chord) = KeyChord::parse(spec) {
                direct.push((chord, action));
            }
        }
        let mut leader = HashMap::new();
        leader.insert('e', BoundAction::OpenExternalEditor);
        leader.insert('p', BoundAction::CommandPalette);
        leader.insert('r', BoundAction::ReverseHistorySearch);
        leader.insert('f', BoundAction::TranscriptSearch);
        leader.insert('y', BoundAction::CopyLastCodeBlock);
        leader.insert('a', BoundAction::SwarmCockpit);
        leader.insert('m', BoundAction::ToggleWorkMode);
        Self {
            direct,
            custom_direct: Vec::new(),
            leader,
        }
    }
}

fn action_from_name(name: &str) -> Option<BoundAction> {
    match name.trim().to_ascii_lowercase().as_str() {
        "command_palette" => Some(BoundAction::CommandPalette),
        "reverse_history_search" | "history_search" => Some(BoundAction::ReverseHistorySearch),
        "transcript_search" | "search_transcript" => Some(BoundAction::TranscriptSearch),
        "open_editor" | "external_editor" => Some(BoundAction::OpenExternalEditor),
        "copy_code_block" | "copy_last_code_block" => Some(BoundAction::CopyLastCodeBlock),
        "swarm_cockpit" | "agents" => Some(BoundAction::SwarmCockpit),
        "toggle_work_mode" | "work_mode" => Some(BoundAction::ToggleWorkMode),
        "undo" | "composer_undo" => Some(BoundAction::ComposerUndo),
        "redo" | "composer_redo" => Some(BoundAction::ComposerRedo),
        "leader" | "leader_prefix" => Some(BoundAction::LeaderPrefix),
        _ => None,
    }
}

impl KeymapConfig {
    /// Merge user overrides from a TOML string on top of the built-in defaults.
    pub fn from_toml_str(toml_src: &str) -> Self {
        let mut cfg = Self::default();
        let Ok(parsed) = toml::from_str::<KeymapFile>(toml_src) else {
            return cfg;
        };
        for (action_name, chord_spec) in parsed.bindings {
            if let (Some(action), Some(chord)) =
                (action_from_name(&action_name), KeyChord::parse(&chord_spec))
            {
                cfg.direct.retain(|(_, a)| *a != action);
                cfg.direct.push((chord.clone(), action));
                cfg.custom_direct.retain(|(_, a)| *a != action);
                cfg.custom_direct.push((chord, action));
            }
        }
        for (action_name, key_str) in parsed.leader {
            if let Some(action) = action_from_name(&action_name)
                && let Some(ch) = key_str.trim().chars().next()
            {
                cfg.leader.insert(ch.to_ascii_lowercase(), action);
            }
        }
        cfg
    }

    /// Best-effort load from `~/.config/octoscode/keymap.toml`, falling back to
    /// built-in defaults if absent or invalid.
    pub fn load_default() -> Self {
        let path = default_keymap_path();
        match path.and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(contents) => Self::from_toml_str(&contents),
            None => Self::default(),
        }
    }

    pub fn resolve_direct(&self, key: &KeyEvent) -> Option<BoundAction> {
        self.direct
            .iter()
            .find(|(chord, _)| chord.matches(key))
            .map(|(_, action)| *action)
    }

    /// Resolve only user-configured `[bindings]` overrides from `keymap.toml`,
    /// letting custom bindings take priority without disturbing default
    /// contextual precedences.
    pub fn resolve_custom_direct(&self, key: &KeyEvent) -> Option<BoundAction> {
        self.custom_direct
            .iter()
            .find(|(chord, _)| chord.matches(key))
            .map(|(_, action)| *action)
    }

    pub fn resolve_leader(&self, key: &KeyEvent) -> Option<BoundAction> {
        let KeyCode::Char(ch) = key.code else {
            return None;
        };
        self.leader.get(&ch.to_ascii_lowercase()).copied()
    }
}

pub fn default_keymap_path() -> Option<PathBuf> {
    crate::cli::default_config_path()?
        .parent()
        .map(|dir| dir.join("keymap.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_keymap_resolves_direct_and_leader_chords() {
        let km = KeymapConfig::default();
        assert_eq!(
            km.resolve_direct(&KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            Some(BoundAction::CommandPalette)
        );
        assert_eq!(
            km.resolve_direct(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            Some(BoundAction::LeaderPrefix)
        );
        assert_eq!(
            km.resolve_leader(&KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE)),
            Some(BoundAction::OpenExternalEditor)
        );
        assert_eq!(
            km.resolve_leader(&KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            Some(BoundAction::CopyLastCodeBlock)
        );
    }

    #[test]
    fn custom_toml_overrides_binding_and_leader() {
        let km = KeymapConfig::from_toml_str(
            r#"
[bindings]
command_palette = "ctrl+k"
[leader]
open_editor = "v"
"#,
        );
        assert_eq!(
            km.resolve_direct(&KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            Some(BoundAction::CommandPalette)
        );
        assert_eq!(
            km.resolve_direct(&KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(
            km.resolve_leader(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE)),
            Some(BoundAction::OpenExternalEditor)
        );
    }
}
