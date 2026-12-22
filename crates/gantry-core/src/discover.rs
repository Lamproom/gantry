//! Lamproom suite catalog and `$PATH` auto-discovery (`suite = "auto"`).

use crate::config::{Config, LampConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One known Lamproom app that emits a Waybar JSON `bar` stream.
#[derive(Debug, Clone, Copy)]
pub struct LamproomSpec {
    pub id: &'static str,
    pub binary: &'static str,
    pub group: &'static str,
    pub fallback_icon: &'static str,
    pub on_click: &'static str,
    pub on_click_right: Option<&'static str>,
    pub on_click_middle: Option<&'static str>,
    pub on_scroll_up: Option<&'static str>,
    pub on_scroll_down: Option<&'static str>,
    pub max_length: usize,
    pub quiet_in: Option<&'static str>,
    pub quiet_classes: &'static [&'static str],
}

pub const LAMPROOM_CATALOG: &[LamproomSpec] = &[
    LamproomSpec {
        id: "tannoy",
        binary: "tannoy",
        group: "media",
        fallback_icon: "♪",
        on_click: "tannoy toggle",
        on_click_right: Some("tannoy next"),
        on_click_middle: Some("tannoy play-pause"),
        on_scroll_up: Some("tannoy seek +5"),
        on_scroll_down: Some("tannoy seek -5"),
        max_length: 48,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "roundhouse",
        binary: "rh",
        group: "lamps",
        fallback_icon: "●",
        on_click: "rh toggle",
        on_click_right: Some("rh toggle --tab storage"),
        on_click_middle: None,
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "switchyard",
        binary: "yard",
        group: "lamps",
        fallback_icon: "◆",
        on_click: "yard toggle",
        on_click_right: Some("yard ack"),
        on_click_middle: None,
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "waybill",
        binary: "waybill",
        group: "lamps",
        fallback_icon: "▤",
        on_click: "waybill toggle",
        on_click_right: Some("waybill-board"),
        on_click_middle: None,
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "broker",
        binary: "broker",
        group: "lamps",
        fallback_icon: "◈",
        on_click: "broker board",
        on_click_right: Some("broker board --tab asks"),
        on_click_middle: Some("broker revoke --all"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "tablet",
        binary: "tablet",
        group: "lamps",
        fallback_icon: "◇",
        on_click: "tablet toggle",
        on_click_right: Some("tablet toggle --tab checks"),
        on_click_middle: Some("tablet check"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "logbook",
        binary: "logbook",
        group: "lamps",
        fallback_icon: "◉",
        on_click: "logbook toggle",
        on_click_right: Some("logbook stop"),
        on_click_middle: Some("logbook dictate"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "tender",
        binary: "tender",
        group: "lamps",
        fallback_icon: "✦",
        on_click: "tender toggle",
        on_click_right: Some("tender open-billing"),
        on_click_middle: Some("tender lock-toggle"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "points",
        binary: "points",
        group: "audio",
        fallback_icon: "◁",
        on_click: "points toggle",
        on_click_right: Some("points toggle --view devices"),
        on_click_middle: Some("points mute --quiet"),
        on_scroll_up: Some("points vol +2 --quiet"),
        on_scroll_down: Some("points vol -2 --quiet"),
        max_length: 32,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "coupler",
        binary: "coupler",
        group: "audio",
        fallback_icon: "▫",
        on_click: "coupler toggle",
        on_click_right: Some("coupler light toggle"),
        on_click_middle: None,
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "telegraph",
        binary: "telegraph",
        group: "desk",
        fallback_icon: "◔",
        on_click: "telegraph toggle",
        on_click_right: Some("telegraph dnd toggle"),
        on_click_middle: Some("telegraph clear"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "lineside",
        binary: "lineside",
        group: "desk",
        fallback_icon: "▣",
        on_click: "lineside toggle",
        on_click_right: Some("lineside region"),
        on_click_middle: None,
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 16,
        quiet_in: None,
        quiet_classes: &[],
    },
    LamproomSpec {
        id: "layover",
        binary: "layover",
        group: "desk",
        fallback_icon: "☾",
        on_click: "layover toggle",
        on_click_right: Some("layover hold 1h"),
        on_click_middle: Some("layover now"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: Some("desk"),
        quiet_classes: &["armed", "dark"],
    },
    LamproomSpec {
        id: "daypress",
        binary: "daypress",
        group: "desk",
        fallback_icon: "❧",
        on_click: "daypress toggle",
        on_click_right: Some("daypress next"),
        on_click_middle: Some("daypress pin"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 28,
        quiet_in: Some("desk"),
        quiet_classes: &["armed"],
    },
    LamproomSpec {
        id: "concourse",
        binary: "concourse",
        group: "desk",
        fallback_icon: "▤",
        on_click: "concourse toggle clip",
        on_click_right: Some("concourse clip toggle"),
        on_click_middle: None,
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 16,
        quiet_in: Some("desk"),
        quiet_classes: &["recording", "off"],
    },
    LamproomSpec {
        id: "timetable",
        binary: "timetable",
        group: "clock",
        fallback_icon: "◷",
        on_click: "timetable toggle",
        on_click_right: Some("timetable toggle --month"),
        on_click_middle: Some("timetable join"),
        on_scroll_up: None,
        on_scroll_down: None,
        max_length: 64,
        quiet_in: None,
        quiet_classes: &[],
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredApp {
    pub spec: &'static str,
    pub binary: &'static str,
    pub path: PathBuf,
    pub group: &'static str,
}

pub fn find_spec(id: &str) -> Option<&'static LamproomSpec> {
    LAMPROOM_CATALOG.iter().find(|s| s.id == id)
}

/// Scans `dirs` for executables matching the Lamproom catalog.
pub fn discover_in_paths(dirs: &[PathBuf]) -> Vec<DiscoveredApp> {
    let mut found = Vec::new();
    for spec in LAMPROOM_CATALOG {
        if let Some(path) = find_executable(dirs, spec.binary) {
            found.push(DiscoveredApp {
                spec: spec.id,
                binary: spec.binary,
                path,
                group: spec.group,
            });
        }
    }
    found
}

/// Scans the current process `$PATH` (plus `~/.local/bin` and `/usr/bin`).
pub fn discover_system_path() -> Vec<DiscoveredApp> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let local = PathBuf::from(home).join(".local/bin");
        if !dirs.contains(&local) {
            dirs.push(local);
        }
    }
    let usr_bin = PathBuf::from("/usr/bin");
    if !dirs.contains(&usr_bin) {
        dirs.push(usr_bin);
    }
    discover_in_paths(&dirs)
}

fn find_executable(dirs: &[PathBuf], bin: &str) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Builds a `LampConfig` map for every discovered app (plus built-in launcher/power buttons
/// if `concourse` is installed).
pub fn lamps_from_discovered(found: &[DiscoveredApp]) -> BTreeMap<String, LampConfig> {
    let mut map = BTreeMap::new();
    let has_concourse = found.iter().any(|f| f.spec == "concourse");
    if has_concourse {
        map.insert(
            "launcher".into(),
            LampConfig {
                icon: Some("\u{f002}".into()),
                on_click: Some("concourse toggle".into()),
                tooltip: Some("Apps, tasks, files, windows (Super+D)".into()),
                ..Default::default()
            },
        );
        map.insert(
            "power".into(),
            LampConfig {
                icon: Some("\u{f011}".into()),
                on_click: Some("concourse toggle power".into()),
                tooltip: Some("Power menu".into()),
                quiet_in: Some("desk".into()),
                ..Default::default()
            },
        );
    }
    for app in found {
        if let Some(spec) = find_spec(app.spec) {
            let exec_bin = app.path.to_string_lossy();
            map.insert(
                spec.id.into(),
                LampConfig {
                    exec: format!("{exec_bin} bar"),
                    icon: Some(spec.fallback_icon.into()),
                    on_click: Some(spec.on_click.into()),
                    on_click_right: spec.on_click_right.map(str::to_owned),
                    on_click_middle: spec.on_click_middle.map(str::to_owned),
                    on_scroll_up: spec.on_scroll_up.map(str::to_owned),
                    on_scroll_down: spec.on_scroll_down.map(str::to_owned),
                    max_length: Some(spec.max_length),
                    quiet_in: spec.quiet_in.map(str::to_owned),
                    quiet_classes: spec.quiet_classes.iter().map(|s| (*s).to_owned()).collect(),
                    tooltip: None,
                },
            );
        }
    }
    map
}

/// Resolves effective lamp configs: explicit `[lamp.<id>]` overrides discovered defaults
/// when `cfg.suite == "auto"`.
pub fn effective_lamps(cfg: &Config) -> BTreeMap<String, LampConfig> {
    let mut map = if cfg.suite.eq_ignore_ascii_case("auto") {
        lamps_from_discovered(&discover_system_path())
    } else {
        BTreeMap::new()
    };
    for (id, custom) in &cfg.lamp {
        map.insert(id.clone(), custom.clone());
    }
    map
}

/// Generates a clean `gantry.toml` for `gantry init`.
pub fn config_from_discovered(found: &[DiscoveredApp]) -> Config {
    let mut cfg = Config::default();
    let has = |id: &str| found.iter().any(|f| f.spec == id);
    cfg.layout.groups.insert(
        "lamps".into(),
        [
            "roundhouse",
            "switchyard",
            "waybill",
            "broker",
            "tablet",
            "logbook",
            "tender",
        ]
        .into_iter()
        .filter(|id| has(id))
        .map(str::to_owned)
        .collect(),
    );
    cfg.layout.groups.insert(
        "audio".into(),
        ["points", "coupler"]
            .into_iter()
            .filter(|id| has(id))
            .map(str::to_owned)
            .collect(),
    );
    let mut desk: Vec<String> = ["telegraph", "lineside", "layover", "daypress", "concourse"]
        .into_iter()
        .filter(|id| has(id))
        .map(str::to_owned)
        .collect();
    if has("concourse") {
        desk.push("power".into());
    }
    cfg.layout.groups.insert("desk".into(), desk);

    let mut left = Vec::new();
    if has("concourse") {
        left.push("launcher".into());
    }
    left.push("workspaces".into());
    left.push("window".into());
    cfg.layout.left = left;

    let mut right = Vec::new();
    if has("tannoy") {
        right.push("tannoy".into());
    }
    for grp in ["lamps", "audio", "desk"] {
        if cfg.layout.groups.get(grp).is_some_and(|v| !v.is_empty()) {
            right.push(format!("group:{grp}"));
        }
    }
    if has("timetable") {
        right.push("timetable".into());
    }
    right.push("tray".into());
    cfg.layout.right = right;
    cfg.lamp = lamps_from_discovered(found);
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn discovers_executables_in_temp_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("gantry-disc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["rh", "yard", "concourse", "timetable"] {
            let p = dir.join(name);
            std::fs::write(&p, "#!/bin/sh\n").unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
        // Non-executable file is ignored.
        std::fs::write(dir.join("tannoy"), "not exec").unwrap();

        let found = discover_in_paths(std::slice::from_ref(&dir));
        let ids: Vec<_> = found.iter().map(|a| a.spec).collect();
        assert_eq!(
            ids,
            vec!["roundhouse", "switchyard", "concourse", "timetable"]
        );

        let cfg = config_from_discovered(&found);
        assert!(cfg.lamp.contains_key("launcher"));
        assert!(cfg.lamp.contains_key("power"));
        assert_eq!(
            cfg.lamp["switchyard"].exec,
            format!("{} bar", dir.join("yard").display())
        );
        assert_eq!(cfg.lamp["concourse"].quiet_in.as_deref(), Some("desk"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_covers_all_16_lamproom_apps() {
        assert_eq!(LAMPROOM_CATALOG.len(), 16);
    }
}
