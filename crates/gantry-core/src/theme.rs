//! Palette tokens and GTK4 CSS generation aligned with `Lamproom/brand` and Daypress.

use crate::config::{BarForm, Config};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PaletteId {
    #[default]
    Nord,
    Gruvbox,
    Catppuccin,
    Paper,
}

impl PaletteId {
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "nord" => Some(Self::Nord),
            "gruvbox" => Some(Self::Gruvbox),
            "catppuccin" | "catppuccin-mocha" | "mocha" => Some(Self::Catppuccin),
            "paper" | "warm-paper" | "warmpaper" => Some(Self::Paper),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nord => "nord",
            Self::Gruvbox => "gruvbox",
            Self::Catppuccin => "catppuccin",
            Self::Paper => "paper",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    pub id: PaletteId,
    pub pill_bg: &'static str,
    pub pill_border: &'static str,
    pub hover_bg: &'static str,
    pub panel_bg: &'static str,
    pub well_bg: &'static str,
    pub fg: &'static str,
    pub bright: &'static str,
    pub dim: &'static str,
    pub frost: &'static str,
    pub blue: &'static str,
    pub green: &'static str,
    pub yellow: &'static str,
    pub orange: &'static str,
    pub red: &'static str,
    pub purple: &'static str,
}

impl Palette {
    pub fn for_id(id: PaletteId) -> Self {
        match id {
            PaletteId::Nord => Self {
                id,
                pill_bg: "rgba(40, 42, 46, 0.88)",
                pill_border: "rgba(76, 86, 106, 0.58)",
                hover_bg: "rgba(129, 161, 193, 0.18)",
                panel_bg: "rgba(30, 32, 36, 0.96)",
                well_bg: "#15171a",
                fg: "#c5c8c6",
                bright: "#eceeed",
                dim: "#616e88",
                frost: "#88c0d0",
                blue: "#81a1c1",
                green: "#a3be8c",
                yellow: "#ebcb8b",
                orange: "#d08770",
                red: "#ea858e",
                purple: "#b48ead",
            },
            PaletteId::Gruvbox => Self {
                id,
                pill_bg: "rgba(40, 40, 40, 0.90)",
                pill_border: "rgba(124, 111, 100, 0.55)",
                hover_bg: "rgba(131, 165, 152, 0.18)",
                panel_bg: "rgba(34, 32, 31, 0.97)",
                well_bg: "#1d2021",
                fg: "#d5c4a1",
                bright: "#ebdbb2",
                dim: "#928374",
                frost: "#83a598",
                blue: "#458588",
                green: "#b8bb26",
                yellow: "#fabd2f",
                orange: "#fe8019",
                red: "#fb4934",
                purple: "#d3869b",
            },
            PaletteId::Catppuccin => Self {
                id,
                pill_bg: "rgba(30, 30, 46, 0.88)",
                pill_border: "rgba(108, 112, 134, 0.55)",
                hover_bg: "rgba(137, 180, 250, 0.18)",
                panel_bg: "rgba(24, 24, 37, 0.96)",
                well_bg: "#11111b",
                fg: "#cdd6f4",
                bright: "#f5f7ff",
                dim: "#7f849c",
                frost: "#89dceb",
                blue: "#89b4fa",
                green: "#a6e3a1",
                yellow: "#f9e2af",
                orange: "#fab387",
                red: "#f38ba8",
                purple: "#cba6f7",
            },
            PaletteId::Paper => Self {
                id,
                pill_bg: "rgba(246, 242, 233, 0.94)",
                pill_border: "rgba(120, 108, 92, 0.42)",
                hover_bg: "rgba(79, 115, 158, 0.15)",
                panel_bg: "rgba(249, 246, 240, 0.98)",
                well_bg: "#e6dfd1",
                fg: "#3b3730",
                bright: "#1f1c17",
                dim: "#665f54",
                frost: "#2c6478",
                blue: "#3f628c",
                green: "#456a2c",
                yellow: "#8a5d10",
                orange: "#a84b20",
                red: "#a12f3d",
                purple: "#6f4273",
            },
        }
    }

    /// Resolves `"daypress"` by reading Daypress's active palette if available,
    /// otherwise parses the named palette (falling back to Nord).
    pub fn resolve(theme_name: &str) -> Self {
        if theme_name.trim().eq_ignore_ascii_case("daypress") {
            let detected = detect_daypress_palette().unwrap_or(PaletteId::Nord);
            return Self::for_id(detected);
        }
        Self::for_id(PaletteId::parse(theme_name).unwrap_or(PaletteId::Nord))
    }

    /// Generates the GTK4 CSS stylesheet for Gantry's bar window, pills, lamps and tooltips.
    pub fn to_css(&self, cfg: &Config) -> String {
        let radius = match cfg.form {
            BarForm::Pills => 10,
            BarForm::Rail => 0,
            BarForm::Island => 18,
        };
        let window_bg = match cfg.form {
            BarForm::Rail => self.pill_bg,
            BarForm::Pills | BarForm::Island => "transparent",
        };
        let pill_bg = match cfg.form {
            BarForm::Rail => "transparent",
            BarForm::Pills | BarForm::Island => self.pill_bg,
        };
        let pill_border = match cfg.form {
            BarForm::Rail => "transparent",
            BarForm::Pills | BarForm::Island => self.pill_border,
        };
        let font = cfg.font.replace('"', "");
        let font_size = cfg.font_size.max(9);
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
  padding: 0 5px;
}}

.gantry-mod {{
  background: transparent;
  border: none;
  border-radius: 7px;
  padding: 0 6px;
  margin: 3px 0;
  min-height: 0;
  min-width: 0;
  color: {fg};
  box-shadow: none;
}}

.gantry-mod:hover {{
  background: {hover_bg};
}}

.gantry-ws {{
  background: transparent;
  border: none;
  border-radius: 7px;
  padding: 0 7px;
  margin: 3px 1px;
  min-height: 0;
  min-width: 0;
  color: {fg};
  box-shadow: none;
}}

.gantry-ws:hover {{
  background: {hover_bg};
}}

.gantry-ws.active {{
  background: {hover_bg};
  color: {bright};
  font-weight: 600;
}}

.gantry-ws.urgent {{
  background: {red};
  color: {well_bg};
  font-weight: 600;
}}

.gantry-window {{
  color: {bright};
  padding: 0 8px;
}}

.tone-dim {{ color: {dim}; }}
.tone-frost {{ color: {frost}; }}
.tone-blue {{ color: {blue}; }}
.tone-green {{ color: {green}; }}
.tone-yellow {{ color: {yellow}; }}
.tone-orange {{ color: {orange}; }}
.tone-red {{ color: {red}; }}
.tone-purple {{ color: {purple}; }}

.gantry-quiet-handle {{
  color: {dim};
  padding: 0 5px;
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
            pill_bg = pill_bg,
            pill_border = pill_border,
            radius = radius,
            hover_bg = self.hover_bg,
            bright = self.bright,
            red = self.red,
            well_bg = self.well_bg,
            dim = self.dim,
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
    for path in [
        state_base.join("daypress/state.json"),
        cfg_base.join("daypress/config.toml"),
    ] {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
                && let Some(p) = v.get("palette").and_then(|x| x.as_str())
                && let Some(id) = PaletteId::parse(p)
            {
                return Some(id);
            }
            if let Ok(v) = toml::from_str::<toml::Value>(&raw)
                && let Some(p) = v.get("palette").and_then(|x| x.as_str())
                && let Some(id) = PaletteId::parse(p)
            {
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
        cfg.form = BarForm::Island;
        let css2 = Palette::for_id(PaletteId::Paper).to_css(&cfg);
        assert!(css2.contains("border-radius: 18px"));
        assert!(css2.contains("#2c6478"));
    }

    #[test]
    fn resolve_falls_back_to_nord_on_unknown() {
        assert_eq!(Palette::resolve("does-not-exist").id, PaletteId::Nord);
        assert_eq!(Palette::resolve("catppuccin").id, PaletteId::Catppuccin);
    }
}
