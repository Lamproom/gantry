//! Multi-monitor GTK4 layer-shell bar host with native quiet promotion,
//! exact `bar-anchor` click-rect handoff, control socket and `--shoot` mode.

use crate::anim::AnimClock;
use anyhow::Result;
use gantry::runner::{LampEvent, Supervisor, run_action};
use gantry_core::anchor::{WidgetRect, build_anchor};
use gantry_core::config::{BarForm, BarPosition, Config, LampConfig};
use gantry_core::discover::effective_lamps;
use gantry_core::ipc::{Command as IpcCommand, Reply, StatusSnapshot, socket_path};
use gantry_core::protocol::{ClassField, LampFrame, LampTone};
use gantry_core::theme::Palette;
use gantry_core::workspace::{
    WorkspaceSnapshot, parse_hypr_clients, parse_hypr_monitors, parse_hypr_workspaces,
};
use gtk::prelude::*;
use gtk::{gdk, glib, graphene};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct BarOptions {
    pub shoot: Option<PathBuf>,
    pub demo: bool,
    pub theme_override: Option<String>,
    pub form_override: Option<String>,
}

enum Msg {
    Lamp(Box<LampEvent>),
    Hypr(WorkspaceSnapshot),
    Ipc(IpcCommand, std::sync::mpsc::Sender<Reply>),
    ReloadConfig,
    MonitorsChanged,
    Quit,
}

struct SurfaceSlot {
    monitor_name: String,
    monitor_size: (f64, f64),
    reserved: [f64; 4],
    window: gtk::ApplicationWindow,
    root_box: gtk::CenterBox,
    anim: AnimClock,
    prev_x: HashMap<String, f64>,
    pill_widgets: HashMap<String, gtk::Widget>,
}

struct BarState {
    cfg: Config,
    lamps_cfg: BTreeMap<String, LampConfig>,
    frames: HashMap<String, LampFrame>,
    prev_tones: HashMap<String, LampTone>,
    hypr: WorkspaceSnapshot,
    quiet_open: bool,
    visible: bool,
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

    let lamps_cfg = effective_lamps(&cfg);
    let palette = Palette::resolve(&cfg.theme);
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&palette.to_css(&cfg));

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
        lamps_cfg,
        frames,
        prev_tones: HashMap::new(),
        hypr,
        quiet_open: false,
        visible: true,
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

    // Start Hyprland polling on a light background thread (T7 switches to socket2 events).
    start_hypr_poll(tx.clone());

    // Start Unix control socket for status / reload / theme / toggle.
    let sock_guard = start_ipc_server(tx.clone());

    // Watch gantry.toml for live reloads via bar-anchor's stow-safe watcher.
    let watch_tx = tx.clone();
    let watchers = cfg_path
        .map(|p| {
            bar_anchor::boot::watch_files([p], move || {
                let _ = watch_tx.send_blocking(Msg::ReloadConfig);
            })
        })
        .unwrap_or_default();

    // Clean exit on SIGTERM / SIGINT so child lamp processes shut down cleanly.
    let term_tx = tx.clone();
    bar_anchor::boot::on_terminate(move || {
        let _ = term_tx.send_blocking(Msg::Quit);
    });

    let st_loop = Rc::clone(&state);
    glib::spawn_future_local(async move {
        let _keep_watchers = watchers;
        let _keep_sock = sock_guard;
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

fn handle_msg(state: &Rc<RefCell<BarState>>, msg: Msg) {
    match msg {
        Msg::Lamp(ev) => {
            let escalated = {
                let mut st = state.borrow_mut();
                let next_tone = ev.frame.tone();
                let prev = st.prev_tones.insert(ev.id.clone(), next_tone);
                let up = prev.is_some_and(|p| {
                    tone_severity(next_tone) > tone_severity(p) && tone_severity(next_tone) >= 3
                });
                st.frames.insert(ev.id.clone(), ev.frame);
                if up { Some(ev.id) } else { None }
            };
            if let Some(id) = escalated {
                let st = state.borrow();
                for s in &st.surfaces {
                    s.anim.trigger_nudge(&id);
                }
            }
            rerender_all(state);
        }
        Msg::Hypr(snap) => {
            {
                let mut st = state.borrow_mut();
                if st.hypr == snap {
                    return;
                }
                st.hypr = snap;
            }
            rerender_all(state);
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
                        st.cfg.theme = name;
                        let pal = Palette::resolve(&st.cfg.theme);
                        st.provider.load_from_string(&pal.to_css(&st.cfg));
                    }
                    rerender_all(state);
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
                    {
                        let mut st = state.borrow_mut();
                        st.frames.insert(id, *frame);
                    }
                    rerender_all(state);
                    Reply::Ok
                }
                IpcCommand::Status => {
                    let st = state.borrow();
                    let lamps = st
                        .supervisor
                        .as_ref()
                        .map(Supervisor::summaries)
                        .unwrap_or_default();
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
            st.supervisor.take();
            for s in st.surfaces.drain(..) {
                s.anim.detach();
                s.window.close();
            }
            if let Some(p) = socket_path() {
                let _ = std::fs::remove_file(p);
            }
            st.app.quit();
        }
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
        let next_lamps = effective_lamps(&cfg);
        if let Some(sup) = st.supervisor.as_mut() {
            sup.reconcile(&next_lamps);
        }
        let pal = Palette::resolve(&cfg.theme);
        st.provider.load_from_string(&pal.to_css(&cfg));
        st.cfg = cfg;
        st.lamps_cfg = next_lamps;
    }
    rerender_all(state);
}

fn rebuild_surfaces(state: &Rc<RefCell<BarState>>) {
    {
        let mut st = state.borrow_mut();
        for s in st.surfaces.drain(..) {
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
            .resizable(false)
            .build();
        window.add_css_class("gantry-bar");
        window.init_layer_shell();
        window.set_layer(Layer::Top);
        window.set_namespace(Some("gantry"));
        window.set_monitor(Some(&mon));
        window.set_anchor(LsEdge::Left, true);
        window.set_anchor(LsEdge::Right, true);
        match cfg.position {
            BarPosition::Top => window.set_anchor(LsEdge::Top, true),
            BarPosition::Bottom => window.set_anchor(LsEdge::Bottom, true),
        }
        window.set_margin(LsEdge::Top, cfg.margins[0]);
        window.set_margin(LsEdge::Right, cfg.margins[1]);
        window.set_margin(LsEdge::Bottom, cfg.margins[2]);
        window.set_margin(LsEdge::Left, cfg.margins[3]);
        window.auto_exclusive_zone_enable();

        let root_box = gtk::CenterBox::new();
        root_box.set_hexpand(true);
        root_box.set_height_request(cfg.height);
        window.set_child(Some(&root_box));
        window.present();

        let anim = AnimClock::new();
        anim.attach(&root_box);

        let reserved = match cfg.position {
            BarPosition::Top => [0.0, (cfg.height + cfg.margins[0]) as f64, 0.0, 0.0],
            BarPosition::Bottom => [0.0, 0.0, 0.0, (cfg.height + cfg.margins[2]) as f64],
        };
        slots.push(SurfaceSlot {
            monitor_name: mon_name,
            monitor_size: mon_size,
            reserved,
            window,
            root_box,
            anim,
            prev_x: HashMap::new(),
            pill_widgets: HashMap::new(),
        });
    }

    state.borrow_mut().surfaces = slots;
    rerender_all(state);
}

fn rerender_all(state: &Rc<RefCell<BarState>>) {
    let st = state.borrow();
    let cfg = st.cfg.clone();
    let lamps_cfg = st.lamps_cfg.clone();
    let frames = st.frames.clone();
    let hypr = st.hypr.clone();
    let quiet_open = st.quiet_open;
    let surfaces: Vec<_> = st
        .surfaces
        .iter()
        .map(|s| {
            let mut captured_x = s.prev_x.clone();
            for (k, w) in &s.pill_widgets {
                if let Some(b) = w.compute_bounds(&s.window) {
                    captured_x.insert(k.clone(), b.x() as f64);
                }
            }
            (
                s.monitor_name.clone(),
                s.monitor_size,
                s.reserved,
                s.window.clone(),
                s.root_box.clone(),
                s.anim.clone(),
                captured_x,
            )
        })
        .collect();
    drop(st);

    let mut next_maps = Vec::with_capacity(surfaces.len());
    for (mon_name, mon_size, reserved, window, root_box, anim, prev_x) in surfaces {
        anim.clear_targets();
        let mut pill_widgets = HashMap::new();
        let start = build_side(
            state,
            &cfg,
            &lamps_cfg,
            &frames,
            &hypr,
            quiet_open,
            &cfg.layout.left,
            &mon_name,
            mon_size,
            reserved,
            &window,
            &anim,
            &mut pill_widgets,
        );
        let center = if cfg.layout.center.is_empty() {
            None
        } else {
            Some(build_side(
                state,
                &cfg,
                &lamps_cfg,
                &frames,
                &hypr,
                quiet_open,
                &cfg.layout.center,
                &mon_name,
                mon_size,
                reserved,
                &window,
                &anim,
                &mut pill_widgets,
            ))
        };
        let end = build_side(
            state,
            &cfg,
            &lamps_cfg,
            &frames,
            &hypr,
            quiet_open,
            &cfg.layout.right,
            &mon_name,
            mon_size,
            reserved,
            &window,
            &anim,
            &mut pill_widgets,
        );
        root_box.set_start_widget(Some(&start));
        root_box.set_center_widget(center.as_ref());
        root_box.set_end_widget(Some(&end));
        for (id, w) in &pill_widgets {
            if let (Some(&old_x), Some(b)) = (prev_x.get(id), w.compute_bounds(&window)) {
                anim.trigger_flip(id, old_x - b.x() as f64);
            }
        }
        next_maps.push((prev_x, pill_widgets));
    }
    let mut st = state.borrow_mut();
    for (slot, (px, pw)) in st.surfaces.iter_mut().zip(next_maps) {
        slot.prev_x = px;
        slot.pill_widgets = pw;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_side(
    state: &Rc<RefCell<BarState>>,
    cfg: &Config,
    lamps_cfg: &BTreeMap<String, LampConfig>,
    frames: &HashMap<String, LampFrame>,
    hypr: &WorkspaceSnapshot,
    quiet_open: bool,
    entries: &[String],
    mon_name: &str,
    mon_size: (f64, f64),
    reserved: [f64; 4],
    window: &gtk::ApplicationWindow,
    anim: &AnimClock,
    pill_widgets: &mut HashMap<String, gtk::Widget>,
) -> gtk::Box {
    let side = gtk::Box::new(gtk::Orientation::Horizontal, cfg.spacing);
    side.set_valign(gtk::Align::Center);

    for entry in entries {
        if cfg.is_hidden_on(mon_name, entry) {
            continue;
        }
        if let Some(members) = cfg.resolve_group(entry) {
            let group_name = entry.strip_prefix("group:").unwrap_or(entry);
            let pill = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            pill.add_css_class("gantry-pill");
            pill.set_valign(gtk::Align::Center);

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
                let w = build_lamp_widget(
                    member, lcfg, frame, cfg, mon_name, mon_size, reserved, window,
                );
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
                for qw in quiet_widgets {
                    drawer_box.append(&qw);
                }
                revealer.set_child(Some(&drawer_box));
                revealer.set_reveal_child(quiet_open);

                let handle = gtk::Button::with_label(if quiet_open { ">" } else { "<" });
                handle.add_css_class("gantry-mod");
                handle.add_css_class("gantry-quiet-handle");
                handle.set_tooltip_text(Some("Quiet lamps"));
                let st_click = Rc::clone(state);
                let rev_click = revealer.clone();
                let btn_click = handle.clone();
                handle.connect_clicked(move |_| {
                    let next_open = {
                        let mut st = st_click.borrow_mut();
                        st.quiet_open = !st.quiet_open;
                        st.quiet_open
                    };
                    rev_click.set_reveal_child(next_open);
                    btn_click.set_label(if next_open { ">" } else { "<" });
                });
                pill.append(&handle);
                pill.append(&revealer);
            }

            if pill.first_child().is_some() {
                pill_widgets.insert(entry.clone(), pill.clone().upcast());
                side.append(&pill);
            }
            continue;
        }

        match entry.as_str() {
            "workspaces" => {
                let pill = build_workspaces_pill(hypr, mon_name);
                side.append(&pill);
            }
            "window" => {
                if let Some(title) = active_window_title(hypr, mon_name) {
                    let pill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    pill.add_css_class("gantry-pill");
                    let lbl = gtk::Label::new(Some(&clamp_chars(&title, 44)));
                    lbl.add_css_class("gantry-window");
                    pill.append(&lbl);
                    side.append(&pill);
                }
            }
            "tray" => {
                let pill = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                pill.add_css_class("gantry-pill");
                let dot = gtk::Label::new(Some("tray"));
                dot.add_css_class("gantry-mod");
                dot.add_css_class("tone-dim");
                dot.set_tooltip_text(Some("Native SNI tray watcher arrives in T9"));
                pill.append(&dot);
                side.append(&pill);
            }
            id => {
                let Some(lcfg) = lamps_cfg.get(id) else {
                    continue;
                };
                let frame = frames.get(id);
                if frame.is_some_and(LampFrame::is_hidden) {
                    continue;
                }
                let pill = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                pill.add_css_class("gantry-pill");
                let w =
                    build_lamp_widget(id, lcfg, frame, cfg, mon_name, mon_size, reserved, window);
                let nudge = anim.nudge_offset(id);
                if nudge.abs() > 0.05 {
                    w.set_margin_top(nudge.round() as i32);
                }
                pill_widgets.insert(id.to_owned(), pill.clone().upcast());
                pill.append(&w);
                side.append(&pill);
            }
        }
    }

    side
}

fn build_workspaces_pill(hypr: &WorkspaceSnapshot, mon_name: &str) -> gtk::Box {
    let pill = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    pill.add_css_class("gantry-pill");

    let mut list: Vec<_> = hypr
        .workspaces
        .iter()
        .filter(|w| w.monitor == mon_name || hypr.monitors.len() <= 1)
        .collect();
    if list.is_empty() {
        for id in [1, 4, 5, 6] {
            let b = gtk::Button::with_label(&id.to_string());
            b.add_css_class("gantry-ws");
            if id == 4 {
                b.add_css_class("active");
            }
            pill.append(&b);
        }
        return pill;
    }
    list.sort_by_key(|w| w.id);
    for ws in list {
        let label = if ws.windows > 0 {
            format!("{}·{}", ws.id, ws.windows)
        } else {
            ws.id.to_string()
        };
        let btn = gtk::Button::with_label(&label);
        btn.add_css_class("gantry-ws");
        if ws.active {
            btn.add_css_class("active");
        }
        if ws.urgent {
            btn.add_css_class("urgent");
        }
        let ws_id = ws.id;
        btn.connect_clicked(move |_| {
            let cmd = format!("dispatch hl.dsp.focus({{ workspace = {ws_id} }})");
            let _ = bar_anchor::hypr::query(&cmd);
        });
        pill.append(&btn);
    }
    pill
}

fn active_window_title(hypr: &WorkspaceSnapshot, mon_name: &str) -> Option<String> {
    let active_ws = hypr
        .monitors
        .iter()
        .find(|m| m.name == mon_name)
        .map(|m| m.active_workspace_id)?;
    let ws = hypr.workspaces.iter().find(|w| w.id == active_ws)?;
    (!ws.last_window_title.is_empty()).then(|| ws.last_window_title.clone())
}

#[allow(clippy::too_many_arguments)]
fn build_lamp_widget(
    id: &str,
    lcfg: &LampConfig,
    frame: Option<&LampFrame>,
    cfg: &Config,
    mon_name: &str,
    mon_size: (f64, f64),
    reserved: [f64; 4],
    window: &gtk::ApplicationWindow,
) -> gtk::Widget {
    let text = match frame {
        Some(f) if !f.text.is_empty() => f.display_text(lcfg.max_length),
        _ => lcfg.icon.clone().unwrap_or_else(|| id.to_owned()),
    };
    let btn = gtk::Button::with_label(&text);
    btn.add_css_class("gantry-mod");
    if let Some(f) = frame {
        btn.add_css_class(f.tone().css_class());
        if !f.tooltip.is_empty() {
            btn.set_tooltip_text(Some(&f.tooltip));
        }
    } else if let Some(tt) = &lcfg.tooltip {
        btn.set_tooltip_text(Some(tt));
    } else {
        btn.set_tooltip_text(Some(id));
    }

    let make_anchor = {
        let win = window.clone();
        let w = btn.clone();
        let mname = mon_name.to_owned();
        let pos = cfg.position;
        let inset = cfg.edge_margin();
        move || {
            let rect = w
                .compute_bounds(&win)
                .map(|b| WidgetRect {
                    x: b.x() as f64,
                    y: b.y() as f64,
                    width: b.width() as f64,
                    height: b.height() as f64,
                })
                .unwrap_or(WidgetRect {
                    x: 0.0,
                    y: 0.0,
                    width: w.width() as f64,
                    height: w.height() as f64,
                });
            build_anchor(Some(mname.clone()), pos, inset, rect, mon_size, reserved)
        }
    };

    if let Some(cmd) = lcfg.on_click.clone() {
        let anchor_fn = make_anchor.clone();
        btn.connect_clicked(move |_| {
            let a = anchor_fn();
            if let Err(e) = run_action(&cmd, Some(&a), "gantry") {
                eprintln!("gantry-bar: click action failed: {e}");
            }
        });
    }

    if lcfg.on_click_right.is_some() || lcfg.on_click_middle.is_some() {
        let right = lcfg.on_click_right.clone();
        let middle = lcfg.on_click_middle.clone();
        let anchor_fn = make_anchor.clone();
        let gesture = gtk::GestureClick::new();
        gesture.set_button(0);
        gesture.connect_pressed(move |g, _, _, _| {
            let cmd = match g.current_button() {
                3 => right.as_deref(),
                2 => middle.as_deref(),
                _ => None,
            };
            if let Some(c) = cmd {
                let a = anchor_fn();
                let _ = run_action(c, Some(&a), "gantry");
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
            if let Some(c) = cmd {
                let _ = run_action(c, None, "gantry");
            }
            glib::Propagation::Stop
        });
        btn.add_controller(scroll);
    }

    btn.upcast()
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

fn start_hypr_poll(tx: async_channel::Sender<Msg>) {
    std::thread::spawn(move || {
        loop {
            if let Ok(mon_raw) = bar_anchor::hypr::query("j/monitors")
                && let Ok(monitors) = parse_hypr_monitors(&mon_raw)
            {
                let ws = bar_anchor::hypr::query("j/workspaces")
                    .ok()
                    .and_then(|r| parse_hypr_workspaces(&r, &monitors).ok())
                    .unwrap_or_default();
                let clients = bar_anchor::hypr::query("j/clients")
                    .ok()
                    .and_then(|r| parse_hypr_clients(&r).ok())
                    .unwrap_or_default();
                let _ = tx.send_blocking(Msg::Hypr(WorkspaceSnapshot {
                    monitors,
                    workspaces: ws,
                    clients,
                }));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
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
            let mut reader = BufReader::new(stream.try_clone().unwrap_or(stream));
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok()
                && let Ok(cmd) = serde_json::from_str::<IpcCommand>(line.trim())
            {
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

fn run_shoot(state: &Rc<RefCell<BarState>>, out_path: PathBuf) {
    let (app, cfg, lamps_cfg, frames, hypr) = {
        let st = state.borrow();
        (
            st.app.clone(),
            st.cfg.clone(),
            st.lamps_cfg.clone(),
            st.frames.clone(),
            st.hypr.clone(),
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

    let root = gtk::CenterBox::new();
    root.set_hexpand(true);
    root.set_height_request(cfg.height);

    let mon_size = (1440.0, 720.0);
    let reserved = [0.0, 0.0, 0.0, (cfg.height + 12) as f64];
    let shoot_anim = AnimClock::new();
    let mut shoot_widgets = HashMap::new();
    let start = build_side(
        state,
        &cfg,
        &lamps_cfg,
        &frames,
        &hypr,
        false,
        &cfg.layout.left,
        "DP-3",
        mon_size,
        reserved,
        &window,
        &shoot_anim,
        &mut shoot_widgets,
    );
    let end = build_side(
        state,
        &cfg,
        &lamps_cfg,
        &frames,
        &hypr,
        false,
        &cfg.layout.right,
        "DP-3",
        mon_size,
        reserved,
        &window,
        &shoot_anim,
        &mut shoot_widgets,
    );
    root.set_start_widget(Some(&start));
    root.set_end_widget(Some(&end));
    backdrop.append(&root);
    window.set_child(Some(&backdrop));
    window.present();

    let app_quit = app.clone();
    glib::timeout_add_local_once(Duration::from_millis(300), move || {
        let res = save_widget_png(&backdrop, &window, &out_path);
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

fn demo_frames() -> HashMap<String, LampFrame> {
    let mk = |text: &str, class: &str, tooltip: &str| LampFrame {
        text: text.into(),
        class: ClassField::One(class.into()),
        tooltip: tooltip.into(),
        ..Default::default()
    };
    let mut m = HashMap::new();
    m.insert(
        "tannoy".into(),
        mk("Marlow Fen - Paper Lanterns", "playing", "Spotify"),
    );
    m.insert(
        "roundhouse".into(),
        mk("●", "calm", "FROSTYARCH calm · 54/95 C"),
    );
    m.insert(
        "switchyard".into(),
        mk("◆", "building", "dxt: skill-clips (rime)"),
    );
    m.insert("waybill".into(), mk("▤ 1", "needs-you", "1 open decision"));
    m.insert("broker".into(), mk("◈", "held", "2 active grants"));
    m.insert("tablet".into(), mk("◇", "held", "VPN probe ok"));
    m.insert("logbook".into(), mk("◉", "off", "mic closed"));
    m.insert("tender".into(), mk("✦", "api-active", "$14/$100 Prepay"));
    m.insert("points".into(), mk("◁ 42", "frost", "Desk speakers 42%"));
    m.insert("coupler".into(), mk("▫ 85%", "quiet", "Mouse 85%"));
    m.insert("telegraph".into(), mk("◔ 2", "frost", "2 unread"));
    m.insert("lineside".into(), mk("▣ 3", "quiet", "3 shots today"));
    m.insert("layover".into(), mk("☾", "armed", "armed"));
    m.insert("daypress".into(), mk("❧", "armed", "Nord plate active"));
    m.insert("concourse".into(), mk("▤", "recording", "clipboard active"));
    m.insert(
        "timetable".into(),
        mk("19:16  Standup 7m", "soon", "Next meeting in 7m"),
    );
    m
}

fn demo_snapshot() -> WorkspaceSnapshot {
    use gantry_core::workspace::{MonitorInfo, WorkspaceInfo};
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
                last_window_title: "Chrome".into(),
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
                windows: 1,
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
        ],
        clients: vec![],
    }
}
