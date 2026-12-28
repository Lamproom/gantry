//! Palette tokens and GTK4 CSS generation backed by `bar_anchor::palette`.

use crate::config::{BarForm, Config};
use crate::protocol::LampTone;
use bar_anchor::palette::{self, hex, rgba};
use std::path::{Path, PathBuf};

pub use bar_anchor::palette::ThemeId as PaletteId;

/// Pre-parsed `(r, g, b, a)` color in `0.0..=1.0`.
pub type Rgba = (f64, f64, f64, f64);

/// Parses `#rrggbb` or `rgba(r, g, b, a)` into normalized `(r, g, b, a)` without allocating.
pub fn parse_rgba(s: &str) -> Rgba {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix('#')
        && hex.len() == 6
        && hex.is_ascii()
    {
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(200) as f64 / 255.0;
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(200) as f64 / 255.0;
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(200) as f64 / 255.0;
        return (r, g, b, 1.0);
    }
    if let Some(inner) = t.strip_prefix("rgba(").and_then(|x| x.strip_suffix(')')) {
        let mut parts = inner.split(',');
        if let (Some(p0), Some(p1), Some(p2), Some(p3), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) {
            let r = p0.trim().parse::<f64>().unwrap_or(129.0) / 255.0;
            let g = p1.trim().parse::<f64>().unwrap_or(161.0) / 255.0;
            let b = p2.trim().parse::<f64>().unwrap_or(193.0) / 255.0;
            let a = p3.trim().parse::<f64>().unwrap_or(0.5);
            return (r, g, b, a);
        }
    }
    (0.53, 0.75, 0.82, 1.0)
}

/// Precomputed RGBA palette colors for allocation-free Cairo drawing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaletteRgba {
    pub id: PaletteId,
    pub pill_bg: Rgba,
    pub pill_border: Rgba,
    pub hover_bg: Rgba,
    pub panel_bg: Rgba,
    pub well_bg: Rgba,
    pub fg: Rgba,
    pub bright: Rgba,
    pub dim: Rgba,
    pub ink: Rgba,
    pub frost: Rgba,
    pub blue: Rgba,
    pub green: Rgba,
    pub yellow: Rgba,
    pub orange: Rgba,
    pub red: Rgba,
    pub purple: Rgba,
}

impl PaletteRgba {
    /// Builds RGBA tuples directly from `bar_anchor::palette::Palette` without formatting hex strings.
    pub fn for_id(id: PaletteId) -> Self {
        let p = palette::Palette::for_theme(id);
        let rgb = |c: (u8, u8, u8)| {
            (
                c.0 as f64 / 255.0,
                c.1 as f64 / 255.0,
                c.2 as f64 / 255.0,
                1.0,
            )
        };
        let rgba_t = |c: (u8, u8, u8), a: f64| {
            (
                c.0 as f64 / 255.0,
                c.1 as f64 / 255.0,
                c.2 as f64 / 255.0,
                a,
            )
        };
        Self {
            id,
            pill_bg: rgba_t(p.pill_bg, p.pill_alpha),
            pill_border: rgba_t(p.pill_border, p.pill_border_alpha),
            hover_bg: rgba_t(p.hover_bg, p.hover_alpha),
            panel_bg: rgba_t(p.panel, p.panel_alpha),
            well_bg: rgb(p.well),
            fg: rgb(p.fg),
            bright: rgb(p.bright),
            dim: rgb(p.dim),
            ink: rgb(p.ink),
            frost: rgb(p.frost),
            blue: rgb(p.blue),
            green: rgb(p.go),
            yellow: rgb(p.caution),
            orange: rgb(p.burn),
            red: rgb(p.stop),
            purple: rgb(p.violet),
        }
    }

    pub fn from_palette(p: &Palette) -> Self {
        Self {
            id: p.id,
            pill_bg: parse_rgba(&p.pill_bg),
            pill_border: parse_rgba(&p.pill_border),
            hover_bg: parse_rgba(&p.hover_bg),
            panel_bg: parse_rgba(&p.panel_bg),
            well_bg: parse_rgba(&p.well_bg),
            fg: parse_rgba(&p.fg),
            bright: parse_rgba(&p.bright),
            dim: parse_rgba(&p.dim),
            ink: parse_rgba(&p.ink),
            frost: parse_rgba(&p.frost),
            blue: parse_rgba(&p.blue),
            green: parse_rgba(&p.green),
            yellow: parse_rgba(&p.yellow),
            orange: parse_rgba(&p.orange),
            red: parse_rgba(&p.red),
            purple: parse_rgba(&p.purple),
        }
    }

    pub fn tone(&self, tone: LampTone) -> Rgba {
        match tone {
            LampTone::Dim => self.dim,
            LampTone::Frost => self.frost,
            LampTone::Blue => self.blue,
            LampTone::Green => self.green,
            LampTone::Yellow => self.yellow,
            LampTone::Orange => self.orange,
            LampTone::Red => self.red,
            LampTone::Purple => self.purple,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub id: PaletteId,
    pub pill_bg: String,
    pub pill_border: String,
    pub hover_bg: String,
    pub panel_bg: String,
    pub well_bg: String,
    pub fg: String,
    pub bright: String,
    pub dim: String,
    pub ink: String,
    pub frost: String,
    pub blue: String,
    pub green: String,
    pub yellow: String,
    pub orange: String,
    pub red: String,
    pub purple: String,
}

impl Palette {
    pub fn for_id(id: PaletteId) -> Self {
        let p = palette::Palette::for_theme(id);
        Self {
            id,
            pill_bg: rgba(p.pill_bg, p.pill_alpha),
            pill_border: rgba(p.pill_border, p.pill_border_alpha),
            hover_bg: rgba(p.hover_bg, p.hover_alpha),
            panel_bg: rgba(p.panel, p.panel_alpha),
            well_bg: hex(p.well),
            fg: hex(p.fg),
            bright: hex(p.bright),
            dim: hex(p.dim),
            ink: hex(p.ink),
            frost: hex(p.frost),
            blue: hex(p.blue),
            green: hex(p.go),
            yellow: hex(p.caution),
            orange: hex(p.burn),
            red: hex(p.stop),
            purple: hex(p.violet),
        }
    }

    /// Resolves `"daypress"` from Daypress's active theme, `"lamproom"`/`"auto"`
    /// from `bar_anchor::palette::active_theme()`, or a named preset (default Nord).
    pub fn resolve(theme_name: &str) -> Self {
        let key = theme_name.trim().to_ascii_lowercase();
        if key == "daypress" {
            let detected = detect_daypress_palette().unwrap_or(PaletteId::Nord);
            return Self::for_id(detected);
        }
        if key == "lamproom" || key == "auto" {
            return Self::for_id(palette::active_theme());
        }
        Self::for_id(PaletteId::parse(&key).unwrap_or(PaletteId::Nord))
    }

    /// Generates the GTK4 CSS stylesheet for Gantry's bar window, pills, lamps and tooltips.
    pub fn to_css(&self, cfg: &Config) -> String {
        let radius = match cfg.form {
            BarForm::Pills => 10,
            BarForm::Rail => 0,
            BarForm::Island => 18,
        };
        let window_bg = match cfg.form {
            BarForm::Rail => self.pill_bg.as_str(),
            BarForm::Pills | BarForm::Island => "transparent",
        };
        let pill_bg = match cfg.form {
            BarForm::Rail => "transparent",
            BarForm::Pills | BarForm::Island => self.pill_bg.as_str(),
        };
        let pill_border = match cfg.form {
            BarForm::Rail => "transparent",
            BarForm::Pills | BarForm::Island => self.pill_border.as_str(),
        };
        let pill_pad_x = match cfg.form {
            BarForm::Island => 8,
            BarForm::Pills | BarForm::Rail => 4,
        };
        let font = cfg.font.replace('"', "");
        let font_size = cfg.font_size.max(9);
        let pill_min_h = (cfg.height - 2).max(20);
        let slot_min_h = (cfg.height - 8).clamp(24, 32);
        let slot_min_w = slot_min_h + 2;
        let icon_size = (font_size + 3).max(16);
        format!(
            r#"
window.gantry-bar {{
  background: {window_bg};
  color: {fg};
  font-family: "{font}", "JetBrainsMono Nerd Font Propo", monospace;
  font-size: {font_size}px;
}}

.gantry-pill {{
  background: {pill_bg};
  border: 1px solid {pill_border};
  border-radius: {radius}px;
  min-height: {pill_min_h}px;
  padding: 0 {pill_pad_x}px;
}}

.gantry-mod {{
  background: transparent;
  border: none;
  border-radius: 7px;
  padding: 0 7px;
  margin: 2px 0;
  min-height: 0;
  min-width: 0;
  color: {fg};
  box-shadow: none;
}}

.gantry-mod:hover {{
  background: {hover_bg};
}}

.gantry-lamp-btn {{
  padding: 0;
  min-height: {slot_min_h}px;
  min-width: {slot_min_w}px;
}}

.gantry-lamp-row {{
  padding: 0 7px;
}}

.gantry-lamp-btn.gantry-lamp-icon .gantry-lamp-row {{
  padding: 0 5px;
}}

.gantry-lamp-capsule {{
  border-radius: 7px;
}}

.gantry-action-strip {{
  padding: 0 2px 0 3px;
}}

button.gantry-action-btn {{
  background: rgba(255, 255, 255, 0.06);
  border: 1px solid {pill_border};
  border-radius: 6px;
  padding: 0 5px;
  margin: 2px 0;
  min-height: 22px;
  min-width: 22px;
  color: {fg};
  box-shadow: none;
}}

button.gantry-action-btn:hover {{
  background: {hover_bg};
  color: {bright};
}}

button.gantry-action-btn.tone-red {{
  color: {red};
  border-color: {red};
}}

button.gantry-action-btn.tone-red:hover {{
  background: {red};
  color: {ink};
}}

.gantry-icon {{
  font-size: {icon_size}px;
}}

.gantry-art {{
  border-radius: 5px;
}}

.gantry-window {{
  color: {bright};
  padding: 0 7px;
}}

.tone-dim {{ color: {dim}; }}
.tone-frost {{ color: {frost}; }}
.tone-blue {{ color: {blue}; }}
.tone-green {{ color: {green}; }}
.tone-yellow {{ color: {yellow}; }}
.tone-orange {{ color: {orange}; }}
.tone-red {{ color: {red}; }}
.tone-purple {{ color: {purple}; }}
.tone-inverted {{ color: {ink}; }}

.gantry-quiet-handle {{
  color: {dim};
  padding: 0 5px;
  min-height: {slot_min_h}px;
  min-width: 20px;
}}

.gantry-tray-btn {{
  padding: 0 5px;
  min-height: {slot_min_h}px;
  min-width: {slot_min_w}px;
}}

tooltip {{
  background: {panel_bg};
  border: 1px solid {pill_border};
  border-radius: 10px;
  color: {fg};
}}

tooltip label {{
  color: {fg};
  padding: 3px 6px;
}}

popover.gantry-popover > contents {{
  background: {panel_bg};
  border: 1px solid {pill_border};
  border-radius: 10px;
  padding: 6px;
  color: {fg};
}}

button.gantry-menu-item {{
  background: transparent;
  border: none;
  border-radius: 6px;
  padding: 4px 10px;
  color: {fg};
  box-shadow: none;
}}

button.gantry-menu-item:hover {{
  background: {hover_bg};
  color: {bright};
}}

.gantry-peek-title {{
  font-weight: 600;
  color: {bright};
}}

.gantry-peek-body {{
  color: {fg};
  font-size: 12px;
}}

progressbar.gantry-peek-bar trough {{
  min-height: 5px;
  border-radius: 3px;
  background: {well_bg};
}}

progressbar.gantry-peek-bar progress {{
  min-height: 5px;
  border-radius: 3px;
  background: {frost};
}}

.gantry-key-chip {{
  font-size: 11px;
  color: {dim};
  background: {well_bg};
  border: 1px solid {pill_border};
  border-radius: 4px;
  padding: 1px 5px;
}}

.gantry-editing .gantry-pill {{
  border: 1px dashed {frost};
}}

.gantry-edit-badge {{
  color: {frost};
  font-weight: 600;
  padding: 0 6px;
}}

.gantry-json-well {{
  background: {well_bg};
  color: {fg};
  border: 1px solid {pill_border};
  border-radius: 6px;
  padding: 6px;
  font-size: 11px;
}}
"#,
            window_bg = window_bg,
            fg = self.fg,
            font = font,
            font_size = font_size,
            pill_min_h = pill_min_h,
            pill_pad_x = pill_pad_x,
            slot_min_h = slot_min_h,
            slot_min_w = slot_min_w,
            icon_size = icon_size,
            pill_bg = pill_bg,
            pill_border = pill_border,
            radius = radius,
            hover_bg = self.hover_bg,
            bright = self.bright,
            red = self.red,
            well_bg = self.well_bg,
            dim = self.dim,
            ink = self.ink,
            frost = self.frost,
            blue = self.blue,
            green = self.green,
            yellow = self.yellow,
            orange = self.orange,
            purple = self.purple,
            panel_bg = self.panel_bg,
        )
    }
}

/// Checks Daypress state/config files for its currently selected palette.
pub fn detect_daypress_palette() -> Option<PaletteId> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let state_base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/state"));
    let cfg_base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    detect_daypress_palette_in(&state_base, &cfg_base)
}

/// Reads Daypress's active theme from `state_base/daypress/state.json`
/// (`theme_override`, or legacy `palette`), falling back to
/// `cfg_base/daypress/config.toml` (`theme`, or legacy `palette`).
pub fn detect_daypress_palette_in(state_base: &Path, cfg_base: &Path) -> Option<PaletteId> {
    #[derive(serde::Deserialize)]
    struct StateFile {
        theme_override: Option<serde_json::Value>,
        palette: Option<serde_json::Value>,
    }
    #[derive(serde::Deserialize)]
    struct CfgFile {
        theme: Option<toml::Value>,
        palette: Option<toml::Value>,
    }
    let state_path = state_base.join("daypress/state.json");
    if let Ok(raw) = std::fs::read_to_string(&state_path)
        && let Ok(v) = serde_json::from_str::<StateFile>(&raw)
    {
        for p in [
            v.theme_override.as_ref().and_then(|x| x.as_str()),
            v.palette.as_ref().and_then(|x| x.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(id) = PaletteId::parse(p) {
                return Some(id);
            }
        }
    }
    let cfg_path = cfg_base.join("daypress/config.toml");
    if let Ok(raw) = std::fs::read_to_string(&cfg_path)
        && let Ok(v) = toml::from_str::<CfgFile>(&raw)
    {
        for p in [
            v.theme.as_ref().and_then(|x| x.as_str()),
            v.palette.as_ref().and_then(|x| x.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(id) = PaletteId::parse(p) {
                return Some(id);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_four_palette_names() {
        assert_eq!(PaletteId::parse("nord"), Some(PaletteId::Nord));
        assert_eq!(PaletteId::parse("gruvbox"), Some(PaletteId::Gruvbox));
        assert_eq!(
            PaletteId::parse("catppuccin-mocha"),
            Some(PaletteId::Catppuccin)
        );
        assert_eq!(PaletteId::parse("warm-paper"), Some(PaletteId::Paper));
        assert_eq!(PaletteId::parse("unknown"), None);
    }

    #[test]
    fn css_reflects_form_and_palette() {
        let mut cfg = Config {
            form: BarForm::Rail,
            ..Default::default()
        };
        let css = Palette::for_id(PaletteId::Gruvbox).to_css(&cfg);
        assert!(css.contains("border-radius: 0px"));
        assert!(css.contains("#fabd2f"));
        assert!(css.contains(".gantry-lamp-btn"));
        assert!(css.contains(".gantry-lamp-icon"));
        assert!(css.contains(".gantry-action-btn"));
        assert!(css.contains(".gantry-lamp-capsule"));
        assert!(css.contains(".gantry-tray-btn"));
        assert!(css.contains(".tone-inverted"));
        cfg.form = BarForm::Island;
        let css2 = Palette::for_id(PaletteId::Paper).to_css(&cfg);
        assert!(css2.contains("border-radius: 18px"));
        assert!(css2.contains("padding: 0 8px"));
        assert!(css2.contains("#235b6e"));
        assert!(css2.contains("#faf7f0"));
    }

    #[test]
    fn resolve_falls_back_to_nord_on_unknown() {
        assert_eq!(Palette::resolve("does-not-exist").id, PaletteId::Nord);
        assert_eq!(Palette::resolve("catppuccin").id, PaletteId::Catppuccin);
    }

    #[test]
    fn detects_daypress_theme_override_and_config_theme() {
        let dir = std::env::temp_dir().join(format!("gantry-dp-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state_dir = dir.join("state/daypress");
        let cfg_dir = dir.join("cfg/daypress");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();

        std::fs::write(cfg_dir.join("config.toml"), "theme = \"gruvbox\"\n").unwrap();
        std::fs::write(state_dir.join("state.json"), r#"{"theme_override": null}"#).unwrap();
        assert_eq!(
            detect_daypress_palette_in(&dir.join("state"), &dir.join("cfg")),
            Some(PaletteId::Gruvbox)
        );

        std::fs::write(
            state_dir.join("state.json"),
            r#"{"theme_override": "warm-paper"}"#,
        )
        .unwrap();
        assert_eq!(
            detect_daypress_palette_in(&dir.join("state"), &dir.join("cfg")),
            Some(PaletteId::Paper)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
