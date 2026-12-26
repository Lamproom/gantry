//! Live `gantry edit` inspector popover and atomic `gantry.toml` layout mutators.

use gantry_core::config::{Config, LampConfig, LampStyle, WorkspaceStyle};
use gantry_core::ipc::LampSummary;
use gantry_core::protocol::LampFrame;
use gtk::prelude::*;
use std::rc::Rc;

/// Actions emitted by the edit inspector popover back to `bar.rs`.
pub enum EditAction {
    MoveLeft(String),
    MoveRight(String),
    ToggleQuiet(String),
    ToggleShowValue(String),
    SetWsStyle(WorkspaceStyle),
    SetLampStyle(LampStyle),
    SetTheme(String),
    Save,
    Done,
}

/// Moves `id` one slot left (`delta = -1`) or right (`delta = 1`) within whichever
/// group or top-level layout row holds it.
pub fn reorder_lamp(cfg: &mut Config, id: &str, delta: isize) -> bool {
    for list in cfg.layout.groups.values_mut() {
        if shift_in_vec(list, id, delta) {
            return true;
        }
    }
    shift_in_vec(&mut cfg.layout.left, id, delta)
        || shift_in_vec(&mut cfg.layout.center, id, delta)
        || shift_in_vec(&mut cfg.layout.right, id, delta)
}

fn shift_in_vec(items: &mut [String], id: &str, delta: isize) -> bool {
    let Some(pos) = items.iter().position(|x| x == id) else {
        return false;
    };
    let next = (pos as isize + delta).clamp(0, items.len().saturating_sub(1) as isize) as usize;
    if next != pos {
        items.swap(pos, next);
        return true;
    }
    false
}

/// Toggles whether `id` is parked inside the `"desk"` quiet drawer when quiet.
pub fn toggle_quiet_park(cfg: &mut Config, lamps_cfg: &LampConfig, id: &str) {
    let entry = cfg
        .lamp
        .entry(id.to_owned())
        .or_insert_with(|| lamps_cfg.clone());
    if entry.quiet_in.as_deref().is_some_and(|q| !q.is_empty()) {
        entry.quiet_in = Some(String::new());
    } else {
        entry.quiet_in = Some("desk".into());
        if entry.quiet_classes.is_empty() {
            entry.quiet_classes = vec!["quiet".into(), "off".into(), "armed".into()];
        }
    }
}

/// Toggles the per-lamp `show_value` override, pruning empty entries when returning to the global default.
pub fn toggle_show_value(cfg: &mut Config, id: &str, currently_shown: bool) {
    let target = !currently_shown;
    if target == cfg.lamps.show_values {
        if let Some(entry) = cfg.lamp.get_mut(id) {
            entry.show_value = None;
            if *entry == LampConfig::default() {
                cfg.lamp.remove(id);
            }
        }
    } else {
        cfg.lamp.entry(id.to_owned()).or_default().show_value = Some(target);
    }
}

/// Atomically writes `cfg` to `Config::default_path()`.
pub fn save_config_atomic(cfg: &Config) -> anyhow::Result<std::path::PathBuf> {
    let path = Config::default_path()
        .ok_or_else(|| anyhow::anyhow!("cannot determine gantry.toml path"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, cfg.to_toml_pretty()?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Opens the live inspector popover anchored on `btn` while in `gantry edit` mode.
#[allow(clippy::too_many_arguments)]
pub fn show_inspector_popover(
    btn: &gtk::Button,
    id: &str,
    summary: Option<&LampSummary>,
    frame: Option<&LampFrame>,
    is_parked: bool,
    show_value: bool,
    on_action: Rc<dyn Fn(EditAction)>,
) {
    let pop = gtk::Popover::new();
    pop.set_parent(btn);
    pop.add_css_class("gantry-popover");
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    root.set_width_request(320);

    let title = gtk::Label::new(Some(&format!("Inspect: {id}")));
    title.add_css_class("gantry-peek-title");
    title.set_halign(gtk::Align::Start);
    root.append(&title);

    let meta_text = match summary {
        Some(s) => format!(
            "pid={}  rss={:.1} MiB  latency={} us  restarts={}",
            s.pid.map_or_else(|| "push".into(), |p| p.to_string()),
            s.rss_kib as f64 / 1024.0,
            s.last_latency_us,
            s.restarts
        ),
        None => "source: static / pushed frame".into(),
    };
    let meta = gtk::Label::new(Some(&meta_text));
    meta.add_css_class("tone-dim");
    meta.set_halign(gtk::Align::Start);
    root.append(&meta);

    if let Some(f) = frame {
        let pretty = serde_json::to_string_pretty(f).unwrap_or_default();
        let trimmed: String = pretty.chars().take(420).collect();
        let json_lbl = gtk::Label::new(Some(&trimmed));
        json_lbl.add_css_class("gantry-json-well");
        json_lbl.set_halign(gtk::Align::Fill);
        json_lbl.set_xalign(0.0);
        json_lbl.set_wrap(true);
        json_lbl.set_selectable(true);
        root.append(&json_lbl);
    }

    let move_row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let left_btn = gtk::Button::with_label("← Left");
    left_btn.add_css_class("gantry-menu-item");
    let right_btn = gtk::Button::with_label("Right →");
    right_btn.add_css_class("gantry-menu-item");
    let park_btn = gtk::Button::with_label(if is_parked { "Unpark" } else { "Park quiet" });
    park_btn.add_css_class("gantry-menu-item");
    let val_btn = gtk::Button::with_label(if show_value {
        "Hide value"
    } else {
        "Show value"
    });
    val_btn.add_css_class("gantry-menu-item");
    {
        let cb = Rc::clone(&on_action);
        let id_s = id.to_owned();
        let p = pop.downgrade();
        left_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.popdown();
            }
            cb(EditAction::MoveLeft(id_s.clone()));
        });
    }
    {
        let cb = Rc::clone(&on_action);
        let id_s = id.to_owned();
        let p = pop.downgrade();
        right_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.popdown();
            }
            cb(EditAction::MoveRight(id_s.clone()));
        });
    }
    {
        let cb = Rc::clone(&on_action);
        let id_s = id.to_owned();
        let p = pop.downgrade();
        park_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.popdown();
            }
            cb(EditAction::ToggleQuiet(id_s.clone()));
        });
    }
    {
        let cb = Rc::clone(&on_action);
        let id_s = id.to_owned();
        let p = pop.downgrade();
        val_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.popdown();
            }
            cb(EditAction::ToggleShowValue(id_s.clone()));
        });
    }
    move_row.append(&left_btn);
    move_row.append(&right_btn);
    move_row.append(&park_btn);
    move_row.append(&val_btn);
    root.append(&move_row);

    let ws_row = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    for (lbl, st) in [
        ("Tape", WorkspaceStyle::Tape),
        ("Rail", WorkspaceStyle::Rail),
        ("Shapes", WorkspaceStyle::Shapes),
        ("Plan", WorkspaceStyle::Blueprint),
        ("Heat", WorkspaceStyle::Heat),
    ] {
        let b = gtk::Button::with_label(lbl);
        b.add_css_class("gantry-menu-item");
        let cb = Rc::clone(&on_action);
        b.connect_clicked(move |_| cb(EditAction::SetWsStyle(st)));
        ws_row.append(&b);
    }
    root.append(&ws_row);

    let ls_row = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    for (lbl, st) in [
        ("Instruments", LampStyle::Instruments),
        ("Waybar", LampStyle::Waybar),
        ("Fresnel", LampStyle::Fresnel),
    ] {
        let b = gtk::Button::with_label(lbl);
        b.add_css_class("gantry-menu-item");
        let cb = Rc::clone(&on_action);
        b.connect_clicked(move |_| cb(EditAction::SetLampStyle(st)));
        ls_row.append(&b);
    }
    root.append(&ls_row);

    for chunk in bar_anchor::palette::ThemeId::ALL.chunks(4) {
        let th_row = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        for id in chunk {
            let b = gtk::Button::with_label(id.label());
            b.add_css_class("gantry-menu-item");
            let cb = Rc::clone(&on_action);
            let n = id.as_str().to_owned();
            b.connect_clicked(move |_| cb(EditAction::SetTheme(n.clone())));
            th_row.append(&b);
        }
        root.append(&th_row);
    }

    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let foot = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let save_btn = gtk::Button::with_label("Save gantry.toml");
    save_btn.add_css_class("gantry-menu-item");
    let done_btn = gtk::Button::with_label("Done");
    done_btn.add_css_class("gantry-menu-item");
    {
        let cb = Rc::clone(&on_action);
        let p = pop.downgrade();
        save_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.popdown();
            }
            cb(EditAction::Save);
        });
    }
    {
        let cb = Rc::clone(&on_action);
        let p = pop.downgrade();
        done_btn.connect_clicked(move |_| {
            if let Some(p) = p.upgrade() {
                p.popdown();
            }
            cb(EditAction::Done);
        });
    }
    foot.append(&save_btn);
    foot.append(&done_btn);
    root.append(&foot);

    pop.set_child(Some(&root));
    pop.connect_closed(|p| p.unparent());
    pop.popup();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorders_lamp_within_group() {
        let mut cfg = Config::default();
        let before = cfg.layout.groups["audio"].clone();
        assert_eq!(before, vec!["points", "coupler"]);
        assert!(reorder_lamp(&mut cfg, "coupler", -1));
        assert_eq!(cfg.layout.groups["audio"], vec!["coupler", "points"]);
        assert!(!reorder_lamp(&mut cfg, "coupler", -1));
    }

    #[test]
    fn toggle_show_value_overrides_and_prunes() {
        let mut cfg = Config::default();
        cfg.lamps.show_values = false;

        toggle_show_value(&mut cfg, "telegraph", false);
        assert_eq!(cfg.lamp["telegraph"].show_value, Some(true));

        toggle_show_value(&mut cfg, "telegraph", true);
        assert!(!cfg.lamp.contains_key("telegraph"));

        cfg.lamp.insert(
            "points".into(),
            LampConfig {
                max_length: Some(20),
                ..Default::default()
            },
        );
        toggle_show_value(&mut cfg, "points", false);
        assert_eq!(cfg.lamp["points"].show_value, Some(true));
        toggle_show_value(&mut cfg, "points", true);
        assert_eq!(cfg.lamp["points"].show_value, None);
        assert_eq!(cfg.lamp["points"].max_length, Some(20));
    }
}
