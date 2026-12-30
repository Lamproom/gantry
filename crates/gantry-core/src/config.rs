//! TOML configuration model for Gantry (`~/.config/gantry/gantry.toml`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum BarPosition {
    Top,
    #[default]
    Bottom,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum BarForm {
    #[default]
    Pills,
    Rail,
    Island,
}

impl BarForm {
    /// Corner radius of the pills in pixels.
    pub fn pill_radius(self) -> i32 {
        match self {
            Self::Pills => 10,
            Self::Rail => 0,
            Self::Island => 18,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceStyle {
    #[default]
    Tape,
    Rail,
    Shapes,
    Blueprint,
    Heat,
    Text,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LampStyle {
    #[default]
    Instruments,
    Waybar,
    Fresnel,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LayoutConfig {
    pub left: Vec<String>,
    pub center: Vec<String>,
    pub right: Vec<String>,
    /// Named pill groups (`group:<name>` in `left`/`center`/`right`).
    pub groups: BTreeMap<String, Vec<String>>,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        let mut groups = BTreeMap::new();
        groups.insert(
            "lamps".into(),
            vec![
                "roundhouse".into(),
                "switchyard".into(),
                "waybill".into(),
                "broker".into(),
                "tablet".into(),
                "logbook".into(),
                "tender".into(),
            ],
        );
        groups.insert("audio".into(), vec!["points".into(), "coupler".into()]);
        groups.insert(
            "desk".into(),
            vec![
                "telegraph".into(),
                "lineside".into(),
                "layover".into(),
                "daypress".into(),
                "depot".into(),
                "concourse".into(),
                "freight".into(),
                "power".into(),
            ],
        );
        Self {
            left: vec!["launcher".into(), "workspaces".into(), "window".into()],
            center: vec![],
            right: vec![
                "tannoy".into(),
                "group:lamps".into(),
                "group:audio".into(),
                "coupler-drives".into(),
                "group:desk".into(),
                "timetable".into(),
                "tray".into(),
            ],
            groups,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkspacesConfig {
    pub style: WorkspaceStyle,
    pub ignore_workspaces: Vec<String>,
    pub show_window_icons: bool,
}

impl Default for WorkspacesConfig {
    fn default() -> Self {
        Self {
            style: WorkspaceStyle::Tape,
            ignore_workspaces: vec!["^1[1-9]$".into(), "^[2-9][0-9]+$".into()],
            show_window_icons: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LampsConfig {
    pub style: LampStyle,
    /// Restart backoff cap in seconds when a lamp command exits unexpectedly.
    pub restart_interval_secs: u64,
    /// Show numeric readouts and counts beside lamps by default.
    pub show_values: bool,
}

impl Default for LampsConfig {
    fn default() -> Self {
        Self {
            style: LampStyle::Instruments,
            restart_interval_secs: 5,
            show_values: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LampConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exec: String,
    pub icon: Option<String>,
    pub on_click: Option<String>,
    pub on_click_right: Option<String>,
    pub on_click_middle: Option<String>,
    pub on_scroll_up: Option<String>,
    pub on_scroll_down: Option<String>,
    pub max_length: Option<usize>,
    /// When set, the lamp waits inside the named quiet drawer while quiet.
    pub quiet_in: Option<String>,
    /// Classes considered quiet (matching `lamp.sh`: only quiet when text has no alnum).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quiet_classes: Vec<String>,
    /// Fixed tooltip override when a button has no `exec` stream.
    pub tooltip: Option<String>,
    /// Override `[lamps].show_values` for this lamp when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_value: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OverflowConfig {
    /// Order in which flexible modules yield width on narrow monitors.
    pub shrink: Vec<String>,
}

impl Default for OverflowConfig {
    fn default() -> Self {
        Self {
            shrink: vec![
                "window".into(),
                "tannoy.text".into(),
                "timetable.event".into(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TrayConfig {
    pub xdg_activation: bool,
    pub steam_friends: bool,
    pub focus_map: BTreeMap<String, i64>,
}

impl Default for TrayConfig {
    fn default() -> Self {
        let mut focus_map = BTreeMap::new();
        focus_map.insert("slack".into(), 2);
        focus_map.insert("discord".into(), 3);
        Self {
            xdg_activation: true,
            steam_friends: true,
            focus_map,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct MonitorOverride {
    pub hide: Vec<String>,
    pub show_tray: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// `"auto"` discovers installed Lamproom binaries in `$PATH`.
    pub suite: String,
    /// `"daypress"` or `"nord" | "gruvbox" | "catppuccin" | "paper"`.
    pub theme: String,
    pub position: BarPosition,
    pub form: BarForm,
    pub height: i32,
    /// Margins in pixels: `[top, right, bottom, left]`.
    pub margins: [i32; 4],
    pub spacing: i32,
    pub font: String,
    pub font_size: i32,
    pub layout: LayoutConfig,
    pub workspaces: WorkspacesConfig,
    pub lamps: LampsConfig,
    #[serde(default)]
    pub lamp: BTreeMap<String, LampConfig>,
    pub overflow: OverflowConfig,
    pub tray: TrayConfig,
    #[serde(default)]
    pub monitors: BTreeMap<String, MonitorOverride>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            suite: "auto".into(),
            theme: "lamproom".into(),
            position: BarPosition::Bottom,
            form: BarForm::Pills,
            height: 38,
            margins: [0, 6, 6, 6],
            spacing: 6,
            font: "PragmataPro Liga".into(),
            font_size: 15,
            layout: LayoutConfig::default(),
            workspaces: WorkspacesConfig::default(),
            lamps: LampsConfig::default(),
            lamp: BTreeMap::new(),
            overflow: OverflowConfig::default(),
            tray: TrayConfig::default(),
            monitors: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Resolves `$GANTRY_CONFIG_DIR/gantry.toml` or `~/.config/gantry/gantry.toml`.
    pub fn default_path() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("GANTRY_CONFIG_DIR").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(dir).join("gantry.toml"));
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(xdg).join("gantry").join("gantry.toml"));
        }
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".config/gantry/gantry.toml"))
    }

    /// Loads config from `path`, returning `Config::default()` if the file does not exist.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))
    }

    /// Loads from the default config path or returns defaults when unset/missing.
    pub fn load_or_default() -> Result<(Self, Option<PathBuf>)> {
        let path = Self::default_path();
        let cfg = match &path {
            Some(p) => Self::load_from_path(p)?,
            None => Self::default(),
        };
        Ok((cfg, path))
    }

    /// Serializes this config as readable TOML.
    pub fn to_toml_pretty(&self) -> Result<String> {
        toml::to_string_pretty(self).context("failed to serialize gantry.toml")
    }

    /// Returns whether `module_id` should be hidden on `monitor_name`.
    pub fn is_hidden_on(&self, monitor_name: &str, module_id: &str) -> bool {
        self.monitors
            .get(monitor_name)
            .is_some_and(|o| o.hide.iter().any(|h| h == module_id))
    }

    /// Returns the edge inset for `bar_anchor::Anchor`: margin touching screen edge.
    pub fn edge_margin(&self) -> f64 {
        match self.position {
            BarPosition::Top => self.margins[0] as f64,
            BarPosition::Bottom => self.margins[2] as f64,
        }
    }

    /// Expands a layout entry into either a direct module id or a pill group's members.
    pub fn resolve_group(&self, entry: &str) -> Option<&[String]> {
        let name = entry.strip_prefix("group:")?;
        self.layout.groups.get(name).map(Vec::as_slice)
    }

    /// Resolves whether numeric readouts and counts are shown for `lcfg`.
    pub fn lamp_show_value(&self, lcfg: &LampConfig) -> bool {
        lcfg.show_value.unwrap_or(self.lamps.show_values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_toml() {
        let cfg = Config::default();
        let raw = cfg.to_toml_pretty().unwrap();
        let back: Config = toml::from_str(&raw).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn partial_toml_uses_defaults() {
        let raw = r#"
theme = "gruvbox"
form = "rail"
height = 28
[lamp.roundhouse]
exec = "rh bar"
on_click = "rh toggle"
"#;
        let cfg: Config = toml::from_str(raw).unwrap();
        assert_eq!(cfg.theme, "gruvbox");
        assert_eq!(cfg.form, BarForm::Rail);
        assert_eq!(cfg.height, 28);
        assert_eq!(cfg.position, BarPosition::Bottom);
        assert_eq!(cfg.lamp["roundhouse"].exec, "rh bar");
        assert_eq!(cfg.workspaces.style, WorkspaceStyle::Tape);
    }

    #[test]
    fn monitor_overrides_and_groups() {
        let mut cfg = Config::default();
        cfg.monitors.insert(
            "DP-3".into(),
            MonitorOverride {
                hide: vec!["tray".into()],
                show_tray: Some(false),
            },
        );
        assert!(cfg.is_hidden_on("DP-3", "tray"));
        assert!(!cfg.is_hidden_on("DP-2", "tray"));
        assert!(cfg.resolve_group("group:lamps").unwrap().len() >= 5);
        assert!(cfg.resolve_group("timetable").is_none());
    }

    #[test]
    fn show_values_defaults_and_overrides() {
        let cfg = Config::default();
        assert!(cfg.lamps.show_values);
        assert!(cfg.lamp_show_value(&LampConfig::default()));

        let raw = r#"
[lamps]
show_values = false

[lamp.telegraph]
show_value = true
"#;
        let parsed: Config = toml::from_str(raw).unwrap();
        assert!(!parsed.lamps.show_values);
        assert!(parsed.lamp_show_value(&parsed.lamp["telegraph"]));
        assert!(!parsed.lamp_show_value(&LampConfig::default()));

        let serialized = parsed.to_toml_pretty().unwrap();
        assert!(serialized.contains("[lamp.telegraph]"));
        assert!(!serialized.contains("exec ="));
        let back: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(back, parsed);
    }
}
