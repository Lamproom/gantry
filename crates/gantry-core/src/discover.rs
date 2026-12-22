//! Lamproom suite catalog and `$PATH` auto-discovery (`suite = "auto"`),
//! backed by `bar_anchor::catalog`.

use crate::config::{Config, LampConfig};
use bar_anchor::catalog::{self, AppSpec};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One known Lamproom app that emits a Waybar JSON `bar` stream.
pub type LamproomSpec = AppSpec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredApp {
    pub spec: &'static str,
    pub binary: &'static str,
    pub path: PathBuf,
    pub group: &'static str,
}

pub fn find_spec(id: &str) -> Option<&'static LamproomSpec> {
    catalog::find(id).filter(|s| s.role == catalog::AppRole::Lamp)
}

/// Scans `dirs` for executables matching the Lamproom catalog.
pub fn discover_in_paths(dirs: &[PathBuf]) -> Vec<DiscoveredApp> {
    let mut found = Vec::new();
    for spec in catalog::lamps() {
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
        assert_eq!(catalog::lamps().count(), 16);
    }
}
