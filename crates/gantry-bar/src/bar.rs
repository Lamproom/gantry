//! Multi-monitor GTK4 layer-shell bar host with native quiet promotion,
//! exact `bar-anchor` click-rect handoff, control socket and `--shoot` mode.

use crate::anim::AnimClock;
use crate::compositor;
use crate::edit::{self, EditAction};
use crate::lamp_view::{LampWidget, SharedArtCache, lamp_highlight_tone};
use crate::tray::{self, TrayHandle, TraySnapshot, populate_tray_pill};
use crate::workspace_view::{WorkspaceOverlays, WorkspaceView};
use anyhow::Result;
use gantry::runner::{LampEvent, Supervisor, run_action};
use gantry_core::anchor::{WidgetRect, build_anchor};
use gantry_core::config::{BarForm, BarPosition, Config, LampConfig, LampStyle, WorkspaceStyle};
use gantry_core::discover::effective_lamps;
use gantry_core::ipc::{
    Command as IpcCommand, Reply, StatusSnapshot, format_lamp_update_line, lamps_socket_path,
    parse_push_line, socket_path,
};
use gantry_core::overflow::{OverflowSlot, solve_widths};
use gantry_core::protocol::{ClassField, DayStrip, LampAction, LampFrame, LampTone, Tank};
use gantry_core::theme::{Palette, PaletteRgba};
use gantry_core::workspace::{
    ClientInfo, WorkspaceSnapshot, parse_muted_workspaces, rewrite_window_title,
};
use gtk::prelude::*;
use gtk::{cairo, gdk, glib, graphene};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct BarOptions {
    pub shoot: Option<PathBuf>,
    pub demo: bool,
    pub theme_override: Option<String>,
    pub form_override: Option<String>,
    pub ws_style_override: Option<String>,
    pub lamp_style_override: Option<String>,
}

enum Msg {
    Lamp(Box<LampEvent>),
    Hypr(WorkspaceSnapshot),
    Tray(TraySnapshot),
    Ipc(IpcCommand, std::sync::mpsc::Sender<Reply>),
    SubscribeLamps(SyncSender<Arc<str>>),
    ReloadConfig,
    MonitorsChanged,
    Quit,
}

struct SurfaceSlot {
    monitor_name: String,
    monitor_size: (f64, f64),
    reserved: [f64; 4],
    window: gtk::ApplicationWindow,
    root_box: gtk::Box,
    anim: AnimClock,
    prev_x: HashMap<String, f64>,
    pill_widgets: HashMap<String, gtk::Widget>,
    lamp_widgets: HashMap<String, LampWidget>,
    quiet_controls: Vec<(gtk::Revealer, gtk::DrawingArea, Rc<Cell<bool>>)>,
    ws_view: Option<WorkspaceView>,
    window_label: Option<gtk::Label>,
    tray_box: Option<gtk::Box>,
    structure_key: String,
}

struct BarState {
    cfg: Config,
    palette: Palette,
    palette_rgba: PaletteRgba,
    lamps_cfg: BTreeMap<String, LampConfig>,
    frames: HashMap<String, LampFrame>,
    prev_highlights: HashMap<String, (Option<LampTone>, Option<String>)>,
    demo_gen: u64,
    demo_saved: HashMap<String, Option<LampFrame>>,
    hypr: WorkspaceSnapshot,
    track_heat: Arc<AtomicBool>,
    tray: TraySnapshot,
    tray_handle: Option<TrayHandle>,
    shared_art: SharedArtCache,
    subscribers: Vec<SyncSender<Arc<str>>>,
    quiet_open: bool,
    editing: bool,
    visible: bool,
    pushed_ids: std::collections::HashSet<String>,
    provider: gtk::CssProvider,
    surfaces: Vec<SurfaceSlot>,
    supervisor: Option<Supervisor>,
    app: gtk::Application,
    opts: BarOptions,
}

pub fn run(app: &gtk::Application, opts: BarOptions) {
    let (mut cfg, cfg_path) = Config::load_or_default().unwrap_or_else(|e| {
        eprintln!("gantry-bar: config load failed ({e}), using defaults");
        (Config::default(), None)
    });
    if let Some(t) = &opts.theme_override {
        cfg.theme = t.clone();
    }
    if let Some(f) = &opts.form_override {
        cfg.form = match f.to_ascii_lowercase().as_str() {
            "rail" => BarForm::Rail,
            "island" => BarForm::Island,
            _ => BarForm::Pills,
        };
    }
    if let Some(ws) = &opts.ws_style_override {
        cfg.workspaces.style = parse_ws_style(ws);
    }
    if let Some(ls) = &opts.lamp_style_override {
        cfg.lamps.style = parse_lamp_style(ls);
    }

    let lamps_cfg = effective_lamps(&cfg);
    let palette = Palette::resolve(&cfg.theme);
    let palette_rgba = PaletteRgba::from_palette(&palette);
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&palette.to_css(&cfg));
    let track_heat = Arc::new(AtomicBool::new(
        cfg.workspaces.style == WorkspaceStyle::Heat,
    ));

    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    let (tx, rx) = async_channel::unbounded::<Msg>();
    let is_shoot = opts.shoot.is_some();

    let mut frames = HashMap::new();
    let mut hypr = WorkspaceSnapshot::default();
    let supervisor = if is_shoot && opts.demo {
        frames = demo_frames();
        hypr = demo_snapshot();
        None
    } else {
        let ev_tx = tx.clone();
        let mut sup = Supervisor::new(
            cfg.lamps.restart_interval_secs,
            Arc::new(move |ev| {
                let _ = ev_tx.send_blocking(Msg::Lamp(Box::new(ev)));
            }),
        );
        if !is_shoot {
            sup.reconcile(&lamps_cfg);
        }
        Some(sup)
    };

    let state = Rc::new(RefCell::new(BarState {
        cfg,
        palette,
        palette_rgba,
        lamps_cfg,
        frames,
        prev_highlights: HashMap::new(),
        demo_gen: 0,
        demo_saved: HashMap::new(),
        hypr,
        track_heat: Arc::clone(&track_heat),
        tray: TraySnapshot {
            items: vec![],
            steam_running: false,
        },
        tray_handle: None,
        shared_art: Rc::new(RefCell::new(None)),
        subscribers: Vec::new(),
        quiet_open: false,
        editing: false,
        visible: true,
        pushed_ids: std::collections::HashSet::new(),
        provider,
        surfaces: Vec::new(),
        supervisor,
        app: app.clone(),
        opts: opts.clone(),
    }));

    if let Some(out_path) = opts.shoot.clone() {
        run_shoot(&state, out_path);
        return;
    }

    // Build initial surfaces across all connected monitors.
    rebuild_surfaces(&state);

    // Watch for monitor hotplug.
    if let Some(display) = gdk::Display::default() {
        let monitors = display.monitors();
        let mon_tx = tx.clone();
        monitors.connect_items_changed(move |_, _, _, _| {
            let _ = mon_tx.send_blocking(Msg::MonitorsChanged);
        });
    }

    // Start compositor-agnostic IPC event stream (Hyprland / sway / niri).
    let hypr_tx = tx.clone();
    compositor::start(track_heat, move |snap| {
        let _ = hypr_tx.send_blocking(Msg::Hypr(snap));
    });

    // Start native SNI tray watcher and Steam process monitor.
    let tray_tx = tx.clone();
    let tray_handle = tray::start(move |snap| {
        let _ = tray_tx.send_blocking(Msg::Tray(snap));
    });
    state.borrow_mut().tray_handle = Some(tray_handle);

    // Start Unix control socket for status / reload / theme / edit / toggle.
    let sock_guard = start_ipc_server(tx.clone());

    // Start Day 2 push bus socket (`lamps.sock`) for daemon-direct frames.
    let lamps_sock_guard = start_lamps_socket_server(tx.clone());

    // Watch gantry.toml and Lamproom's shared theme.json for live reloads.
    let mut watched: Vec<PathBuf> = cfg_path.into_iter().collect();
    if let Some(theme_json) = bar_anchor::palette::theme_json_path() {
        watched.push(theme_json);
    }
    let watch_tx = tx.clone();
    let watchers = if watched.is_empty() {
        Vec::new()
    } else {
        bar_anchor::boot::watch_files(watched, move || {
            let _ = watch_tx.send_blocking(Msg::ReloadConfig);
        })
    };

    // Clean exit on SIGTERM / SIGINT so child lamp processes shut down cleanly.
    let term_tx = tx.clone();
    bar_anchor::boot::on_terminate(move || {
        let _ = term_tx.send_blocking(Msg::Quit);
    });

    let st_loop = Rc::clone(&state);
    glib::spawn_future_local(async move {
        let _keep_watchers = watchers;
        let _keep_sock = sock_guard;
        let _keep_lamps_sock = lamps_sock_guard;
        while let Ok(msg) = rx.recv().await {
            handle_msg(&st_loop, msg);
        }
    });
}

fn tone_severity(tone: LampTone) -> u8 {
    match tone {
        LampTone::Dim => 0,
        LampTone::Purple => 1,
        LampTone::Blue | LampTone::Frost | LampTone::Green => 2,
        LampTone::Yellow => 3,
        LampTone::Orange => 4,
        LampTone::Red => 5,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HighlightTransition {
    Animate(Option<LampTone>, bool),
    None,
}

fn classify_highlight_transition(
    prev: Option<&(Option<LampTone>, Option<String>)>,
    next_hl: Option<LampTone>,
    next_count: Option<&str>,
) -> HighlightTransition {
    match prev {
        None => next_hl.map_or(HighlightTransition::None, |t| {
            HighlightTransition::Animate(Some(t), true)
        }),
        Some((old_hl, _)) if *old_hl != next_hl => match next_hl {
            Some(t) => {
                let escalated = old_hl.map_or(0, tone_severity) < tone_severity(t);
                HighlightTransition::Animate(Some(t), escalated)
            }
            None => HighlightTransition::Animate(None, false),
        },
        Some((Some(t), old_count))
            if next_hl == Some(*t)
                && next_count.is_some()
                && old_count.as_deref() != next_count =>
        {
            HighlightTransition::Animate(Some(*t), true)
        }
        Some(_) => HighlightTransition::None,
    }
}

fn refresh_palette(st: &mut BarState) {
    st.palette = Palette::resolve(&st.cfg.theme);
    st.palette_rgba = PaletteRgba::from_palette(&st.palette);
    st.provider.load_from_string(&st.palette.to_css(&st.cfg));
}

fn broadcast_lamp_update(st: &mut BarState, id: &str, frame: &LampFrame) {
    if st.subscribers.is_empty() {
        return;
    }
    let Ok(line) = format_lamp_update_line(id, frame) else {
        return;
    };
    let payload: Arc<str> = Arc::from(line);
    st.subscribers
        .retain(|tx| tx.try_send(Arc::clone(&payload)).is_ok());
}

fn apply_frame_highlight(state: &Rc<RefCell<BarState>>, id: String, frame: LampFrame) {
    let (transition, rebuild_indices) = {
        let mut st = state.borrow_mut();
        if st.frames.get(&id) == Some(&frame) {
            return;
        }
        let next_hl = lamp_highlight_tone(&id, Some(&frame));
        let next_count = frame.inferred_count_badge();
        let prev = st
            .prev_highlights
            .insert(id.clone(), (next_hl, next_count.clone()));
        let transition =
            classify_highlight_transition(prev.as_ref(), next_hl, next_count.as_deref());
        broadcast_lamp_update(&mut st, &id, &frame);
        st.frames.insert(id.clone(), frame);

        let update_overlays = id == "points" || id == "logbook";
        let overlays = update_overlays.then(|| build_ws_overlays(&st.frames));
        let show_value = st
            .lamps_cfg
            .get(&id)
            .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
        let frame_ref = st.frames.get(&id);
        let mut rebuild = Vec::new();
        for (idx, s) in st.surfaces.iter().enumerate() {
            let key = surface_structure_key(
                &st.cfg,
                &st.lamps_cfg,
                &st.frames,
                &s.monitor_name,
                st.quiet_open,
            );
            if key != s.structure_key {
                rebuild.push(idx);
                continue;
            }
            if let HighlightTransition::Animate(next, animate) = transition {
                s.anim.sync_highlight(&id, next, animate);
            }
            if let Some(lw) = s.lamp_widgets.get(&id) {
                lw.update(
                    frame_ref.cloned(),
                    &st.palette_rgba,
                    st.cfg.lamps.style,
                    st.cfg.position,
                    st.cfg.height,
                    show_value,
                );
            }
            if let (Some(ov), Some(ws)) = (overlays.as_ref(), s.ws_view.as_ref()) {
                ws.update_overlays(ov);
            }
        }
        (transition, rebuild)
    };
    for idx in rebuild_indices {
        rebuild_surface_at(state, idx);
        if let HighlightTransition::Animate(next, animate) = transition {
            let st = state.borrow();
            if let Some(s) = st.surfaces.get(idx) {
                s.anim.sync_highlight(&id, next, animate);
            }
        }
    }
}

fn apply_frame_clear(state: &Rc<RefCell<BarState>>, id: String) {
    let (transition, rebuild_indices) = {
        let mut st = state.borrow_mut();
        if st.frames.remove(&id).is_none() {
            return;
        }
        let prev = st.prev_highlights.insert(id.clone(), (None, None));
        let transition = classify_highlight_transition(prev.as_ref(), None, None);

        let update_overlays = id == "points" || id == "logbook";
        let overlays = update_overlays.then(|| build_ws_overlays(&st.frames));
        let show_value = st
            .lamps_cfg
            .get(&id)
            .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
        let mut rebuild = Vec::new();
        for (idx, s) in st.surfaces.iter().enumerate() {
            let key = surface_structure_key(
                &st.cfg,
                &st.lamps_cfg,
                &st.frames,
                &s.monitor_name,
                st.quiet_open,
            );
            if key != s.structure_key {
                rebuild.push(idx);
                continue;
            }
            if let HighlightTransition::Animate(next, animate) = transition {
                s.anim.sync_highlight(&id, next, animate);
            }
            if let Some(lw) = s.lamp_widgets.get(&id) {
                lw.update(
                    None,
                    &st.palette_rgba,
                    st.cfg.lamps.style,
                    st.cfg.position,
                    st.cfg.height,
                    show_value,
                );
            }
            if let (Some(ov), Some(ws)) = (overlays.as_ref(), s.ws_view.as_ref()) {
                ws.update_overlays(ov);
            }
        }
        (transition, rebuild)
    };
    for idx in rebuild_indices {
        rebuild_surface_at(state, idx);
        if let HighlightTransition::Animate(next, animate) = transition {
            let st = state.borrow();
            if let Some(s) = st.surfaces.get(idx) {
                s.anim.sync_highlight(&id, next, animate);
            }
        }
    }
}

fn demo_frame_for(id: &str, severity: &str) -> LampFrame {
    match (id, severity) {
        ("switchyard", "red") => LampFrame {
            text: "◆".into(),
            class: ClassField::One("failed".into()),
            tooltip: "demo-pulse: failed job".into(),
            aspect: Some("red".into()),
            ..Default::default()
        },
        ("switchyard", _) => LampFrame {
            text: "◆".into(),
            class: ClassField::One("building".into()),
            tooltip: "demo-pulse: building job".into(),
            aspect: Some("amber".into()),
            ..Default::default()
        },
        ("waybill", "red") => LampFrame {
            text: "● 9".into(),
            class: ClassField::One("act".into()),
            tooltip: "demo-pulse: urgent decision".into(),
            ..Default::default()
        },
        ("waybill", _) => LampFrame {
            text: "● 9".into(),
            class: ClassField::One("needs-you".into()),
            tooltip: "demo-pulse: decision waiting".into(),
            ..Default::default()
        },
        ("logbook", _) => LampFrame {
            text: "◉".into(),
            class: ClassField::One("recording".into()),
            tooltip: "demo-pulse: recording".into(),
            levels: vec![0.45, 0.90, 0.65, 0.85, 0.50],
            ..Default::default()
        },
        (_, "red") => LampFrame {
            text: "● 1".into(),
            class: ClassField::One("critical".into()),
            tooltip: "demo-pulse: critical".into(),
            ..Default::default()
        },
        _ => LampFrame {
            text: "● 1".into(),
            class: ClassField::One("needs-you".into()),
            tooltip: "demo-pulse: attention".into(),
            ..Default::default()
        },
    }
}

fn finish_demo_pulse(state: &Rc<RefCell<BarState>>, pulse_gen: u64) {
    let saved: Vec<(String, Option<LampFrame>)> = {
        let mut st = state.borrow_mut();
        if st.demo_gen != pulse_gen {
            return;
        }
        st.demo_saved.drain().collect()
    };
    for (id, frame_opt) in saved {
        match frame_opt {
            Some(real_frame) => {
                {
                    let mut st = state.borrow_mut();
                    let real_hl = lamp_highlight_tone(&id, Some(&real_frame));
                    let demo_hl = st.prev_highlights.get(&id).and_then(|(hl, _)| *hl);
                    if real_hl.is_some() && real_hl == demo_hl {
                        let real_count = real_frame.inferred_count_badge();
                        st.prev_highlights.insert(id.clone(), (real_hl, real_count));
                    }
                }
                apply_frame_highlight(state, id, real_frame);
            }
            None => apply_frame_clear(state, id),
        }
    }
}

fn schedule_demo_step(
    state: &Rc<RefCell<BarState>>,
    pulse_gen: u64,
    delay_ms: u64,
    id: String,
    frame: LampFrame,
) {
    let st_ref = Rc::clone(state);
    glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
        if st_ref.borrow().demo_gen != pulse_gen {
            return;
        }
        apply_frame_highlight(&st_ref, id, frame);
    });
}

fn start_demo_pulse(state: &Rc<RefCell<BarState>>, target: Option<String>) -> Reply {
    let (pulse_gen, targets) = {
        let mut st = state.borrow_mut();
        let ids: Vec<String> = match target {
            Some(id) => {
                if !st.lamps_cfg.contains_key(&id) {
                    return Reply::Error {
                        message: format!("unknown lamp '{id}'"),
                    };
                }
                vec![id]
            }
            None => ["switchyard", "waybill", "logbook"]
                .into_iter()
                .filter(|id| st.lamps_cfg.contains_key(*id))
                .map(str::to_owned)
                .collect(),
        };
        if ids.is_empty() {
            return Reply::Error {
                message: "no matching lamps configured".into(),
            };
        }
        st.demo_gen = st.demo_gen.wrapping_add(1);
        let pulse_gen = st.demo_gen;
        for id in &ids {
            let cur = st.frames.get(id).cloned();
            st.demo_saved.entry(id.clone()).or_insert(cur);
            st.prev_highlights.insert(id.clone(), (None, None));
        }
        (pulse_gen, ids)
    };

    if targets.len() == 1 {
        let id = targets[0].clone();
        if id == "logbook" {
            apply_frame_highlight(state, id.clone(), demo_frame_for(&id, "red"));
        } else {
            apply_frame_highlight(state, id.clone(), demo_frame_for(&id, "amber"));
            schedule_demo_step(
                state,
                pulse_gen,
                1600,
                id.clone(),
                demo_frame_for(&id, "red"),
            );
        }
        let st_done = Rc::clone(state);
        glib::timeout_add_local_once(Duration::from_millis(3400), move || {
            finish_demo_pulse(&st_done, pulse_gen);
        });
        return Reply::Ok;
    }

    if targets.iter().any(|id| id == "switchyard") {
        apply_frame_highlight(
            state,
            "switchyard".into(),
            demo_frame_for("switchyard", "amber"),
        );
        schedule_demo_step(
            state,
            pulse_gen,
            2600,
            "switchyard".into(),
            demo_frame_for("switchyard", "red"),
        );
    }
    if targets.iter().any(|id| id == "waybill") {
        schedule_demo_step(
            state,
            pulse_gen,
            700,
            "waybill".into(),
            demo_frame_for("waybill", "amber"),
        );
    }
    if targets.iter().any(|id| id == "logbook") {
        schedule_demo_step(
            state,
            pulse_gen,
            1400,
            "logbook".into(),
            demo_frame_for("logbook", "red"),
        );
    }
    let st_done = Rc::clone(state);
    glib::timeout_add_local_once(Duration::from_millis(4200), move || {
        finish_demo_pulse(&st_done, pulse_gen);
    });
    Reply::Ok
}

fn seed_settled_highlights(anim: &AnimClock, frames: &HashMap<String, LampFrame>) {
    for (id, frame) in frames {
        if let Some(tone) = lamp_highlight_tone(id, Some(frame)) {
            anim.set_highlight_settled(id, tone);
        }
    }
}

fn handle_msg(state: &Rc<RefCell<BarState>>, msg: Msg) {
    match msg {
        Msg::Lamp(ev) => {
            if state.borrow().demo_saved.contains_key(&ev.id) {
                state.borrow_mut().demo_saved.insert(ev.id, Some(ev.frame));
                return;
            }
            apply_frame_highlight(state, ev.id, ev.frame);
        }
        Msg::Hypr(snap) => {
            let mut st = state.borrow_mut();
            if st.hypr == snap {
                return;
            }
            let ws_changed = st.hypr.monitors != snap.monitors
                || st.hypr.workspaces != snap.workspaces
                || st.hypr.clients != snap.clients
                || st.hypr.urgent_addresses != snap.urgent_addresses
                || (st.cfg.workspaces.style == WorkspaceStyle::Heat && st.hypr.heat != snap.heat);
            st.hypr = snap;
            for s in &st.surfaces {
                if ws_changed && let Some(ws) = &s.ws_view {
                    ws.update_snapshot(&st.hypr);
                }
                if let Some(lbl) = &s.window_label {
                    let max_chars = window_char_budget(&st.cfg, s.monitor_size.0);
                    update_window_label(lbl, &st.hypr, &s.monitor_name, max_chars);
                }
            }
        }
        Msg::Tray(snap) => {
            let mut st = state.borrow_mut();
            if st.tray == snap {
                return;
            }
            st.tray = snap;
            if let Some(handle) = st.tray_handle.as_ref() {
                for s in &st.surfaces {
                    if let Some(pill) = &s.tray_box {
                        populate_tray_pill(pill, &st.tray, &st.cfg.tray, handle, st.cfg.height);
                    }
                }
            }
        }
        Msg::SubscribeLamps(sub_tx) => {
            let mut st = state.borrow_mut();
            let mut ids: Vec<&String> = st.frames.keys().collect();
            ids.sort();
            let mut alive = true;
            for id in ids {
                if let Some(frame) = st.frames.get(id)
                    && let Ok(line) = format_lamp_update_line(id, frame)
                    && sub_tx.try_send(Arc::from(line)).is_err()
                {
                    alive = false;
                    break;
                }
            }
            if alive {
                st.subscribers.push(sub_tx);
            }
        }
        Msg::ReloadConfig => {
            apply_reload(state);
        }
        Msg::MonitorsChanged => {
            rebuild_surfaces(state);
        }
        Msg::Ipc(cmd, reply_tx) => {
            let reply = match cmd {
                IpcCommand::Ping => Reply::Pong,
                IpcCommand::Reload => {
                    apply_reload(state);
                    Reply::Ok
                }
                IpcCommand::SetTheme { name } => {
                    {
                        let mut st = state.borrow_mut();
                        if st.cfg.theme == "lamproom" {
                            if let Some(id) = bar_anchor::palette::ThemeId::parse(&name)
                                && bar_anchor::palette::active_theme() != id
                            {
                                let _ = bar_anchor::palette::write_active(id);
                            }
                        } else {
                            st.cfg.theme = name;
                        }
                        refresh_palette(&mut st);
                    }
                    rerender_all(state);
                    Reply::Ok
                }
                IpcCommand::SetWorkspaceStyle { style } => {
                    {
                        let mut st = state.borrow_mut();
                        let next_style = parse_ws_style(&style);
                        st.cfg.workspaces.style = next_style;
                        st.track_heat
                            .store(next_style == WorkspaceStyle::Heat, Ordering::Relaxed);
                    }
                    rerender_all(state);
                    Reply::Ok
                }
                IpcCommand::SetLampStyle { style } => {
                    {
                        let mut st = state.borrow_mut();
                        st.cfg.lamps.style = parse_lamp_style(&style);
                    }
                    rerender_all(state);
                    Reply::Ok
                }
                IpcCommand::ToggleEdit => {
                    toggle_edit(state);
                    Reply::Ok
                }
                IpcCommand::ToggleVisible => {
                    let st = state.borrow_mut();
                    let next_vis = !st.visible;
                    drop(st);
                    let mut st = state.borrow_mut();
                    st.visible = next_vis;
                    for s in &st.surfaces {
                        s.window.set_visible(next_vis);
                    }
                    Reply::Ok
                }
                IpcCommand::LampPush { id, frame } => {
                    state.borrow_mut().pushed_ids.insert(id.clone());
                    apply_frame_highlight(state, id, *frame);
                    Reply::Ok
                }
                IpcCommand::DemoPulse { id } => start_demo_pulse(state, id),
                IpcCommand::SubscribeLamps => Reply::Ok,
                IpcCommand::Status => {
                    let st = state.borrow();
                    let mut lamps = st
                        .supervisor
                        .as_ref()
                        .map(Supervisor::summaries)
                        .unwrap_or_default();
                    for pid_id in &st.pushed_ids {
                        if !lamps.iter().any(|l| &l.id == pid_id) {
                            let text = st
                                .frames
                                .get(pid_id)
                                .map(|f| f.text.clone())
                                .unwrap_or_default();
                            lamps.push(gantry_core::ipc::LampSummary {
                                id: pid_id.clone(),
                                pid: None,
                                rss_kib: 0,
                                restarts: 0,
                                last_latency_us: 0,
                                quiet: false,
                                text,
                            });
                        }
                    }
                    lamps.sort_by(|a, b| a.id.cmp(&b.id));
                    let total_rss: u64 = lamps.iter().map(|l| l.rss_kib).sum();
                    let total_procs = lamps.iter().filter(|l| l.pid.is_some()).count();
                    Reply::Status(StatusSnapshot {
                        version: env!("CARGO_PKG_VERSION").into(),
                        pid: std::process::id(),
                        theme: st.cfg.theme.clone(),
                        monitors: st.surfaces.iter().map(|s| s.monitor_name.clone()).collect(),
                        visible: st.visible,
                        total_lamp_procs: total_procs,
                        total_lamp_rss_kib: total_rss,
                        lamps,
                    })
                }
            };
            let _ = reply_tx.send(reply);
        }
        Msg::Quit => {
            let mut st = state.borrow_mut();
            st.subscribers.clear();
            st.supervisor.take();
            for s in st.surfaces.drain(..) {
                for lw in s.lamp_widgets.values() {
                    lw.dispose();
                }
                s.anim.detach();
                s.window.close();
            }
            if let Some(p) = socket_path() {
                let _ = std::fs::remove_file(p);
            }
            if let Some(p) = lamps_socket_path() {
                let _ = std::fs::remove_file(p);
            }
            st.app.quit();
        }
    }
}

fn edge_align(pos: BarPosition) -> gtk::Align {
    match pos {
        BarPosition::Top => gtk::Align::Start,
        BarPosition::Bottom => gtk::Align::End,
    }
}

fn slot_reserved(cfg: &Config) -> [f64; 4] {
    match cfg.position {
        BarPosition::Top => [0.0, (cfg.height + cfg.margins[0]) as f64, 0.0, 0.0],
        BarPosition::Bottom => [0.0, 0.0, 0.0, (cfg.height + cfg.margins[2]) as f64],
    }
}

fn apply_layer_geometry(window: &gtk::ApplicationWindow, cfg: &Config) {
    window.set_anchor(LsEdge::Left, true);
    window.set_anchor(LsEdge::Right, true);
    window.set_anchor(LsEdge::Top, cfg.position == BarPosition::Top);
    window.set_anchor(LsEdge::Bottom, cfg.position == BarPosition::Bottom);
    window.set_margin(LsEdge::Top, cfg.margins[0]);
    window.set_margin(LsEdge::Right, cfg.margins[1]);
    window.set_margin(LsEdge::Bottom, cfg.margins[2]);
    window.set_margin(LsEdge::Left, cfg.margins[3]);
    window.set_default_size(0, cfg.height);
    // wlr-layer-shell adds the anchored edge margin automatically to exclusive_zone.
    window.set_exclusive_zone(cfg.height);
}

fn make_pill(cfg: &Config, spacing: i32) -> gtk::Box {
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, spacing);
    pill.add_css_class("gantry-pill");
    pill.set_valign(edge_align(cfg.position));
    pill
}

fn clear_box(b: &gtk::Box) {
    while let Some(child) = b.first_child() {
        b.remove(&child);
    }
}

fn populate_root_box(
    root_box: &gtk::Box,
    start: &gtk::Box,
    center: Option<&gtk::Box>,
    end: &gtk::Box,
    pos: BarPosition,
) {
    clear_box(root_box);
    let align = edge_align(pos);
    root_box.set_valign(align);
    if let Some(c) = center {
        let cb = gtk::CenterBox::new();
        cb.set_hexpand(true);
        cb.set_valign(align);
        cb.set_shrink_center_last(true);
        cb.set_start_widget(Some(start));
        cb.set_center_widget(Some(c));
        cb.set_end_widget(Some(end));
        root_box.append(&cb);
    } else {
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        spacer.set_halign(gtk::Align::Fill);
        spacer.set_width_request(0);
        root_box.append(start);
        root_box.append(&spacer);
        root_box.append(end);
    }
}

fn apply_reload(state: &Rc<RefCell<BarState>>) {
    let Ok((mut cfg, _)) = Config::load_or_default() else {
        return;
    };
    {
        let mut st = state.borrow_mut();
        if let Some(t) = &st.opts.theme_override {
            cfg.theme = t.clone();
        }
        if let Some(ws) = &st.opts.ws_style_override {
            cfg.workspaces.style = parse_ws_style(ws);
        }
        if let Some(ls) = &st.opts.lamp_style_override {
            cfg.lamps.style = parse_lamp_style(ls);
        }
        let next_lamps = effective_lamps(&cfg);
        if let Some(sup) = st.supervisor.as_mut() {
            sup.reconcile(&next_lamps);
        }
        let reserved = slot_reserved(&cfg);
        for s in &mut st.surfaces {
            apply_layer_geometry(&s.window, &cfg);
            s.root_box.set_height_request(cfg.height);
            s.root_box.set_valign(edge_align(cfg.position));
            s.reserved = reserved;
        }
        st.track_heat.store(
            cfg.workspaces.style == WorkspaceStyle::Heat,
            Ordering::Relaxed,
        );
        st.cfg = cfg;
        st.lamps_cfg = next_lamps;
        refresh_palette(&mut st);
    }
    rerender_all(state);
}

fn rebuild_surfaces(state: &Rc<RefCell<BarState>>) {
    {
        let mut st = state.borrow_mut();
        for s in st.surfaces.drain(..) {
            for lw in s.lamp_widgets.values() {
                lw.dispose();
            }
            s.anim.detach();
            s.window.close();
        }
    }

    let Some(display) = gdk::Display::default() else {
        return;
    };
    let list = display.monitors();
    let count = list.n_items();
    let app = state.borrow().app.clone();
    let cfg = state.borrow().cfg.clone();

    let mut slots = Vec::new();
    for idx in 0..count {
        let Some(obj) = list.item(idx) else { continue };
        let Ok(mon) = obj.downcast::<gdk::Monitor>() else {
            continue;
        };
        let mon_name = mon
            .connector()
            .map(|c| c.to_string())
            .unwrap_or_else(|| format!("monitor-{idx}"));
        let geom = mon.geometry();
        let mon_size = (geom.width() as f64, geom.height() as f64);

        let window = gtk::ApplicationWindow::builder()
            .application(&app)
            .title("gantry")
            .decorated(false)
            .build();
        window.add_css_class("gantry-bar");
        window.init_layer_shell();
        window.set_layer(Layer::Top);
        window.set_namespace(Some("gantry"));
        window.set_monitor(Some(&mon));
        apply_layer_geometry(&window, &cfg);

        let root_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root_box.set_hexpand(true);
        root_box.set_height_request(cfg.height);
        root_box.set_valign(edge_align(cfg.position));
        root_box.set_overflow(gtk::Overflow::Hidden);
        window.set_child(Some(&root_box));
        window.present();

        let anim = AnimClock::new();
        anim.attach(&root_box);

        let reserved = slot_reserved(&cfg);
        slots.push(SurfaceSlot {
            monitor_name: mon_name,
            monitor_size: mon_size,
            reserved,
            window,
            root_box,
            anim,
            prev_x: HashMap::new(),
            pill_widgets: HashMap::new(),
            lamp_widgets: HashMap::new(),
            quiet_controls: Vec::new(),
            ws_view: None,
            window_label: None,
            tray_box: None,
            structure_key: String::new(),
        });
    }

    state.borrow_mut().surfaces = slots;
    rerender_all(state);
}

fn surface_structure_key(
    cfg: &Config,
    lamps_cfg: &BTreeMap<String, LampConfig>,
    frames: &HashMap<String, LampFrame>,
    _mon_name: &str,
    quiet_open: bool,
) -> String {
    let mut parts = vec![
        format!("q={quiet_open}"),
        format!("ws={:?}", cfg.workspaces.style),
        format!("ls={:?}", cfg.lamps.style),
        format!("sv={}", cfg.lamps.show_values),
        format!("t={}", cfg.theme),
    ];
    for (id, lcfg) in lamps_cfg {
        let f = frames.get(id);
        let hidden = f.is_some_and(LampFrame::is_hidden);
        let quiet = lcfg.quiet_in.is_some() && f.is_none_or(|x| x.is_quiet(&lcfg.quiet_classes));
        let sv = cfg.lamp_show_value(lcfg);
        let has_actions = f.is_some_and(|x| !x.actions.is_empty());
        parts.push(format!("{id}:{hidden}:{quiet}:{sv}:{has_actions}"));
    }
    parts.join("|")
}

fn rebuild_surface_at(state: &Rc<RefCell<BarState>>, idx: usize) {
    let (
        cfg,
        palette_rgba,
        lamps_cfg,
        frames,
        hypr,
        tray_snap,
        tray_handle,
        shared_art,
        quiet_open,
        mon_name,
        mon_size,
        window,
        root_box,
        anim,
        prev_x,
    ) = {
        let st = state.borrow();
        let Some(s) = st.surfaces.get(idx) else {
            return;
        };
        let mut captured_x = s.prev_x.clone();
        for (k, w) in &s.pill_widgets {
            if let Some(b) = w.compute_bounds(&s.window) {
                captured_x.insert(k.clone(), b.x() as f64);
            }
        }
        for lw in s.lamp_widgets.values() {
            lw.dispose();
        }
        (
            st.cfg.clone(),
            st.palette_rgba,
            st.lamps_cfg.clone(),
            st.frames.clone(),
            st.hypr.clone(),
            st.tray.clone(),
            st.tray_handle.clone(),
            Rc::clone(&st.shared_art),
            st.quiet_open,
            s.monitor_name.clone(),
            s.monitor_size,
            s.window.clone(),
            s.root_box.clone(),
            s.anim.clone(),
            captured_x,
        )
    };

    anim.clear_targets();
    anim.clear_ambient();
    let mut pill_widgets = HashMap::new();
    let mut lamp_widgets = HashMap::new();
    let mut quiet_controls = Vec::new();
    let mut ws_view = None;
    let mut window_label = None;
    let mut tray_box = None;
    let start = build_side(
        state,
        &cfg,
        &palette_rgba,
        &lamps_cfg,
        &frames,
        &hypr,
        &tray_snap,
        tray_handle.as_ref(),
        &shared_art,
        quiet_open,
        &cfg.layout.left,
        &mon_name,
        mon_size,
        &window,
        &anim,
        &mut pill_widgets,
        &mut lamp_widgets,
        &mut quiet_controls,
        &mut ws_view,
        &mut window_label,
        &mut tray_box,
    );
    let center = if cfg.layout.center.is_empty() {
        None
    } else {
        Some(build_side(
            state,
            &cfg,
            &palette_rgba,
            &lamps_cfg,
            &frames,
            &hypr,
            &tray_snap,
            tray_handle.as_ref(),
            &shared_art,
            quiet_open,
            &cfg.layout.center,
            &mon_name,
            mon_size,
            &window,
            &anim,
            &mut pill_widgets,
            &mut lamp_widgets,
            &mut quiet_controls,
            &mut ws_view,
            &mut window_label,
            &mut tray_box,
        ))
    };
    let end = build_side(
        state,
        &cfg,
        &palette_rgba,
        &lamps_cfg,
        &frames,
        &hypr,
        &tray_snap,
        tray_handle.as_ref(),
        &shared_art,
        quiet_open,
        &cfg.layout.right,
        &mon_name,
        mon_size,
        &window,
        &anim,
        &mut pill_widgets,
        &mut lamp_widgets,
        &mut quiet_controls,
        &mut ws_view,
        &mut window_label,
        &mut tray_box,
    );
    populate_root_box(&root_box, &start, center.as_ref(), &end, cfg.position);
    apply_overflow_budgets(&cfg, mon_size.0, &lamp_widgets, window_label.as_ref());
    seed_settled_highlights(&anim, &frames);
    if let Some(ws) = ws_view.as_ref() {
        ws.re_register_anim();
    }
    for lw in lamp_widgets.values() {
        lw.re_register_anim();
    }
    for (id, w) in &pill_widgets {
        if let (Some(&old_x), Some(b)) = (prev_x.get(id), w.compute_bounds(&window)) {
            anim.trigger_flip(id, old_x - b.x() as f64);
        }
    }
    let key = surface_structure_key(&cfg, &lamps_cfg, &frames, &mon_name, quiet_open);

    let mut st = state.borrow_mut();
    if let Some(slot) = st.surfaces.get_mut(idx) {
        slot.prev_x = prev_x;
        slot.pill_widgets = pill_widgets;
        slot.lamp_widgets = lamp_widgets;
        slot.quiet_controls = quiet_controls;
        slot.ws_view = ws_view;
        slot.window_label = window_label;
        slot.tray_box = tray_box;
        slot.structure_key = key;
    }
}

fn rerender_all(state: &Rc<RefCell<BarState>>) {
    let count = state.borrow().surfaces.len();
    for idx in 0..count {
        rebuild_surface_at(state, idx);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_side(
    state: &Rc<RefCell<BarState>>,
    cfg: &Config,
    palette_rgba: &PaletteRgba,
    lamps_cfg: &BTreeMap<String, LampConfig>,
    frames: &HashMap<String, LampFrame>,
    hypr: &WorkspaceSnapshot,
    tray_snap: &TraySnapshot,
    tray_handle: Option<&TrayHandle>,
    shared_art: &SharedArtCache,
    quiet_open: bool,
    entries: &[String],
    mon_name: &str,
    mon_size: (f64, f64),
    window: &gtk::ApplicationWindow,
    anim: &AnimClock,
    pill_widgets: &mut HashMap<String, gtk::Widget>,
    lamp_widgets: &mut HashMap<String, LampWidget>,
    quiet_controls: &mut Vec<(gtk::Revealer, gtk::DrawingArea, Rc<Cell<bool>>)>,
    ws_view_slot: &mut Option<WorkspaceView>,
    window_label_slot: &mut Option<gtk::Label>,
    tray_box_slot: &mut Option<gtk::Box>,
) -> gtk::Box {
    let side = gtk::Box::new(gtk::Orientation::Horizontal, cfg.spacing);
    side.set_valign(edge_align(cfg.position));

    for entry in entries {
        if cfg.is_hidden_on(mon_name, entry) {
            continue;
        }
        if let Some(members) = cfg.resolve_group(entry) {
            let group_name = entry.strip_prefix("group:").unwrap_or(entry);
            let pill = make_pill(cfg, 2);

            let mut quiet_widgets = Vec::new();
            for member in members {
                if cfg.is_hidden_on(mon_name, member) {
                    continue;
                }
                let Some(lcfg) = lamps_cfg.get(member) else {
                    continue;
                };
                let frame = frames.get(member);
                let is_quiet_slot = lcfg.quiet_in.as_deref() == Some(group_name)
                    && frame.is_none_or(|f| f.is_quiet(&lcfg.quiet_classes));
                let lw = build_lamp_widget(
                    state,
                    member,
                    lcfg,
                    frame,
                    cfg,
                    *palette_rgba,
                    mon_name,
                    mon_size,
                    window,
                    anim,
                    Rc::clone(shared_art),
                );
                let w = lw.widget();
                lamp_widgets.insert(member.clone(), lw);
                if is_quiet_slot {
                    quiet_widgets.push(w);
                } else {
                    pill.append(&w);
                }
            }

            if !quiet_widgets.is_empty() {
                let revealer = gtk::Revealer::new();
                revealer.set_transition_type(gtk::RevealerTransitionType::SlideLeft);
                revealer.set_transition_duration(260);
                let drawer_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
                drawer_box.set_margin_start(2);
                for qw in quiet_widgets {
                    drawer_box.append(&qw);
                }
                revealer.set_child(Some(&drawer_box));
                revealer.set_reveal_child(quiet_open);

                let open_cell = Rc::new(Cell::new(quiet_open));
                let chevron = gtk::DrawingArea::new();
                chevron.set_content_width(10);
                chevron.set_content_height((cfg.height - 8).clamp(24, 32));
                chevron.set_halign(gtk::Align::Center);
                chevron.set_valign(gtk::Align::Center);
                let (dr, dg, db, _) = palette_rgba.dim;
                let open_draw = Rc::clone(&open_cell);
                chevron.set_draw_func(move |_, cr, w, h| {
                    let cx = w as f64 * 0.5;
                    let cy = h as f64 * 0.5;
                    let half_w = 2.2;
                    let half_h = 4.2;
                    cr.set_source_rgba(dr, dg, db, 0.90);
                    cr.set_line_width(1.7);
                    cr.set_line_cap(cairo::LineCap::Round);
                    cr.set_line_join(cairo::LineJoin::Round);
                    if open_draw.get() {
                        cr.move_to(cx - half_w, cy - half_h);
                        cr.line_to(cx + half_w, cy);
                        cr.line_to(cx - half_w, cy + half_h);
                    } else {
                        cr.move_to(cx + half_w, cy - half_h);
                        cr.line_to(cx - half_w, cy);
                        cr.line_to(cx + half_w, cy + half_h);
                    }
                    let _ = cr.stroke();
                });

                let handle = gtk::Button::new();
                handle.set_child(Some(&chevron));
                handle.add_css_class("gantry-mod");
                handle.add_css_class("gantry-quiet-handle");
                handle.set_valign(gtk::Align::Center);
                handle.set_tooltip_text(Some("Quiet lamps"));
                let st_click = Rc::clone(state);
                handle.connect_clicked(move |_| {
                    let mut st = st_click.borrow_mut();
                    let next_open = !st.quiet_open;
                    st.quiet_open = next_open;
                    for s in &st.surfaces {
                        for (rev, chev, cell) in &s.quiet_controls {
                            rev.set_reveal_child(next_open);
                            cell.set(next_open);
                            chev.queue_draw();
                        }
                    }
                });
                quiet_controls.push((revealer.clone(), chevron, open_cell));
                let quiet_wrap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                quiet_wrap.append(&handle);
                quiet_wrap.append(&revealer);
                pill.append(&quiet_wrap);
            }

            if pill.first_child().is_some() {
                pill_widgets.insert(entry.clone(), pill.clone().upcast());
                side.append(&pill);
            }
            continue;
        }

        match entry.as_str() {
            "workspaces" => {
                let overlays = build_ws_overlays(frames);
                let view = WorkspaceView::new(
                    mon_name.to_owned(),
                    cfg.workspaces.style,
                    cfg.workspaces.ignore_workspaces.clone(),
                    *palette_rgba,
                    cfg.font.clone(),
                    cfg.workspaces.show_window_icons,
                    cfg.height,
                    hypr.clone(),
                    overlays,
                    anim.clone(),
                    Rc::new(compositor::focus_workspace),
                );
                let pill = make_pill(cfg, 0);
                pill.append(&view.widget());
                *ws_view_slot = Some(view);
                pill_widgets.insert("workspaces".into(), pill.clone().upcast());
                side.append(&pill);
            }
            "window" => {
                let pill = make_pill(cfg, 0);
                let lbl = gtk::Label::new(None);
                lbl.add_css_class("gantry-window");
                lbl.set_single_line_mode(true);
                lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                lbl.set_max_width_chars(48);
                pill.append(&lbl);
                let max_chars = window_char_budget(cfg, mon_size.0);
                update_window_label(&lbl, hypr, mon_name, max_chars);
                *window_label_slot = Some(lbl);
                pill_widgets.insert("window".into(), pill.clone().upcast());
                side.append(&pill);
            }
            "tray" => {
                let show_tray = cfg
                    .monitors
                    .get(mon_name)
                    .and_then(|m| m.show_tray)
                    .unwrap_or(true);
                if show_tray && let Some(handle) = tray_handle {
                    let pill = make_pill(cfg, 2);
                    populate_tray_pill(&pill, tray_snap, &cfg.tray, handle, cfg.height);
                    *tray_box_slot = Some(pill.clone());
                    pill_widgets.insert("tray".into(), pill.clone().upcast());
                    side.append(&pill);
                }
            }
            id => {
                let Some(lcfg) = lamps_cfg.get(id) else {
                    continue;
                };
                let frame = frames.get(id);
                if frame.is_some_and(LampFrame::is_hidden) {
                    continue;
                }
                let pill = make_pill(cfg, 0);
                let lw = build_lamp_widget(
                    state,
                    id,
                    lcfg,
                    frame,
                    cfg,
                    *palette_rgba,
                    mon_name,
                    mon_size,
                    window,
                    anim,
                    Rc::clone(shared_art),
                );
                let w = lw.widget();
                lamp_widgets.insert(id.to_owned(), lw);
                pill_widgets.insert(id.to_owned(), pill.clone().upcast());
                pill.append(&w);
                side.append(&pill);
            }
        }
    }

    let editing = state.borrow().editing;
    if editing {
        let edit_pill = make_pill(cfg, 4);
        let lbl = gtk::Label::new(Some("EDIT"));
        lbl.add_css_class("gantry-edit-badge");
        let save_b = gtk::Button::with_label("Save");
        save_b.add_css_class("gantry-mod");
        let done_b = gtk::Button::with_label("Done");
        done_b.add_css_class("gantry-mod");
        let st_save = Rc::clone(state);
        save_b.connect_clicked(move |_| {
            handle_edit_action(&st_save, EditAction::Save);
        });
        let st_done = Rc::clone(state);
        done_b.connect_clicked(move |_| {
            handle_edit_action(&st_done, EditAction::Done);
        });
        edit_pill.append(&lbl);
        edit_pill.append(&save_b);
        edit_pill.append(&done_b);
        if entries == cfg.layout.right.as_slice() {
            side.append(&edit_pill);
        }
    }

    side
}

fn build_ws_overlays(frames: &HashMap<String, LampFrame>) -> WorkspaceOverlays {
    let muted_workspaces = frames
        .get("points")
        .map(|f| parse_muted_workspaces(&f.tooltip))
        .unwrap_or_default();
    let mic_recording = frames.get("logbook").and_then(|f| {
        if f.has_class("recording") || f.has_class("dictating") {
            Some(true)
        } else if f.has_class("mic") || f.has_class("running") {
            Some(false)
        } else {
            None
        }
    });
    WorkspaceOverlays {
        muted_workspaces,
        mic_recording,
    }
}

fn parse_ws_style(s: &str) -> WorkspaceStyle {
    match s.trim().to_ascii_lowercase().as_str() {
        "rail" => WorkspaceStyle::Rail,
        "shapes" => WorkspaceStyle::Shapes,
        "blueprint" => WorkspaceStyle::Blueprint,
        "heat" => WorkspaceStyle::Heat,
        "text" => WorkspaceStyle::Text,
        _ => WorkspaceStyle::Tape,
    }
}

fn parse_lamp_style(s: &str) -> LampStyle {
    match s.trim().to_ascii_lowercase().as_str() {
        "waybar" => LampStyle::Waybar,
        "fresnel" => LampStyle::Fresnel,
        _ => LampStyle::Instruments,
    }
}

fn active_window_class_title(hypr: &WorkspaceSnapshot, mon_name: &str) -> Option<(String, String)> {
    let active_ws = hypr
        .monitors
        .iter()
        .find(|m| m.name == mon_name)
        .map(|m| m.active_workspace_id)?;
    if let Some(c) = hypr.clients.iter().find(|c| {
        Some(&c.address) == hypr.active_window_address.as_ref() && c.workspace_id == active_ws
    }) {
        return Some((c.class.clone(), c.title.clone()));
    }
    let ws = hypr.workspaces.iter().find(|w| w.id == active_ws)?;
    if ws.last_window_title.is_empty() {
        return None;
    }
    let cls = hypr
        .clients
        .iter()
        .find(|c| c.workspace_id == active_ws && c.title == ws.last_window_title)
        .map(|c| c.class.clone())
        .unwrap_or_default();
    Some((cls, ws.last_window_title.clone()))
}

fn toggle_edit(state: &Rc<RefCell<BarState>>) {
    {
        let mut st = state.borrow_mut();
        st.editing = !st.editing;
        for s in &st.surfaces {
            if st.editing {
                s.window.add_css_class("gantry-editing");
            } else {
                s.window.remove_css_class("gantry-editing");
            }
        }
    }
    rerender_all(state);
}

fn handle_edit_action(state: &Rc<RefCell<BarState>>, action: EditAction) {
    match action {
        EditAction::MoveLeft(id) => {
            edit::reorder_lamp(&mut state.borrow_mut().cfg, &id, -1);
            rerender_all(state);
        }
        EditAction::MoveRight(id) => {
            edit::reorder_lamp(&mut state.borrow_mut().cfg, &id, 1);
            rerender_all(state);
        }
        EditAction::ToggleQuiet(id) => {
            let mut st = state.borrow_mut();
            let lcfg = st.lamps_cfg.get(&id).cloned().unwrap_or_default();
            edit::toggle_quiet_park(&mut st.cfg, &lcfg, &id);
            let next_lamps = effective_lamps(&st.cfg);
            st.lamps_cfg = next_lamps;
            drop(st);
            rerender_all(state);
        }
        EditAction::ToggleShowValue(id) => {
            let mut st = state.borrow_mut();
            let current = st
                .lamps_cfg
                .get(&id)
                .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
            edit::toggle_show_value(&mut st.cfg, &id, current);
            let next_lamps = effective_lamps(&st.cfg);
            st.lamps_cfg = next_lamps;
            drop(st);
            rerender_all(state);
        }
        EditAction::SetWsStyle(style) => {
            {
                let mut st = state.borrow_mut();
                st.cfg.workspaces.style = style;
                st.track_heat
                    .store(style == WorkspaceStyle::Heat, Ordering::Relaxed);
            }
            rerender_all(state);
        }
        EditAction::SetLampStyle(style) => {
            state.borrow_mut().cfg.lamps.style = style;
            rerender_all(state);
        }
        EditAction::SetTheme(name) => {
            {
                let mut st = state.borrow_mut();
                if let Some(id) = bar_anchor::palette::ThemeId::parse(&name) {
                    let _ = bar_anchor::palette::apply_suite(id, true);
                    st.cfg.theme = "lamproom".into();
                } else {
                    st.cfg.theme = name;
                }
                refresh_palette(&mut st);
            }
            rerender_all(state);
        }
        EditAction::Save => {
            let cfg = state.borrow().cfg.clone();
            if let Err(e) = edit::save_config_atomic(&cfg) {
                eprintln!("gantry-bar: failed to save gantry.toml: {e}");
            }
        }
        EditAction::Done => {
            toggle_edit(state);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_lamp_widget(
    state: &Rc<RefCell<BarState>>,
    id: &str,
    lcfg: &LampConfig,
    frame: Option<&LampFrame>,
    cfg: &Config,
    palette: PaletteRgba,
    mon_name: &str,
    mon_size: (f64, f64),
    window: &gtk::ApplicationWindow,
    anim: &AnimClock,
    shared_art: SharedArtCache,
) -> LampWidget {
    let anchor_for: Rc<dyn Fn(&gtk::Widget) -> bar_anchor::Anchor> = Rc::new({
        let win_weak = window.downgrade();
        let mname = mon_name.to_owned();
        let pos = cfg.position;
        let inset = cfg.edge_margin();
        let left_margin = cfg.margins[3] as f64;
        let cfg_h = cfg.height;
        move |w: &gtk::Widget| {
            let (live_h, rect) = if let Some(win) = win_weak.upgrade() {
                let h = win.height().max(cfg_h) as f64;
                let r = w
                    .compute_bounds(&win)
                    .map(|b| WidgetRect {
                        x: b.x() as f64 + left_margin,
                        y: b.y() as f64,
                        width: b.width() as f64,
                        height: b.height() as f64,
                    })
                    .unwrap_or(WidgetRect {
                        x: left_margin,
                        y: 0.0,
                        width: w.width() as f64,
                        height: w.height() as f64,
                    });
                (h, r)
            } else {
                (
                    cfg_h as f64,
                    WidgetRect {
                        x: left_margin,
                        y: 0.0,
                        width: w.width() as f64,
                        height: w.height() as f64,
                    },
                )
            };
            let live_reserved = match pos {
                BarPosition::Top => [0.0, live_h + inset, 0.0, 0.0],
                BarPosition::Bottom => [0.0, 0.0, 0.0, live_h + inset],
            };
            build_anchor(
                Some(mname.clone()),
                pos,
                inset,
                rect,
                mon_size,
                live_reserved,
            )
        }
    });
    let lw = LampWidget::new(
        id.to_owned(),
        lcfg.clone(),
        frame.cloned(),
        palette,
        cfg.lamps.style,
        cfg.position,
        cfg.height,
        cfg.lamp_show_value(lcfg),
        anim.clone(),
        shared_art,
        Rc::clone(&anchor_for),
    );
    let btn = lw.button().clone();

    {
        let st_click = Rc::clone(state);
        let id_owned = id.to_owned();
        let cmd_opt = lcfg.on_click.clone();
        let anchor_fn = Rc::clone(&anchor_for);
        btn.connect_clicked(move |btn| {
            let edit_ctx = {
                let st = st_click.borrow();
                if st.editing {
                    let sum = st
                        .supervisor
                        .as_ref()
                        .and_then(|sup| sup.summary_of(&id_owned));
                    let fr = st.frames.get(&id_owned).cloned();
                    let parked = st
                        .lamps_cfg
                        .get(&id_owned)
                        .is_some_and(|l| l.quiet_in.is_some());
                    let sv = st
                        .lamps_cfg
                        .get(&id_owned)
                        .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
                    Some((sum, fr, parked, sv))
                } else {
                    None
                }
            };
            if let Some((summary, live_frame, is_parked, show_value)) = edit_ctx {
                let st_cb = Rc::clone(&st_click);
                edit::show_inspector_popover(
                    btn,
                    &id_owned,
                    summary.as_ref(),
                    live_frame.as_ref(),
                    is_parked,
                    show_value,
                    Rc::new(move |act| handle_edit_action(&st_cb, act)),
                );
                return;
            }
            if let Some(cmd) = &cmd_opt {
                let a = anchor_fn(btn.upcast_ref());
                match run_action(cmd, Some(&a), "gantry") {
                    Ok(Some(child)) => crate::reap_child(child),
                    Ok(None) => {}
                    Err(e) => eprintln!("gantry-bar: click action failed: {e}"),
                }
            }
        });
    }

    if lcfg.on_click_right.is_some() || lcfg.on_click_middle.is_some() {
        let right = lcfg.on_click_right.clone();
        let middle = lcfg.on_click_middle.clone();
        let anchor_fn = Rc::clone(&anchor_for);
        let gesture = gtk::GestureClick::new();
        gesture.set_button(0);
        gesture.connect_pressed(move |g, _, _, _| {
            let cmd = match g.current_button() {
                3 => right.as_deref(),
                2 => middle.as_deref(),
                _ => None,
            };
            if let Some(c) = cmd
                && let Some(w) = g.widget()
            {
                let a = anchor_fn(&w);
                if let Ok(Some(child)) = run_action(c, Some(&a), "gantry") {
                    crate::reap_child(child);
                }
            }
        });
        btn.add_controller(gesture);
    }

    if lcfg.on_scroll_up.is_some() || lcfg.on_scroll_down.is_some() {
        let up = lcfg.on_scroll_up.clone();
        let down = lcfg.on_scroll_down.clone();
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        scroll.connect_scroll(move |_, _, dy| {
            let cmd = if dy < 0.0 {
                up.as_deref()
            } else if dy > 0.0 {
                down.as_deref()
            } else {
                None
            };
            if let Some(c) = cmd
                && let Ok(Some(child)) = run_action(c, None, "gantry")
            {
                crate::reap_child(child);
            }
            glib::Propagation::Stop
        });
        btn.add_controller(scroll);
    }

    lw
}

fn update_window_label(lbl: &gtk::Label, hypr: &WorkspaceSnapshot, mon_name: &str, max_chars: i32) {
    let text = active_window_class_title(hypr, mon_name)
        .map(|(cls, title)| clamp_chars(&rewrite_window_title(&cls, &title), 52))
        .unwrap_or_default();
    if lbl.text().as_str() != text {
        lbl.set_text(&text);
    }
    lbl.set_max_width_chars(max_chars.max(0));
    if let Some(parent) = lbl.parent() {
        let vis = max_chars > 2 && !text.is_empty();
        if parent.is_visible() != vis {
            parent.set_visible(vis);
        }
    }
}

fn clamp_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

struct SocketCleanup(PathBuf);
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn start_ipc_server(tx: async_channel::Sender<Msg>) -> Option<SocketCleanup> {
    let path = socket_path()?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    let cleanup = SocketCleanup(path);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok()
                && let Ok(cmd) = serde_json::from_str::<IpcCommand>(line.trim())
            {
                if matches!(cmd, IpcCommand::SubscribeLamps) {
                    let mut writer = reader.into_inner();
                    let _ = writer.set_read_timeout(None);
                    let _ = writer.set_write_timeout(Some(Duration::from_millis(500)));
                    let Ok(ack) = serde_json::to_string(&Reply::Ok) else {
                        continue;
                    };
                    if writer.write_all(ack.as_bytes()).is_err()
                        || writer.write_all(b"\n").is_err()
                        || writer.flush().is_err()
                    {
                        continue;
                    }
                    let (sub_tx, sub_rx) = std::sync::mpsc::sync_channel::<Arc<str>>(256);
                    if tx.send_blocking(Msg::SubscribeLamps(sub_tx)).is_ok() {
                        std::thread::spawn(move || {
                            while let Ok(payload) = sub_rx.recv() {
                                if writer.write_all(payload.as_bytes()).is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    continue;
                }
                let (rtx, rrx) = std::sync::mpsc::channel();
                let _ = tx.send_blocking(Msg::Ipc(cmd, rtx));
                let reply = rrx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or_else(|_| Reply::Error {
                        message: "timeout".into(),
                    });
                let mut writer = reader.into_inner();
                if let Ok(json) = serde_json::to_string(&reply) {
                    let _ = writeln!(writer, "{json}");
                    let _ = writer.flush();
                }
            }
        }
    });
    Some(cleanup)
}

fn start_lamps_socket_server(tx: async_channel::Sender<Msg>) -> Option<SocketCleanup> {
    let path = lamps_socket_path()?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    let cleanup = SocketCleanup(path);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx_client = tx.clone();
            std::thread::spawn(move || {
                let reader = BufReader::new(stream);
                for line in reader.lines().map_while(std::result::Result::ok) {
                    if let Some((id, frame)) = parse_push_line(&line) {
                        let (rtx, _) = std::sync::mpsc::channel();
                        if tx_client
                            .send_blocking(Msg::Ipc(
                                IpcCommand::LampPush {
                                    id,
                                    frame: Box::new(frame),
                                },
                                rtx,
                            ))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            });
        }
    });
    Some(cleanup)
}

fn run_shoot(state: &Rc<RefCell<BarState>>, out_path: PathBuf) {
    let (app, cfg, palette_rgba, lamps_cfg, frames, hypr, shared_art) = {
        let st = state.borrow();
        (
            st.app.clone(),
            st.cfg.clone(),
            st.palette_rgba,
            st.lamps_cfg.clone(),
            st.frames.clone(),
            st.hypr.clone(),
            Rc::clone(&st.shared_art),
        )
    };

    let window = gtk::ApplicationWindow::builder()
        .application(&app)
        .title("gantry-shoot")
        .default_width(1440)
        .default_height(cfg.height + 24)
        .build();
    window.add_css_class("gantry-bar");

    let bg_provider = gtk::CssProvider::new();
    bg_provider.load_from_string(".gantry-shoot-bg { background: #15181c; padding: 12px; }");
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &bg_provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
        );
    }
    let backdrop = gtk::Box::new(gtk::Orientation::Vertical, 0);
    backdrop.add_css_class("gantry-shoot-bg");
    backdrop.set_valign(gtk::Align::Center);

    let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    root.set_hexpand(true);
    root.set_size_request(1440, cfg.height);
    root.set_valign(edge_align(cfg.position));
    root.set_overflow(gtk::Overflow::Hidden);

    let mon_size = (1440.0, 720.0);
    let shoot_anim = AnimClock::new();
    let mut shoot_widgets = HashMap::new();
    let mut shoot_lamps = HashMap::new();
    let mut shoot_quiet = Vec::new();
    let mut shoot_ws = None;
    let mut shoot_wl = None;
    let mut shoot_tray_box = None;
    let shoot_tray = TraySnapshot {
        items: vec![],
        steam_running: true,
    };
    let shoot_tray_handle = TrayHandle::inert();
    let start = build_side(
        state,
        &cfg,
        &palette_rgba,
        &lamps_cfg,
        &frames,
        &hypr,
        &shoot_tray,
        Some(&shoot_tray_handle),
        &shared_art,
        false,
        &cfg.layout.left,
        "DP-3",
        mon_size,
        &window,
        &shoot_anim,
        &mut shoot_widgets,
        &mut shoot_lamps,
        &mut shoot_quiet,
        &mut shoot_ws,
        &mut shoot_wl,
        &mut shoot_tray_box,
    );
    let center = if cfg.layout.center.is_empty() {
        None
    } else {
        Some(build_side(
            state,
            &cfg,
            &palette_rgba,
            &lamps_cfg,
            &frames,
            &hypr,
            &shoot_tray,
            Some(&shoot_tray_handle),
            &shared_art,
            false,
            &cfg.layout.center,
            "DP-3",
            mon_size,
            &window,
            &shoot_anim,
            &mut shoot_widgets,
            &mut shoot_lamps,
            &mut shoot_quiet,
            &mut shoot_ws,
            &mut shoot_wl,
            &mut shoot_tray_box,
        ))
    };
    let end = build_side(
        state,
        &cfg,
        &palette_rgba,
        &lamps_cfg,
        &frames,
        &hypr,
        &shoot_tray,
        Some(&shoot_tray_handle),
        &shared_art,
        false,
        &cfg.layout.right,
        "DP-3",
        mon_size,
        &window,
        &shoot_anim,
        &mut shoot_widgets,
        &mut shoot_lamps,
        &mut shoot_quiet,
        &mut shoot_ws,
        &mut shoot_wl,
        &mut shoot_tray_box,
    );
    populate_root_box(&root, &start, center.as_ref(), &end, cfg.position);
    apply_overflow_budgets(&cfg, mon_size.0, &shoot_lamps, shoot_wl.as_ref());
    seed_settled_highlights(&shoot_anim, &frames);
    backdrop.append(&root);
    window.set_child(Some(&backdrop));
    window.present();

    let max_h = cfg.height;
    let app_quit = app.clone();
    let root_chk = root.clone();
    let start_chk = start.clone();
    let end_chk = end.clone();
    glib::timeout_add_local_once(Duration::from_millis(300), move || {
        let rw = root_chk.width();
        let rh = root_chk.height();
        if rh > max_h || rw > 1440 {
            eprintln!(
                "gantry-bar --shoot geometry assertion failed: root={rw}x{rh} (expected <=1440 x <={max_h})"
            );
            std::process::exit(1);
        }
        if start_chk.compute_expand(gtk::Orientation::Horizontal)
            || end_chk.compute_expand(gtk::Orientation::Horizontal)
        {
            eprintln!(
                "gantry-bar --shoot expand assertion failed: start_hexp={} end_hexp={}",
                start_chk.compute_expand(gtk::Orientation::Horizontal),
                end_chk.compute_expand(gtk::Orientation::Horizontal)
            );
            std::process::exit(1);
        }
        for (id, lw) in &shoot_lamps {
            let w = lw.widget();
            let hexp = w.compute_expand(gtk::Orientation::Horizontal);
            let vexp = w.compute_expand(gtk::Orientation::Vertical);
            if hexp || vexp {
                eprintln!(
                    "gantry-bar --shoot lamp expand assertion failed: {id} hexp={hexp} vexp={vexp}"
                );
                std::process::exit(1);
            }
        }
        let res = save_widget_png(&backdrop, &window, &out_path);
        for lw in shoot_lamps.values() {
            lw.dispose();
        }
        if let Err(e) = res {
            eprintln!("gantry-bar --shoot failed: {e}");
            std::process::exit(1);
        }
        window.close();
        app_quit.quit();
    });
}

fn save_widget_png(
    widget: &impl IsA<gtk::Widget>,
    window: &gtk::ApplicationWindow,
    out_path: &PathBuf,
) -> Result<()> {
    let w = widget.width().max(1) as f64;
    let h = widget.height().max(1) as f64;
    let paintable = gtk::WidgetPaintable::new(Some(widget));
    let snapshot = gtk::Snapshot::new();
    paintable.snapshot(&snapshot, w, h);
    let node = snapshot
        .to_node()
        .ok_or_else(|| anyhow::anyhow!("empty render node"))?;
    let renderer = window
        .renderer()
        .ok_or_else(|| anyhow::anyhow!("window has no GSK renderer"))?;
    let bounds = graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
    let texture = renderer.render_texture(&node, Some(&bounds));
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    texture.save_to_png(out_path)?;
    Ok(())
}

fn shrink_priority(cfg: &Config, key: &str, fallback: u32) -> u32 {
    cfg.overflow
        .shrink
        .iter()
        .position(|s| {
            s == key
                || (key == "tannoy" && s == "tannoy.text")
                || (key == "timetable" && s == "timetable.event")
        })
        .map_or(fallback, |idx| (idx as u32 + 1) * 10)
}

fn compute_flex_char_budgets(
    cfg: &Config,
    mon_w: f64,
    fixed_estimate_px: f64,
) -> HashMap<&'static str, i32> {
    let available = (mon_w - (cfg.margins[1] + cfg.margins[3]) as f64).max(200.0);
    let flex_budget = (available - fixed_estimate_px).max(160.0);
    let slots = vec![
        OverflowSlot {
            id: "window".into(),
            min_w: 0.0,
            pref_w: 440.0,
            priority: shrink_priority(cfg, "window", 10),
        },
        OverflowSlot {
            id: "tannoy".into(),
            min_w: 110.0,
            pref_w: 360.0,
            priority: shrink_priority(cfg, "tannoy", 20),
        },
        OverflowSlot {
            id: "timetable".into(),
            min_w: 165.0,
            pref_w: 320.0,
            priority: shrink_priority(cfg, "timetable", 30),
        },
    ];
    let widths = solve_widths(flex_budget, &slots);
    let char_px = (cfg.font_size.max(9) as f64 * 0.62).max(6.0);
    let mut out = HashMap::new();
    for (slot, w) in slots.into_iter().zip(widths) {
        let chars = (w / char_px).floor() as i32;
        match slot.id.as_str() {
            "window" => {
                out.insert("window", chars.clamp(0, 52));
            }
            "tannoy" => {
                out.insert("tannoy", chars.clamp(12, 42));
            }
            "timetable" => {
                out.insert("timetable", chars.clamp(18, 44));
            }
            _ => {}
        }
    }
    out
}

fn window_char_budget(cfg: &Config, mon_w: f64) -> i32 {
    let fixed_estimate_px = if mon_w >= 2000.0 { 1120.0 } else { 940.0 };
    compute_flex_char_budgets(cfg, mon_w, fixed_estimate_px)
        .get("window")
        .copied()
        .unwrap_or(48)
}

fn apply_overflow_budgets(
    cfg: &Config,
    mon_w: f64,
    lamp_widgets: &HashMap<String, LampWidget>,
    window_label: Option<&gtk::Label>,
) {
    // Conservative fixed-module footprint (launcher + workspaces + groups + tray + spacing).
    let fixed_estimate_px = if mon_w >= 2000.0 { 1120.0 } else { 940.0 };
    let budgets = compute_flex_char_budgets(cfg, mon_w, fixed_estimate_px);
    if let Some(lbl) = window_label {
        let chars = budgets.get("window").copied().unwrap_or(48);
        lbl.set_max_width_chars(chars.max(0));
        if let Some(parent) = lbl.parent() {
            parent.set_visible(chars > 2 && !lbl.text().is_empty());
        }
    }
    if let Some(lw) = lamp_widgets.get("tannoy") {
        lw.set_overflow_max_chars(budgets.get("tannoy").copied());
    }
    if let Some(lw) = lamp_widgets.get("timetable") {
        lw.set_overflow_max_chars(budgets.get("timetable").copied());
    }
}

fn write_demo_art() -> Option<PathBuf> {
    let path = std::env::temp_dir().join("gantry-demo-art.png");
    let (w, h) = (160i32, 90i32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - 80.0;
            let dy = y as f64 - 45.0;
            if dx * dx + dy * dy <= 26.0 * 26.0 {
                rgba.extend_from_slice(&[235, 203, 139, 255]);
            } else {
                let b = (115 + (y * 30 / h)) as u8;
                rgba.extend_from_slice(&[61, 87, b, 255]);
            }
        }
    }
    let tex = gdk::MemoryTexture::new(
        w,
        h,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(rgba),
        (w * 4) as usize,
    );
    tex.save_to_png(&path).ok()?;
    Some(path)
}

fn demo_frames() -> HashMap<String, LampFrame> {
    let mk = |text: &str, class: &str, tooltip: &str| LampFrame {
        text: text.into(),
        class: ClassField::One(class.into()),
        tooltip: tooltip.into(),
        ..Default::default()
    };
    let tannoy_text = match write_demo_art() {
        Some(p) => format!("\0icon\x1f{}\nMarlow Fen - Paper Lanterns", p.display()),
        None => "Marlow Fen - Paper Lanterns".into(),
    };
    let mut m = HashMap::new();
    m.insert(
        "tannoy".into(),
        LampFrame {
            text: tannoy_text,
            class: ClassField::One("playing progress-66".into()),
            tooltip: "Spotify".into(),
            progress: Some(0.66),
            ..Default::default()
        },
    );
    m.insert(
        "roundhouse".into(),
        LampFrame {
            text: "●".into(),
            class: ClassField::One("calm".into()),
            tooltip: "FROSTYARCH calm · 54/95 C".into(),
            rings: vec![0.28, 0.44, 0.36],
            ..Default::default()
        },
    );
    m.insert(
        "switchyard".into(),
        LampFrame {
            text: "◆".into(),
            class: ClassField::One("building".into()),
            tooltip: "dxt: skill-clips (rime)".into(),
            aspect: Some("amber".into()),
            steps: vec![0.9, 0.65, 0.4],
            ..Default::default()
        },
    );
    m.insert("waybill".into(), mk("▤ 1", "needs-you", "1 open decision"));
    m.insert(
        "broker".into(),
        LampFrame {
            text: "◈".into(),
            class: ClassField::One("held".into()),
            tooltip: "2 active grants".into(),
            grants: vec![0.72],
            ..Default::default()
        },
    );
    m.insert("tablet".into(), mk("◇", "held", "VPN probe ok"));
    m.insert(
        "logbook".into(),
        LampFrame {
            text: "◉ 00:14:22".into(),
            class: ClassField::One("recording meeting".into()),
            tooltip: "Recording Athena Cutover Sync · 2 marks".into(),
            elapsed: Some(862),
            levels: vec![0.4, 0.85, 0.6, 0.9, 0.45],
            marks: vec![0.28, 0.72],
            marks_count: Some(2),
            actions: vec![
                LampAction {
                    id: "mark".into(),
                    icon: "flag".into(),
                    label: Some("2".into()),
                    tooltip: Some("Drop quick mark".into()),
                    cmd: "logbook mark".into(),
                    tone: None,
                },
                LampAction {
                    id: "note".into(),
                    icon: "note".into(),
                    label: None,
                    tooltip: Some("Drop mark with note".into()),
                    cmd: "logbook mark --prompt".into(),
                    tone: None,
                },
                LampAction {
                    id: "stop".into(),
                    icon: "stop".into(),
                    label: None,
                    tooltip: Some("Stop meeting recording".into()),
                    cmd: "logbook stop meeting".into(),
                    tone: Some("red".into()),
                },
            ],
            ..Default::default()
        },
    );
    m.insert(
        "tender".into(),
        LampFrame {
            text: "✦".into(),
            class: ClassField::One("api-active".into()),
            tooltip: "$14/$100 Prepay".into(),
            tanks: vec![
                Tank {
                    label: "AG".into(),
                    fill: 0.86,
                    status: None,
                },
                Tank {
                    label: "EL".into(),
                    fill: 0.04,
                    status: Some("out".into()),
                },
                Tank {
                    label: "SU".into(),
                    fill: 0.87,
                    status: None,
                },
                Tank {
                    label: "ME".into(),
                    fill: 0.22,
                    status: None,
                },
            ],
            ..Default::default()
        },
    );
    m.insert(
        "points".into(),
        LampFrame {
            text: "◁ Desk 50%".into(),
            class: ClassField::One("frost".into()),
            tooltip: "Desk speakers 50%\nMuted workspaces: 10".into(),
            vol: Some(0.50),
            ..Default::default()
        },
    );
    m.insert(
        "coupler".into(),
        LampFrame {
            text: "▫ 85%".into(),
            class: ClassField::One("quiet".into()),
            tooltip: "MX Master 3S 85%\nKey lights on".into(),
            bat: Some(0.85),
            kelvin: Some(4200),
            ..Default::default()
        },
    );
    m.insert("telegraph".into(), mk("◔ 2", "frost", "2 unread"));
    m.insert("lineside".into(), mk("▣ 3", "quiet", "3 shots today"));
    m.insert("layover".into(), mk("☾", "armed", "armed"));
    m.insert("daypress".into(), mk("❧", "armed", "Nord plate active"));
    m.insert("concourse".into(), mk("▤", "recording", "clipboard active"));
    m.insert(
        "timetable".into(),
        LampFrame {
            text: "<span color='#B48EAD'>19:16</span>  Standup 7m".into(),
            class: ClassField::One("soon".into()),
            tooltip: "Next meeting in 7m".into(),
            strip: Some(DayStrip {
                now: 0.56,
                events: vec![[0.12, 0.22], [0.34, 0.44], [0.78, 0.86]],
                next: Some([0.60, 0.72]),
                focus: None,
            }),
            ..Default::default()
        },
    );
    m
}

fn demo_snapshot() -> WorkspaceSnapshot {
    use gantry_core::workspace::{MonitorInfo, WorkspaceInfo};
    let mut heat = BTreeMap::new();
    heat.insert(1, 0.36);
    heat.insert(4, 0.92);
    heat.insert(5, 0.48);
    heat.insert(6, 0.25);
    heat.insert(10, 0.62);
    WorkspaceSnapshot {
        monitors: vec![MonitorInfo {
            name: "DP-3".into(),
            x: 0.0,
            y: 0.0,
            width: 2560.0,
            height: 1440.0,
            scale: 1.0,
            reserved: [0.0, 0.0, 0.0, 40.0],
            active_workspace_id: 4,
            focused: true,
        }],
        workspaces: vec![
            WorkspaceInfo {
                id: 1,
                name: "1".into(),
                monitor: "DP-3".into(),
                windows: 1,
                active: false,
                urgent: false,
                has_fullscreen: false,
                last_window_title: "Docs - Google Chrome".into(),
                tiled_layout: "scrolling".into(),
            },
            WorkspaceInfo {
                id: 4,
                name: "4".into(),
                monitor: "DP-3".into(),
                windows: 3,
                active: true,
                urgent: false,
                has_fullscreen: false,
                last_window_title: "~/Sites/gantry".into(),
                tiled_layout: "scrolling".into(),
            },
            WorkspaceInfo {
                id: 5,
                name: "5".into(),
                monitor: "DP-3".into(),
                windows: 2,
                active: false,
                urgent: false,
                has_fullscreen: false,
                last_window_title: "notes".into(),
                tiled_layout: "scrolling".into(),
            },
            WorkspaceInfo {
                id: 6,
                name: "6".into(),
                monitor: "DP-3".into(),
                windows: 1,
                active: false,
                urgent: false,
                has_fullscreen: false,
                last_window_title: "Waybill".into(),
                tiled_layout: "scrolling".into(),
            },
            WorkspaceInfo {
                id: 10,
                name: "10".into(),
                monitor: "DP-3".into(),
                windows: 1,
                active: false,
                urgent: false,
                has_fullscreen: false,
                last_window_title: "Godot".into(),
                tiled_layout: "scrolling".into(),
            },
        ],
        clients: vec![
            ClientInfo {
                address: "0x1".into(),
                workspace_id: 1,
                monitor_id: 0,
                class: "google-chrome".into(),
                title: "Docs - Google Chrome".into(),
                x: 0.0,
                y: 0.0,
                width: 2560.0,
                height: 1400.0,
                floating: false,
                visible: true,
            },
            ClientInfo {
                address: "0x2".into(),
                workspace_id: 4,
                monitor_id: 0,
                class: "com.t3tools.T3Code".into(),
                title: "T3 Code".into(),
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 1400.0,
                floating: false,
                visible: true,
            },
            ClientInfo {
                address: "0x3".into(),
                workspace_id: 4,
                monitor_id: 0,
                class: "neovide".into(),
                title: "~/Sites/gantry".into(),
                x: 1280.0,
                y: 0.0,
                width: 1280.0,
                height: 1400.0,
                floating: false,
                visible: true,
            },
            ClientInfo {
                address: "0x4".into(),
                workspace_id: 4,
                monitor_id: 0,
                class: "kitty".into(),
                title: "sh".into(),
                x: 2560.0,
                y: 0.0,
                width: 853.0,
                height: 1400.0,
                floating: false,
                visible: false,
            },
            ClientInfo {
                address: "0x5".into(),
                workspace_id: 5,
                monitor_id: 0,
                class: "neovide".into(),
                title: "notes".into(),
                x: 0.0,
                y: 0.0,
                width: 1706.0,
                height: 1400.0,
                floating: false,
                visible: true,
            },
            ClientInfo {
                address: "0x6".into(),
                workspace_id: 5,
                monitor_id: 0,
                class: "slack".into(),
                title: "#eng - Slack".into(),
                x: 1706.0,
                y: 0.0,
                width: 854.0,
                height: 1400.0,
                floating: false,
                visible: true,
            },
            ClientInfo {
                address: "0x7".into(),
                workspace_id: 10,
                monitor_id: 0,
                class: "godot".into(),
                title: "Godot".into(),
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 1400.0,
                floating: false,
                visible: false,
            },
        ],
        urgent_addresses: vec![],
        active_window_address: Some("0x3".into()),
        active_window_title: Some("~/Sites/gantry".into()),
        active_window_class: Some("neovide".into()),
        heat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_budgets_shrink_window_first_and_fit_monitor() {
        let cfg = Config::default();
        let wide = compute_flex_char_budgets(&cfg, 2560.0, 1120.0);
        assert_eq!(wide["window"], 47);
        assert_eq!(wide["tannoy"], 38);
        assert_eq!(wide["timetable"], 34);

        let narrow = compute_flex_char_budgets(&cfg, 1366.0, 940.0);
        assert_eq!(narrow["window"], 0);
        assert!(narrow["tannoy"] < wide["tannoy"]);
        assert!(narrow["timetable"] >= 18);

        let char_px = cfg.font_size as f64 * 0.62;
        let used_narrow = 940.0
            + (narrow["window"] as f64 + narrow["tannoy"] as f64 + narrow["timetable"] as f64)
                * char_px;
        let avail_narrow = 1366.0 - (cfg.margins[1] + cfg.margins[3]) as f64;
        assert!(used_narrow <= avail_narrow + 1.0);
    }

    #[test]
    fn highlight_transitions_cover_startup_escalation_count_and_drain() {
        assert_eq!(
            classify_highlight_transition(None, None, None),
            HighlightTransition::None
        );
        assert_eq!(
            classify_highlight_transition(None, Some(LampTone::Yellow), Some("8")),
            HighlightTransition::Animate(Some(LampTone::Yellow), true)
        );
        assert_eq!(
            classify_highlight_transition(
                Some(&(Some(LampTone::Yellow), Some("8".into()))),
                Some(LampTone::Yellow),
                Some("8")
            ),
            HighlightTransition::None
        );
        assert_eq!(
            classify_highlight_transition(
                Some(&(Some(LampTone::Yellow), Some("8".into()))),
                Some(LampTone::Yellow),
                Some("9")
            ),
            HighlightTransition::Animate(Some(LampTone::Yellow), true)
        );
        assert_eq!(
            classify_highlight_transition(
                Some(&(Some(LampTone::Yellow), Some("8".into()))),
                Some(LampTone::Red),
                Some("8")
            ),
            HighlightTransition::Animate(Some(LampTone::Red), true)
        );
        assert_eq!(
            classify_highlight_transition(
                Some(&(Some(LampTone::Red), Some("8".into()))),
                Some(LampTone::Yellow),
                Some("8")
            ),
            HighlightTransition::Animate(Some(LampTone::Yellow), false)
        );
        assert_eq!(
            classify_highlight_transition(Some(&(Some(LampTone::Red), None)), None, None),
            HighlightTransition::Animate(None, false)
        );
    }
}
