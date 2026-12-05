use ratatui::style::{Color, Style};

use crate::cli::ThemeName;

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub surface: Color,
    pub surface_alt: Color,
    pub frame: Color,
    pub accent: Color,
    pub highlight: Color,
    pub text: Color,
    pub muted: Color,
    pub success: Color,
    pub success_bg: Color,
    pub danger: Color,
    pub danger_bg: Color,
    pub diff_context_bg: Color,
    /// syntect theme (from the default theme set) used for fenced-code
    /// highlighting under this UI theme. Foreground-only at render time.
    pub code_theme: &'static str,
}

impl Palette {
    /// The `Terminal` theme as a PURE function of the detected background, so
    /// both the light and dark branches are unit-testable (the live OSC probe
    /// can't be forced from a test). `for_theme` calls this with the probed
    /// value; tests call it directly with an explicit bool.
    pub fn terminal(is_light: bool) -> Self {
        Self {
            surface: Color::Reset,
            surface_alt: Color::Reset,
            frame: if is_light {
                Color::DarkGray
            } else {
                Color::Gray
            },
            accent: Color::Cyan,
            highlight: Color::Yellow,
            text: Color::Reset,
            muted: if is_light {
                Color::DarkGray
            } else {
                Color::Gray
            },
            success: Color::Cyan,
            success_bg: Color::Reset,
            danger: Color::Red,
            danger_bg: Color::Reset,
            diff_context_bg: Color::Reset,
            code_theme: if is_light {
                "base16-github.light"
            } else {
                "base16-eighties.dark"
            },
        }
    }

    pub fn for_theme(theme: ThemeName) -> Self {
        match theme {
            ThemeName::Terminal => {
                Self::terminal(crate::terminal_probe::terminal_info().is_light_bg())
            }
            ThemeName::Slate => Self {
                surface: Color::Rgb(20, 25, 35),
                surface_alt: Color::Rgb(28, 34, 46),
                frame: Color::Rgb(48, 57, 73),
                accent: Color::Rgb(99, 151, 255),
                highlight: Color::Rgb(246, 199, 94),
                text: Color::Rgb(230, 236, 242),
                muted: Color::Rgb(145, 156, 170),
                success: Color::Rgb(91, 196, 129),
                success_bg: Color::Rgb(22, 48, 36),
                danger: Color::Rgb(232, 95, 95),
                danger_bg: Color::Rgb(58, 28, 32),
                diff_context_bg: Color::Rgb(24, 31, 43),
                code_theme: "base16-ocean.dark",
            },
            ThemeName::Codex => Self {
                surface: Color::Rgb(15, 18, 24),
                surface_alt: Color::Rgb(26, 30, 39),
                frame: Color::Rgb(90, 94, 108),
                accent: Color::Rgb(110, 188, 255),
                highlight: Color::Rgb(255, 209, 102),
                text: Color::Rgb(236, 239, 244),
                muted: Color::Rgb(154, 162, 175),
                success: Color::Rgb(104, 211, 145),
                success_bg: Color::Rgb(18, 50, 34),
                danger: Color::Rgb(248, 113, 113),
                danger_bg: Color::Rgb(64, 27, 32),
                diff_context_bg: Color::Rgb(22, 26, 34),
                code_theme: "base16-eighties.dark",
            },
            ThemeName::Claude => Self {
                surface: Color::Rgb(38, 31, 26),
                surface_alt: Color::Rgb(54, 44, 36),
                frame: Color::Rgb(92, 78, 65),
                accent: Color::Rgb(242, 143, 93),
                highlight: Color::Rgb(126, 210, 166),
                text: Color::Rgb(244, 241, 234),
                muted: Color::Rgb(174, 164, 150),
                success: Color::Rgb(120, 205, 150),
                success_bg: Color::Rgb(37, 58, 43),
                danger: Color::Rgb(235, 111, 106),
                danger_bg: Color::Rgb(70, 38, 34),
                diff_context_bg: Color::Rgb(45, 37, 31),
                code_theme: "base16-mocha.dark",
            },
            ThemeName::Solarized => Self {
                surface: Color::Rgb(0, 43, 54),
                surface_alt: Color::Rgb(7, 54, 66),
                frame: Color::Rgb(88, 110, 117),
                accent: Color::Rgb(38, 139, 210),
                highlight: Color::Rgb(181, 137, 0),
                text: Color::Rgb(238, 232, 213),
                muted: Color::Rgb(147, 161, 161),
                success: Color::Rgb(133, 153, 0),
                success_bg: Color::Rgb(17, 67, 48),
                danger: Color::Rgb(220, 50, 47),
                danger_bg: Color::Rgb(75, 44, 48),
                diff_context_bg: Color::Rgb(5, 50, 61),
                code_theme: "Solarized (dark)",
            },
        }
    }

    pub fn border(self) -> Style {
        Style::default().fg(self.frame)
    }

    pub fn title(self) -> Style {
        Style::default().fg(self.accent)
    }

    pub fn selected(self) -> Style {
        Style::default().fg(self.highlight)
    }

    pub fn text(self) -> Style {
        Style::default().fg(self.text)
    }

    pub fn muted(self) -> Style {
        Style::default().fg(self.muted)
    }
}

/// Terminal color capability tier detected from `NO_COLOR`, `COLORTERM`, and `TERM`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    TrueColor,
    Ansi256,
    Ansi16,
    NoColor,
}

impl ColorDepth {
    pub fn detect() -> Self {
        Self::detect_from(
            std::env::var_os("NO_COLOR").is_some(),
            std::env::var("COLORTERM").ok().as_deref(),
            std::env::var("TERM").ok().as_deref(),
        )
    }

    pub fn detect_from(no_color: bool, colorterm: Option<&str>, term: Option<&str>) -> Self {
        if no_color {
            return Self::NoColor;
        }
        if let Some(ct) = colorterm {
            let low = ct.to_ascii_lowercase();
            if low.contains("truecolor") || low.contains("24bit") {
                return Self::TrueColor;
            }
        }
        if let Some(t) = term {
            let low = t.to_ascii_lowercase();
            if low.contains("256color")
                || low.contains("kitty")
                || low.contains("wezterm")
                || low.contains("ghostty")
            {
                return Self::Ansi256;
            }
            if low == "dumb" {
                return Self::NoColor;
            }
        }
        Self::Ansi16
    }

    /// Degrade an RGB color cleanly to the target terminal capability tier.
    pub fn adapt_color(self, color: Color) -> Color {
        match (self, color) {
            (Self::TrueColor, c) => c,
            (Self::NoColor, _) => Color::Reset,
            (Self::Ansi256, Color::Rgb(r, g, b)) => Color::Indexed(rgb_to_ansi256(r, g, b)),
            (Self::Ansi16, Color::Rgb(r, g, b)) => rgb_to_ansi16(r, g, b),
            (_, c) => c,
        }
    }
}

fn rgb_to_ansi256(r: u8, g: u8, b: u8) -> u8 {
    if r.abs_diff(g) < 8 && g.abs_diff(b) < 8 {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        let gray = (((r as u16).saturating_sub(8) * 24) / 247) as u8;
        return 232 + gray.min(23);
    }
    let ri = (r as u16 * 5 / 255) as u8;
    let gi = (g as u16 * 5 / 255) as u8;
    let bi = (b as u16 * 5 / 255) as u8;
    16 + 36 * ri + 6 * gi + bi
}

fn rgb_to_ansi16(r: u8, g: u8, b: u8) -> Color {
    let bright = r > 170 || g > 170 || b > 170;
    let r_on = r >= 110;
    let g_on = g >= 110;
    let b_on = b >= 110;
    match (r_on, g_on, b_on, bright) {
        (false, false, false, _) => Color::Black,
        (true, false, false, false) => Color::Red,
        (true, false, false, true) => Color::LightRed,
        (false, true, false, false) => Color::Green,
        (false, true, false, true) => Color::LightGreen,
        (true, true, false, false) => Color::Yellow,
        (true, true, false, true) => Color::LightYellow,
        (false, false, true, false) => Color::Blue,
        (false, false, true, true) => Color::LightBlue,
        (true, false, true, false) => Color::Magenta,
        (true, false, true, true) => Color::LightMagenta,
        (false, true, true, false) => Color::Cyan,
        (false, true, true, true) => Color::LightCyan,
        (true, true, true, false) => Color::Gray,
        (true, true, true, true) => Color::White,
    }
}

fn parse_hex_color(hex: &str) -> Option<Color> {
    let s = hex.trim().strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

#[derive(serde::Deserialize, Default)]
struct CustomThemeToml {
    surface: Option<String>,
    surface_alt: Option<String>,
    frame: Option<String>,
    accent: Option<String>,
    highlight: Option<String>,
    text: Option<String>,
    muted: Option<String>,
    success: Option<String>,
    success_bg: Option<String>,
    danger: Option<String>,
    danger_bg: Option<String>,
    diff_context_bg: Option<String>,
}

impl Palette {
    pub fn adapted_for(mut self, depth: ColorDepth) -> Self {
        self.surface = depth.adapt_color(self.surface);
        self.surface_alt = depth.adapt_color(self.surface_alt);
        self.frame = depth.adapt_color(self.frame);
        self.accent = depth.adapt_color(self.accent);
        self.highlight = depth.adapt_color(self.highlight);
        self.text = depth.adapt_color(self.text);
        self.muted = depth.adapt_color(self.muted);
        self.success = depth.adapt_color(self.success);
        self.success_bg = depth.adapt_color(self.success_bg);
        self.danger = depth.adapt_color(self.danger);
        self.danger_bg = depth.adapt_color(self.danger_bg);
        self.diff_context_bg = depth.adapt_color(self.diff_context_bg);
        self
    }

    pub fn from_toml_str(toml_src: &str, base: Self) -> Result<Self, toml::de::Error> {
        let parsed: CustomThemeToml = toml::from_str(toml_src)?;
        let mut p = base;
        if let Some(c) = parsed.surface.as_deref().and_then(parse_hex_color) {
            p.surface = c;
        }
        if let Some(c) = parsed.surface_alt.as_deref().and_then(parse_hex_color) {
            p.surface_alt = c;
        }
        if let Some(c) = parsed.frame.as_deref().and_then(parse_hex_color) {
            p.frame = c;
        }
        if let Some(c) = parsed.accent.as_deref().and_then(parse_hex_color) {
            p.accent = c;
        }
        if let Some(c) = parsed.highlight.as_deref().and_then(parse_hex_color) {
            p.highlight = c;
        }
        if let Some(c) = parsed.text.as_deref().and_then(parse_hex_color) {
            p.text = c;
        }
        if let Some(c) = parsed.muted.as_deref().and_then(parse_hex_color) {
            p.muted = c;
        }
        if let Some(c) = parsed.success.as_deref().and_then(parse_hex_color) {
            p.success = c;
        }
        if let Some(c) = parsed.success_bg.as_deref().and_then(parse_hex_color) {
            p.success_bg = c;
        }
        if let Some(c) = parsed.danger.as_deref().and_then(parse_hex_color) {
            p.danger = c;
        }
        if let Some(c) = parsed.danger_bg.as_deref().and_then(parse_hex_color) {
            p.danger_bg = c;
        }
        if let Some(c) = parsed.diff_context_bg.as_deref().and_then(parse_hex_color) {
            p.diff_context_bg = c;
        }
        Ok(p)
    }

    pub fn load_custom_theme(name: &str) -> Option<Self> {
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return None;
        }
        let dir = crate::cli::default_config_path()?.parent()?.join("themes");
        let body = std::fs::read_to_string(dir.join(format!("{name}.toml"))).ok()?;
        Self::from_toml_str(&body, Self::for_theme(ThemeName::Codex)).ok()
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::Palette;
    use crate::cli::ThemeName;

    #[test]
    fn terminal_theme_uses_terminal_default_surfaces() {
        let palette = Palette::for_theme(ThemeName::Terminal);

        assert_eq!(palette.surface, Color::Reset);
        assert_eq!(palette.surface_alt, Color::Reset);
        assert_eq!(palette.text, Color::Reset);
        assert_eq!(palette.diff_context_bg, Color::Reset);
        assert_eq!(palette.success_bg, Color::Reset);
        assert_eq!(palette.danger_bg, Color::Reset);
    }

    #[test]
    fn terminal_theme_muted_depends_on_detected_bg() {
        // muted/frame adapt to the detected background. Via the pure
        // `Palette::terminal(is_light)` both branches are reachable in a test
        // (the live probe can't be forced), so this actually exercises the
        // dependency instead of only hitting the dark default.
        let light = Palette::terminal(true);
        let dark = Palette::terminal(false);
        assert_ne!(light.muted, dark.muted);
        assert_ne!(light.frame, dark.frame);
    }

    #[test]
    fn terminal_light_palette() {
        let palette = Palette::terminal(true);
        assert_eq!(palette.muted, Color::DarkGray);
        assert_eq!(palette.frame, Color::DarkGray);
        assert_eq!(palette.code_theme, "base16-github.light");
    }

    #[test]
    fn terminal_dark_palette() {
        let palette = Palette::terminal(false);
        assert_eq!(palette.muted, Color::Gray);
        assert_eq!(palette.frame, Color::Gray);
        assert_eq!(palette.code_theme, "base16-eighties.dark");
    }

    #[test]
    fn terminal_theme_avoids_forced_green_highlights() {
        let palette = Palette::for_theme(ThemeName::Terminal);

        assert_ne!(palette.highlight, Color::Green);
        assert_ne!(palette.highlight, Color::LightGreen);
        assert_ne!(palette.success, Color::Green);
        assert_ne!(palette.success, Color::LightGreen);
    }

    #[test]
    fn color_depth_degrades_rgb_and_loads_custom_toml_theme() {
        assert_eq!(
            super::ColorDepth::detect_from(false, Some("truecolor"), Some("xterm-256color")),
            super::ColorDepth::TrueColor
        );
        assert_eq!(
            super::ColorDepth::detect_from(false, None, Some("xterm-256color")),
            super::ColorDepth::Ansi256
        );
        assert_eq!(
            super::ColorDepth::detect_from(true, Some("truecolor"), Some("xterm-256color")),
            super::ColorDepth::NoColor
        );
        let p256 = Palette::for_theme(ThemeName::Codex).adapted_for(super::ColorDepth::Ansi256);
        assert!(matches!(p256.accent, Color::Indexed(_)));
        let custom = Palette::from_toml_str(
            r##"accent = "#ff5500"
text = "#eeeeee""##,
            Palette::for_theme(ThemeName::Codex),
        )
        .expect("custom toml parses");
        assert_eq!(custom.accent, Color::Rgb(0xff, 0x55, 0x00));
        assert_eq!(custom.text, Color::Rgb(0xee, 0xee, 0xee));
    }
}
