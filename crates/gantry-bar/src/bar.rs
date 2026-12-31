//! Multi-monitor GTK4 layer-shell bar host with native quiet promotion,
//! in-place layout transitions, coalesced event loop, exact `bar-anchor`
//! click-rect handoff, control socket and fast `--shoot` mode.

use crate::anim::{AmbientCoordinator, AnimClock};
use crate::compositor;
use crate::edit::{self, EditAction};
use crate::lamp_view::{LampWidget, SharedArtCache, lamp_highlight_tone, lamp_highlight_tone_for};
use crate::pill::{self, Pill};
use crate::tray::{self, TrayHandle, TrayIconCache, TrayPillController, TraySnapshot};
use crate::workspace_view::{WorkspaceOverlays, WorkspaceView};
use anyhow::Result;
use gantry::runner::{LampEvent, Supervisor, run_action};
use gantry_core::anchor::{WidgetRect, build_anchor};
use gantry_core::config::{BarForm, BarPosition, Config, LampConfig, LampStyle, WorkspaceStyle};
use gantry_core::discover::{DiscoveredApp, discover_system_path, effective_lamps_from};
use gantry_core::ipc::{
    Command as IpcCommand, Reply, StatusSnapshot, format_lamp_update_line, lamps_socket_path,
    parse_push_line, socket_path,
};
use gantry_core::overflow::{FlexSlot, solve_widths_array};
use gantry_core::protocol::{ClassField, DayStrip, LampAction, LampFrame, LampTone, Tank};
use gantry_core::theme::{Palette, PaletteRgba, Rgba};
use gantry_core::workspace::{
    ClientInfo, WorkspaceSnapshot, parse_muted_workspaces, rewrite_window_title_cow,
};
use gtk::prelude::*;
use gtk::{cairo, gdk, glib, graphene};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_IPC_LINE_BYTES: usize = 64 * 1024;
const MAX_CTL_CLIENTS: usize = 32;
const MAX_SUB_CLIENTS: usize = 16;
const MAX_LAMPS_CLIENTS: usize = 64;
const MAX_SUB_QUEUE: usize = 256;
const MAX_SUB_WRITE_BUF: usize = 64 * 1024;
const MAX_UNKNOWN_PUSH_IDS: usize = 64;
const DRAIN_BATCH_LIMIT: usize = 256;
const MONITOR_DEBOUNCE_MS: u64 = 80;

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
    Lamp(LampEvent),
    LampPush { id: Arc<str>, frame: Arc<LampFrame> },
    Hypr(Arc<WorkspaceSnapshot>),
    Tray(TraySnapshot),
    Ipc(IpcCommand, u64),
    SubscribeLamps(u64),
    ReloadConfig,
    ReloadTheme,
    MonitorsChanged,
    Quit,
}

struct SubHub {
    subscribers: HashMap<u64, VecDeque<Arc<str>>>,
    replies: VecDeque<(u64, Vec<u8>)>,
    wake_wr: RawFd,
}

impl SubHub {
    fn wake(&self) {
        let b = [1u8; 1];
        // SAFETY: wake_wr is a valid non-blocking pipe write fd owned by UnifiedIpcServer.
        unsafe {
            let _ = libc::write(self.wake_wr, b.as_ptr().cast(), 1);
        }
    }

    fn has_subscribers(&self) -> bool {
        !self.subscribers.is_empty()
    }

    fn push_reply(&mut self, client_id: u64, reply: Reply) {
        if let Ok(mut bytes) = serde_json::to_vec(&reply) {
            bytes.push(b'\n');
            self.replies.push_back((client_id, bytes));
            self.wake();
        }
    }

    fn enqueue_sub(&mut self, sub_id: u64, line: Arc<str>) -> bool {
        let Some(q) = self.subscribers.get_mut(&sub_id) else {
            return false;
        };
        if q.len() >= MAX_SUB_QUEUE {
            self.subscribers.remove(&sub_id);
            return false;
        }
        q.push_back(line);
        true
    }

    fn broadcast(&mut self, line: Arc<str>) {
        if self.subscribers.is_empty() {
            return;
        }
        self.subscribers.retain(|_, q| {
            if q.len() >= MAX_SUB_QUEUE {
                false
            } else {
                q.push_back(Arc::clone(&line));
                true
            }
        });
        self.wake();
    }
}

struct GroupSlot {
    pill: gtk::Box,
    active_box: gtk::Box,
    quiet_wrap: gtk::Box,
    drawer_box: gtk::Box,
    members: Vec<String>,
    in_drawer: HashSet<String>,
}

struct SocketCleanup(PathBuf);
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct SurfaceSlot {
    monitor: gdk::Monitor,
    mon_geom_sig: Option<glib::SignalHandlerId>,
    mon_scale_sig: Option<glib::SignalHandlerId>,
    monitor_name: String,
    monitor_size: (f64, f64),
    monitor_scale: i32,
    reserved: [f64; 4],
    window: gtk::ApplicationWindow,
    root_box: gtk::Box,
    anim: AnimClock,
    lamp_widgets: HashMap<String, LampWidget>,
    groups: HashMap<String, GroupSlot>,
    lamp_group: HashMap<String, String>,
    standalone_pills: HashMap<String, gtk::Box>,
    quiet_controls: Vec<(gtk::Revealer, gtk::DrawingArea, Rc<Cell<bool>>)>,
    chevron_color: Rc<Cell<Rgba>>,
    ws_view: Option<WorkspaceView>,
    window_label: Option<gtk::Label>,
    window_max_chars: i32,
    tray_ctrl: Option<TrayPillController>,
    right_side: Option<gtk::Box>,
    edit_pill: Option<gtk::Box>,
}

struct BarState {
    cfg: Config,
    discovered: Vec<DiscoveredApp>,
    palette: Palette,
    palette_rgba: PaletteRgba,
    last_css: String,
    lamps_cfg: BTreeMap<String, Arc<LampConfig>>,
    frames: HashMap<String, Arc<LampFrame>>,
    prev_highlights: HashMap<String, (Option<LampTone>, Option<String>)>,
    demo_gen: u64,
    demo_saved: HashMap<String, Option<Arc<LampFrame>>>,
    hypr: Arc<WorkspaceSnapshot>,
    track_heat: Arc<AtomicBool>,
    tray: TraySnapshot,
    tray_handle: Option<TrayHandle>,
    tray_icon_cache: TrayIconCache,
    shared_art: SharedArtCache,
    ambient_coord: AmbientCoordinator,
    ipc_hub: Option<Arc<Mutex<SubHub>>>,
    quiet_open: bool,
    editing: bool,
    visible: bool,
    dirty_lamps_hidden: HashSet<String>,
    dirty_hypr_hidden: bool,
    dirty_tray_hidden: bool,
    dirty_theme_hidden: bool,
    mon_debounce_pending: bool,
    pushed_ids: HashSet<String>,
    provider: gtk::CssProvider,
    tx: async_channel::Sender<Msg>,
    surfaces: Vec<SurfaceSlot>,
    supervisor: Option<Supervisor>,
    app: gtk::Application,
    opts: BarOptions,
}

fn wrap_lamps_cfg(map: BTreeMap<String, LampConfig>) -> BTreeMap<String, Arc<LampConfig>> {
    map.into_iter().map(|(k, v)| (k, Arc::new(v))).collect()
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
        cfg.workspaces.style = parse_ws_style(ws).unwrap_or_default();
    }
    if let Some(ls) = &opts.lamp_style_override {
        cfg.lamps.style = parse_lamp_style(ls).unwrap_or_default();
    }

    let discovered = if cfg.suite.eq_ignore_ascii_case("auto") {
        discover_system_path()
    } else {
        Vec::new()
    };
    let lamps_cfg = wrap_lamps_cfg(effective_lamps_from(&cfg, &discovered));
    let palette = Palette::resolve(&cfg.theme);
    let palette_rgba = PaletteRgba::for_id(palette.id);
    pill::set_paint(&cfg, &palette_rgba);
    let initial_css = palette.to_css(&cfg);
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&initial_css);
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

    let shared_art: SharedArtCache = Rc::new(RefCell::new(HashMap::new()));
    let mut frames: HashMap<String, Arc<LampFrame>> = HashMap::new();
    let mut hypr = Arc::new(WorkspaceSnapshot::default());
    let supervisor = if is_shoot && opts.demo {
        frames = demo_frames();
        hypr = Arc::new(demo_snapshot());
        None
    } else {
        let ev_tx = tx.clone();
        let sup = Supervisor::new(
            cfg.lamps.restart_interval_secs,
            Arc::new(move |ev| {
                let _ = ev_tx.send_blocking(Msg::Lamp(ev));
            }),
        );
        Some(sup)
    };

    let state = Rc::new(RefCell::new(BarState {
        cfg,
        discovered,
        palette,
        palette_rgba,
        last_css: initial_css,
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
        tray_icon_cache: TrayIconCache::default(),
        shared_art,
        ambient_coord: AmbientCoordinator::new(),
        ipc_hub: None,
        quiet_open: false,
        editing: false,
        visible: true,
        dirty_lamps_hidden: HashSet::new(),
        dirty_hypr_hidden: false,
        dirty_tray_hidden: false,
        dirty_theme_hidden: false,
        mon_debounce_pending: false,
        pushed_ids: HashSet::new(),
        provider,
        tx: tx.clone(),
        surfaces: Vec::new(),
        supervisor,
        app: app.clone(),
        opts: opts.clone(),
    }));

    if let Some(out_path) = opts.shoot.clone() {
        run_shoot(&state, out_path);
        return;
    }

    // Bind unified control + push bus sockets before spawning lamps or presenting surfaces
    // so socket readiness stays fast regardless of renderer startup time.
    let (ipc_guard, ipc_hub) = match start_unified_ipc_server(tx.clone()) {
        Some((g, h)) => (Some(g), Some(h)),
        None => (None, None),
    };
    state.borrow_mut().ipc_hub = ipc_hub;

    // Start native SNI tray watcher and Steam process monitor BEFORE building surfaces
    // so every surface receives a live TrayPillController immediately on startup.
    let steam_friends_enabled = state.borrow().cfg.tray.steam_friends;
    let tray_tx = tx.clone();
    let tray_handle = tray::start(steam_friends_enabled, move |snap| {
        let _ = tray_tx.send_blocking(Msg::Tray(snap));
    });
    state.borrow_mut().tray_handle = Some(tray_handle);

    // Build and populate initial surfaces across all connected monitors BEFORE presenting.
    reconcile_monitors(&state);

    // Spawn lamp children after the initial bar surfaces are built and presented.
    {
        let mut st = state.borrow_mut();
        let BarState {
            supervisor,
            lamps_cfg,
            ..
        } = &mut *st;
        if let Some(sup) = supervisor.as_mut() {
            sup.reconcile(lamps_cfg);
        }
    }

    // Watch for monitor hotplug (debounced 80 ms).
    if let Some(display) = gdk::Display::default() {
        let monitors = display.monitors();
        let mon_tx = tx.clone();
        monitors.connect_items_changed(move |_, _, _, _| {
            let _ = mon_tx.send_blocking(Msg::MonitorsChanged);
        });
    }

    // Start compositor-agnostic IPC event stream (Hyprland / sway / niri / Roadbed).
    let hypr_tx = tx.clone();
    compositor::start(track_heat, move |snap| {
        let _ = hypr_tx.send_blocking(Msg::Hypr(snap));
    });

    // Split watches: gantry.toml -> ReloadConfig, shared theme.json -> ReloadTheme.
    let mut watchers = Vec::new();
    if let Some(p) = cfg_path {
        let wtx = tx.clone();
        watchers.extend(bar_anchor::boot::watch_files(vec![p], move || {
            let _ = wtx.send_blocking(Msg::ReloadConfig);
        }));
    }
    if let Some(theme_json) = bar_anchor::palette::theme_json_path() {
        let wtx = tx.clone();
        watchers.extend(bar_anchor::boot::watch_files(vec![theme_json], move || {
            let _ = wtx.send_blocking(Msg::ReloadTheme);
        }));
    }

    // Clean exit on SIGTERM / SIGINT so child lamp processes shut down cleanly.
    let term_tx = tx.clone();
    bar_anchor::boot::on_terminate(move || {
        let _ = term_tx.send_blocking(Msg::Quit);
    });

    let st_loop = Rc::clone(&state);
    glib::spawn_future_local(async move {
        let _keep_watchers = watchers;
        let _keep_ipc = ipc_guard;

        let mut lamp_order: Vec<Arc<str>> = Vec::new();
        let mut lamp_latest: HashMap<Arc<str>, (Arc<LampFrame>, bool)> = HashMap::new();
        let mut ipc_cmds: Vec<(IpcCommand, u64)> = Vec::new();
        let mut subs: Vec<u64> = Vec::new();

        while let Ok(first) = rx.recv().await {
            lamp_order.clear();
            lamp_latest.clear();
            ipc_cmds.clear();
            subs.clear();
            let mut latest_hypr: Option<Arc<WorkspaceSnapshot>> = None;
            let mut latest_tray: Option<TraySnapshot> = None;
            let mut reload_cfg = false;
            let mut reload_theme = false;
            let mut mon_changed = false;
            let mut quit;

            let mut absorb = |msg: Msg| -> bool {
                match msg {
                    Msg::Lamp(ev) => {
                        let prev_push = lamp_latest.get(&ev.id).is_some_and(|(_, p)| *p);
                        if !lamp_latest.contains_key(&ev.id) {
                            lamp_order.push(Arc::clone(&ev.id));
                        }
                        lamp_latest.insert(ev.id, (ev.frame, prev_push));
                    }
                    Msg::LampPush { id, frame } => {
                        if !lamp_latest.contains_key(&id) {
                            lamp_order.push(Arc::clone(&id));
                        }
                        lamp_latest.insert(id, (frame, true));
                    }
                    Msg::Hypr(snap) => latest_hypr = Some(snap),
                    Msg::Tray(snap) => latest_tray = Some(snap),
                    Msg::Ipc(cmd, client_id) => ipc_cmds.push((cmd, client_id)),
                    Msg::SubscribeLamps(sub_id) => subs.push(sub_id),
                    Msg::ReloadConfig => reload_cfg = true,
                    Msg::ReloadTheme => reload_theme = true,
                    Msg::MonitorsChanged => mon_changed = true,
                    Msg::Quit => return true,
                }
                false
            };

            quit = absorb(first);
            if !quit {
                for _ in 0..DRAIN_BATCH_LIMIT {
                    match rx.try_recv() {
                        Ok(more) => {
                            if absorb(more) {
                                quit = true;
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }

            if quit {
                handle_quit(&st_loop);
                break;
            }
            if reload_cfg {
                if let Err(e) = apply_reload(&st_loop, false) {
                    eprintln!("gantry-bar: gantry.toml not applied: {e:#}");
                }
            } else if reload_theme {
                apply_theme_reload(&st_loop);
            }
            if mon_changed {
                schedule_monitor_reconcile(&st_loop);
            }
            for id in lamp_order.drain(..) {
                if let Some((frame, is_push)) = lamp_latest.remove(&id) {
                    if !accept_lamp(&mut st_loop.borrow_mut(), id.as_ref(), is_push) {
                        continue;
                    }
                    let saved = {
                        let st = st_loop.borrow();
                        !st.demo_saved.is_empty() && st.demo_saved.contains_key(id.as_ref())
                    };
                    if saved {
                        st_loop
                            .borrow_mut()
                            .demo_saved
                            .insert(id.to_string(), Some(frame));
                    } else {
                        apply_frame_highlight(&st_loop, id.as_ref(), frame);
                    }
                }
            }
            if let Some(snap) = latest_hypr {
                handle_hypr(&st_loop, snap);
            }
            if let Some(snap) = latest_tray {
                handle_tray(&st_loop, snap);
            }
            for sub_id in subs.drain(..) {
                handle_subscribe_lamps(&st_loop, sub_id);
            }
            for (cmd, client_id) in ipc_cmds.drain(..) {
                let reply = handle_ipc_command(&st_loop, cmd);
                if let Some(hub) = st_loop.borrow().ipc_hub.as_ref() {
                    hub.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_reply(client_id, reply);
                }
            }
        }
    });
}

fn schedule_monitor_reconcile(state: &Rc<RefCell<BarState>>) {
    {
        let mut st = state.borrow_mut();
        if st.mon_debounce_pending {
            return;
        }
        st.mon_debounce_pending = true;
    }
    let st_ref = Rc::clone(state);
    glib::timeout_add_local_once(Duration::from_millis(MONITOR_DEBOUNCE_MS), move || {
        st_ref.borrow_mut().mon_debounce_pending = false;
        reconcile_monitors(&st_ref);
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

fn refresh_palette(st: &mut BarState) -> bool {
    let next_pal = Palette::resolve(&st.cfg.theme);
    let next_rgba = PaletteRgba::for_id(next_pal.id);
    let next_css = next_pal.to_css(&st.cfg);
    let pal_changed = st.palette_rgba != next_rgba;
    if next_css != st.last_css {
        st.provider.load_from_string(&next_css);
        st.last_css = next_css;
    }
    pill::set_paint(&st.cfg, &next_rgba);
    st.palette = next_pal;
    st.palette_rgba = next_rgba;
    pal_changed
}

fn apply_theme_in_place(st: &mut BarState) {
    let pal = st.palette_rgba;
    let lamp_style = st.cfg.lamps.style;
    let pos = st.cfg.position;
    let height = st.cfg.height;
    for s in &st.surfaces {
        s.chevron_color.set(pal.dim);
        for (_, chev, _) in &s.quiet_controls {
            chev.queue_draw();
        }
        if let Some(ws) = &s.ws_view {
            ws.set_palette(pal);
        }
        for (id, lw) in &s.lamp_widgets {
            let show_value = st
                .lamps_cfg
                .get(id)
                .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
            lw.update(st.frames.get(id), &pal, lamp_style, pos, height, show_value);
        }
    }
}

fn apply_theme_reload(state: &Rc<RefCell<BarState>>) {
    let mut st = state.borrow_mut();
    if refresh_palette(&mut st) {
        if st.visible {
            apply_theme_in_place(&mut st);
        } else {
            st.dirty_theme_hidden = true;
        }
    }
}

/// Whether to take a frame for `id`: any configured lamp, and up to
/// `MAX_UNKNOWN_PUSH_IDS` ids that only ever arrive as pushes. A frame still queued
/// from a lamp that a reload removed is neither.
fn accept_lamp(st: &mut BarState, id: &str, is_push: bool) -> bool {
    let configured = st.lamps_cfg.contains_key(id);
    if !is_push || st.pushed_ids.contains(id) {
        return configured || st.pushed_ids.contains(id);
    }
    let unknown = st
        .pushed_ids
        .iter()
        .filter(|p| !st.lamps_cfg.contains_key(*p))
        .count();
    if !configured && unknown >= MAX_UNKNOWN_PUSH_IDS {
        return false;
    }
    st.pushed_ids.insert(id.to_owned());
    true
}

fn broadcast_lamp_update(st: &BarState, id: &str, frame: &LampFrame) {
    let Some(hub_rc) = st.ipc_hub.as_ref() else {
        return;
    };
    let has_subs = hub_rc
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .has_subscribers();
    if !has_subs {
        return;
    }
    let Ok(line) = format_lamp_update_line(id, frame) else {
        return;
    };
    hub_rc
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .broadcast(Arc::from(line));
}

fn sync_group_membership(
    slot: &mut SurfaceSlot,
    group_name: &str,
    lamp_id: &str,
    want_quiet: bool,
) {
    let Some(gs) = slot.groups.get_mut(group_name) else {
        return;
    };
    let is_in_drawer = gs.in_drawer.contains(lamp_id);
    if is_in_drawer == want_quiet {
        return;
    }
    let Some(lw) = slot.lamp_widgets.get(lamp_id) else {
        return;
    };
    // Hold a strong ref across reparenting and dismiss any open hover-peek popover.
    lw.popdown_peek();
    let w = lw.widget();
    let (old_box, new_box) = if want_quiet {
        gs.in_drawer.insert(lamp_id.to_owned());
        (&gs.active_box, &gs.drawer_box)
    } else {
        gs.in_drawer.remove(lamp_id);
        (&gs.drawer_box, &gs.active_box)
    };
    old_box.remove(&w);

    // Insert into `new_box` preserving configured member order.
    let mut prev: Option<gtk::Widget> = None;
    for m in &gs.members {
        if m == lamp_id {
            break;
        }
        if gs.in_drawer.contains(m) == want_quiet
            && let Some(mlw) = slot.lamp_widgets.get(m)
        {
            prev = Some(mlw.widget());
        }
    }
    new_box.insert_child_after(&w, prev.as_ref());

    apply_group_visibility(gs, &slot.lamp_widgets);
}

fn group_container_visibility(
    members: &[String],
    in_drawer: &HashSet<String>,
    own_visible: impl Fn(&str) -> bool,
) -> (bool, bool) {
    let has_drawer = members
        .iter()
        .any(|m| in_drawer.contains(m) && own_visible(m));
    let has_active = members
        .iter()
        .any(|m| !in_drawer.contains(m) && own_visible(m));
    (has_drawer, has_active || has_drawer)
}

fn apply_group_visibility(gs: &GroupSlot, lamp_widgets: &HashMap<String, LampWidget>) {
    // Must use get_visible() (the widget's own flag), never is_visible():
    // is_visible() includes ancestor visibility, so hidden group pills, quiet
    // drawers, or a hidden bar surface permanently latch containers closed.
    let (has_drawer, has_any) = group_container_visibility(&gs.members, &gs.in_drawer, |m| {
        lamp_widgets
            .get(m)
            .is_some_and(|lw| lw.widget().get_visible())
    });
    if gs.quiet_wrap.get_visible() != has_drawer {
        gs.quiet_wrap.set_visible(has_drawer);
    }
    if gs.pill.get_visible() != has_any {
        gs.pill.set_visible(has_any);
    }
}

fn sync_group_pill_visibility(slot: &SurfaceSlot, lamp_id: &str) {
    for gs in slot.groups.values() {
        if !gs.members.iter().any(|m| m == lamp_id) {
            continue;
        }
        apply_group_visibility(gs, &slot.lamp_widgets);
    }
}

fn overlay_inputs_changed(id: &str, prev: Option<&LampFrame>, next: &LampFrame) -> bool {
    match id {
        "points" => prev.is_none_or(|p| {
            p.tooltip != next.tooltip || p.muted_workspaces != next.muted_workspaces
        }),
        "logbook" => prev.is_none_or(|p| {
            let rec = |f: &LampFrame| f.has_class("recording") || f.has_class("dictating");
            let mic = |f: &LampFrame| f.has_class("mic") || f.has_class("running");
            rec(p) != rec(next) || mic(p) != mic(next)
        }),
        _ => false,
    }
}

/// Lamps that take no room while they have nothing to say, whatever their
/// tooltip and class: no drive attached, nothing playing. Inside a group too.
fn hides_when_empty(id: &str) -> bool {
    matches!(id, "coupler-drives" | "tannoy")
}

fn is_lamp_hidden(id: &str, frame: Option<&LampFrame>) -> bool {
    match (id, frame) {
        (_, None) if hides_when_empty(id) => true,
        (_, Some(f)) if hides_when_empty(id) => f.text.is_empty(),
        (_, f) => f.is_some_and(LampFrame::is_hidden),
    }
}

fn apply_frame_highlight(state: &Rc<RefCell<BarState>>, id: &str, frame: Arc<LampFrame>) {
    let mut st = state.borrow_mut();
    let prev_frame = st.frames.get(id).cloned();
    if prev_frame
        .as_deref()
        .is_some_and(|prev| prev == frame.as_ref())
    {
        return;
    }
    let tone = frame.tone_for(id);
    let next_hl = lamp_highlight_tone_for(id, tone);
    let next_count = next_hl
        .is_some()
        .then(|| frame.inferred_count_badge_cow().map(|c| c.into_owned()))
        .flatten();
    let prev = st
        .prev_highlights
        .insert(id.to_owned(), (next_hl, next_count.clone()));
    let transition = classify_highlight_transition(prev.as_ref(), next_hl, next_count.as_deref());
    broadcast_lamp_update(&st, id, &frame);

    let lcfg = st.lamps_cfg.get(id).cloned();
    let is_hidden = is_lamp_hidden(id, Some(&frame));
    let show_value = lcfg
        .as_deref()
        .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
    let pal = st.palette_rgba;
    let lamp_style = st.cfg.lamps.style;
    let pos = st.cfg.position;
    let height = st.cfg.height;
    let quiet_group = lcfg.as_deref().and_then(|l| {
        l.quiet_in
            .as_deref()
            .filter(|q| !q.is_empty())
            .map(|q| (q.to_owned(), frame.is_quiet(&l.quiet_classes)))
    });
    let update_overlays = overlay_inputs_changed(id, prev_frame.as_deref(), &frame);
    st.frames.insert(id.to_owned(), Arc::clone(&frame));

    if !st.visible {
        st.dirty_lamps_hidden.insert(id.to_owned());
        return;
    }

    let overlays = update_overlays.then(|| build_ws_overlays(&st.frames));

    for s in &mut st.surfaces {
        let is_standalone = s.standalone_pills.contains_key(id);
        let hidden_now = is_hidden && (is_standalone || hides_when_empty(id));
        if hidden_now {
            s.anim.set_lamp_ambient(id, Default::default());
            if let Some(lw) = s.lamp_widgets.get(id) {
                lw.popdown_peek();
                if !is_standalone && lw.widget().get_visible() {
                    lw.widget().set_visible(false);
                    sync_group_pill_visibility(s, id);
                }
            }
        } else if let Some(lw) = s.lamp_widgets.get(id) {
            if !is_standalone && !lw.widget().get_visible() {
                lw.widget().set_visible(true);
                sync_group_pill_visibility(s, id);
            }
            lw.update(Some(&frame), &pal, lamp_style, pos, height, show_value);
        }
        if let Some((ref gname, want_quiet)) = quiet_group
            && s.lamp_group.get(id).map(String::as_str) == Some(gname.as_str())
        {
            sync_group_membership(s, gname, id, want_quiet);
        }
        if let Some(pill) = s.standalone_pills.get(id) {
            let want_vis = !is_hidden;
            if pill.get_visible() != want_vis {
                pill.set_visible(want_vis);
            }
        }
        // A monitor that hides this lamp has nothing to animate.
        if s.lamp_widgets.contains_key(id) {
            if hidden_now {
                s.anim.sync_highlight(id, None, false);
            } else if let HighlightTransition::Animate(next, animate) = transition {
                s.anim.sync_highlight(id, next, animate);
            }
        }
        if let (Some(ov), Some(ws)) = (overlays.as_ref(), s.ws_view.as_ref()) {
            ws.update_overlays(ov);
        }
    }
}

fn apply_frame_clear(state: &Rc<RefCell<BarState>>, id: &str) {
    let mut st = state.borrow_mut();
    if st.frames.remove(id).is_none() {
        return;
    }
    let prev = st.prev_highlights.insert(id.to_owned(), (None, None));
    let transition = classify_highlight_transition(prev.as_ref(), None, None);

    if !st.visible {
        st.dirty_lamps_hidden.insert(id.to_owned());
        return;
    }

    let update_overlays = id == "points" || id == "logbook";
    let overlays = update_overlays.then(|| build_ws_overlays(&st.frames));
    let lcfg = st.lamps_cfg.get(id).cloned();
    let show_value = lcfg
        .as_deref()
        .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
    let pal = st.palette_rgba;
    let lamp_style = st.cfg.lamps.style;
    let pos = st.cfg.position;
    let height = st.cfg.height;
    let quiet_group = lcfg
        .as_deref()
        .and_then(|l| l.quiet_in.as_deref().filter(|q| !q.is_empty()));

    let is_hidden = is_lamp_hidden(id, None);
    for s in &mut st.surfaces {
        if let Some(gname) = quiet_group
            && s.lamp_group.get(id).map(String::as_str) == Some(gname)
        {
            sync_group_membership(s, gname, id, true);
        }
        if let Some(pill) = s.standalone_pills.get(id) {
            let want_vis = !is_hidden;
            if pill.get_visible() != want_vis {
                pill.set_visible(want_vis);
            }
        }
        if is_hidden {
            s.anim.set_lamp_ambient(id, Default::default());
            s.anim.sync_highlight(id, None, false);
            if let Some(lw) = s.lamp_widgets.get(id) {
                lw.popdown_peek();
                if !s.standalone_pills.contains_key(id) && lw.widget().get_visible() {
                    lw.widget().set_visible(false);
                    sync_group_pill_visibility(s, id);
                }
            }
        } else {
            if let Some(lw) = s.lamp_widgets.get(id) {
                if let HighlightTransition::Animate(next, animate) = transition {
                    s.anim.sync_highlight(id, next, animate);
                }
                lw.update(None, &pal, lamp_style, pos, height, show_value);
            }
        }
        if let (Some(ov), Some(ws)) = (overlays.as_ref(), s.ws_view.as_ref()) {
            ws.update_overlays(ov);
        }
    }
}

fn ws_layout_differs(a: &WorkspaceSnapshot, b: &WorkspaceSnapshot) -> bool {
    if a.monitors != b.monitors || a.urgent_addresses != b.urgent_addresses {
        return true;
    }
    if a.workspaces.len() != b.workspaces.len() || a.clients.len() != b.clients.len() {
        return true;
    }
    for (wa, wb) in a.workspaces.iter().zip(&b.workspaces) {
        if wa.id != wb.id
            || wa.name != wb.name
            || wa.monitor != wb.monitor
            || wa.windows != wb.windows
            || wa.active != wb.active
            || wa.urgent != wb.urgent
            || wa.has_fullscreen != wb.has_fullscreen
            || wa.tiled_layout != wb.tiled_layout
        {
            return true;
        }
    }
    for (ca, cb) in a.clients.iter().zip(&b.clients) {
        if ca.address != cb.address
            || ca.workspace_id != cb.workspace_id
            || ca.class != cb.class
            || ca.x != cb.x
            || ca.y != cb.y
            || ca.width != cb.width
            || ca.height != cb.height
            || ca.floating != cb.floating
            || ca.visible != cb.visible
        {
            return true;
        }
    }
    a.heat != b.heat
}

fn handle_hypr(state: &Rc<RefCell<BarState>>, snap: Arc<WorkspaceSnapshot>) {
    let mut st = state.borrow_mut();
    if st.hypr.as_ref() == snap.as_ref() {
        return;
    }
    let layout_changed = ws_layout_differs(&st.hypr, &snap);
    st.hypr = snap;
    if !st.visible {
        st.dirty_hypr_hidden = true;
        return;
    }
    for s in &st.surfaces {
        if layout_changed && let Some(ws) = &s.ws_view {
            ws.update_snapshot(&st.hypr);
        }
        if let Some(lbl) = &s.window_label {
            update_window_label(lbl, &st.hypr, &s.monitor_name, s.window_max_chars);
        }
    }
}

fn handle_tray(state: &Rc<RefCell<BarState>>, snap: TraySnapshot) {
    let mut st = state.borrow_mut();
    if st.tray == snap {
        return;
    }
    st.tray = snap;
    if !st.visible {
        st.dirty_tray_hidden = true;
        return;
    }
    let BarState {
        surfaces,
        tray,
        cfg,
        tray_handle,
        ..
    } = &mut *st;
    if let Some(handle) = tray_handle.as_ref() {
        for s in surfaces {
            if let Some(ctrl) = &mut s.tray_ctrl {
                ctrl.update(tray, &cfg.tray, handle, cfg.height);
            }
        }
    }
}

fn handle_subscribe_lamps(state: &Rc<RefCell<BarState>>, sub_id: u64) {
    let st = state.borrow();
    let Some(hub_rc) = st.ipc_hub.as_ref() else {
        return;
    };
    let mut ids: Vec<&String> = st.frames.keys().collect();
    ids.sort();
    let mut lines: Vec<Arc<str>> = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(frame) = st.frames.get(id)
            && let Ok(line) = format_lamp_update_line(id, frame)
        {
            lines.push(Arc::from(line));
        }
    }
    let mut hub = hub_rc.lock().unwrap_or_else(|e| e.into_inner());
    let mut any = false;
    for line in lines {
        if !hub.enqueue_sub(sub_id, line) {
            hub.subscribers.remove(&sub_id);
            hub.wake();
            return;
        }
        any = true;
    }
    if any {
        hub.wake();
    }
}

fn flush_hidden_dirty(state: &Rc<RefCell<BarState>>) {
    let (lamps, hypr_dirty, tray_dirty, theme_dirty) = {
        let mut st = state.borrow_mut();
        (
            st.dirty_lamps_hidden.drain().collect::<Vec<_>>(),
            std::mem::take(&mut st.dirty_hypr_hidden),
            std::mem::take(&mut st.dirty_tray_hidden),
            std::mem::take(&mut st.dirty_theme_hidden),
        )
    };
    let mut st = state.borrow_mut();
    if theme_dirty {
        apply_theme_in_place(&mut st);
    }
    let overlays = (lamps.iter().any(|id| id == "points" || id == "logbook"))
        .then(|| build_ws_overlays(&st.frames));
    let pal = st.palette_rgba;
    let lamp_style = st.cfg.lamps.style;
    let pos = st.cfg.position;
    let height = st.cfg.height;

    for id in &lamps {
        let frame_opt = st.frames.get(id).cloned();
        let lcfg = st.lamps_cfg.get(id).cloned();
        let show_value = lcfg
            .as_deref()
            .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
        let quiet_group = lcfg.as_deref().and_then(|l| {
            l.quiet_in.as_deref().filter(|q| !q.is_empty()).map(|q| {
                let qf = frame_opt
                    .as_ref()
                    .is_none_or(|f| f.is_quiet(&l.quiet_classes));
                (q.to_owned(), qf)
            })
        });
        let is_hidden = is_lamp_hidden(id, frame_opt.as_deref());
        let next_hl = lamp_highlight_tone(id, frame_opt.as_deref());
        for s in &mut st.surfaces {
            if let Some((ref gname, want_quiet)) = quiet_group
                && s.lamp_group.get(id).map(String::as_str) == Some(gname.as_str())
            {
                sync_group_membership(s, gname, id, want_quiet);
            }
            let is_standalone = s.standalone_pills.contains_key(id);
            if let Some(pill) = s.standalone_pills.get(id) {
                pill.set_visible(!is_hidden);
            }
            if is_hidden && (is_standalone || hides_when_empty(id)) {
                s.anim.set_lamp_ambient(id, Default::default());
                s.anim.set_highlight_immediate(id, None);
                if let Some(lw) = s.lamp_widgets.get(id) {
                    lw.popdown_peek();
                    if !is_standalone && lw.widget().get_visible() {
                        lw.widget().set_visible(false);
                        sync_group_pill_visibility(s, id);
                    }
                }
            } else if let Some(lw) = s.lamp_widgets.get(id) {
                if !is_standalone && !lw.widget().get_visible() {
                    lw.widget().set_visible(true);
                    sync_group_pill_visibility(s, id);
                }
                // Snap highlight curtain immediately before update so alerts cleared while hidden never linger or drain on unhide.
                s.anim.set_highlight_immediate(id, next_hl);
                lw.update(
                    frame_opt.as_ref(),
                    &pal,
                    lamp_style,
                    pos,
                    height,
                    show_value,
                );
            }
        }
    }
    if let Some(ov) = overlays.as_ref() {
        for s in &st.surfaces {
            if let Some(ws) = &s.ws_view {
                ws.update_overlays(ov);
            }
        }
    }
    if hypr_dirty {
        for s in &st.surfaces {
            if let Some(ws) = &s.ws_view {
                ws.update_snapshot(&st.hypr);
            }
            if let Some(lbl) = &s.window_label {
                update_window_label(lbl, &st.hypr, &s.monitor_name, s.window_max_chars);
            }
        }
    }
    let BarState {
        surfaces,
        tray,
        cfg,
        tray_handle,
        ..
    } = &mut *st;
    if tray_dirty && let Some(handle) = tray_handle.as_ref() {
        for s in surfaces {
            if let Some(ctrl) = &mut s.tray_ctrl {
                ctrl.update(tray, &cfg.tray, handle, cfg.height);
            }
        }
    }
}

fn error_reply(message: impl Into<String>) -> Reply {
    Reply::Error {
        message: message.into(),
    }
}

fn handle_ipc_command(state: &Rc<RefCell<BarState>>, cmd: IpcCommand) -> Reply {
    match cmd {
        IpcCommand::Ping => Reply::Pong,
        IpcCommand::Reload => match apply_reload(state, true) {
            Ok(()) => Reply::Ok,
            Err(e) => error_reply(format!("{e:#}")),
        },
        IpcCommand::SetTheme { name } => {
            let mut st = state.borrow_mut();
            let key = name.trim().to_ascii_lowercase();
            let current = st.cfg.theme.trim().to_ascii_lowercase();
            match bar_anchor::palette::ThemeId::parse(&key) {
                // Following the suite: change the suite's theme, not just the bar's.
                Some(id) if matches!(current.as_str(), "lamproom" | "auto") => {
                    if bar_anchor::palette::active_theme() != id
                        && let Err(e) = bar_anchor::palette::write_active(id)
                    {
                        return error_reply(format!("could not save the theme: {e:#}"));
                    }
                }
                Some(_) => st.cfg.theme = key,
                None if matches!(key.as_str(), "daypress" | "lamproom" | "auto") => {
                    st.cfg.theme = key;
                }
                None => return error_reply(format!("unknown theme '{name}'")),
            }
            if refresh_palette(&mut st) {
                if st.visible {
                    apply_theme_in_place(&mut st);
                } else {
                    st.dirty_theme_hidden = true;
                }
            }
            Reply::Ok
        }
        IpcCommand::SetWorkspaceStyle { style } => {
            let Some(next_style) = parse_ws_style(&style) else {
                return error_reply(format!("unknown workspace style '{style}'"));
            };
            let mut st = state.borrow_mut();
            st.cfg.workspaces.style = next_style;
            st.track_heat
                .store(next_style == WorkspaceStyle::Heat, Ordering::Relaxed);
            for s in &st.surfaces {
                if let Some(ws) = &s.ws_view {
                    ws.set_style(next_style, &st.hypr);
                }
            }
            Reply::Ok
        }
        IpcCommand::SetLampStyle { style } => {
            let Some(next_style) = parse_lamp_style(&style) else {
                return error_reply(format!("unknown lamp style '{style}'"));
            };
            let mut st = state.borrow_mut();
            st.cfg.lamps.style = next_style;
            let pal = st.palette_rgba;
            let pos = st.cfg.position;
            let height = st.cfg.height;
            for s in &st.surfaces {
                for (id, lw) in &s.lamp_widgets {
                    let show_value = st
                        .lamps_cfg
                        .get(id)
                        .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
                    lw.update(st.frames.get(id), &pal, next_style, pos, height, show_value);
                }
            }
            Reply::Ok
        }
        IpcCommand::ToggleEdit => {
            toggle_edit(state);
            Reply::Ok
        }
        IpcCommand::ToggleVisible => {
            let next_vis = {
                let mut st = state.borrow_mut();
                st.visible = !st.visible;
                if !st.visible {
                    for s in &st.surfaces {
                        for lw in s.lamp_widgets.values() {
                            lw.popdown_peek();
                        }
                        s.window.set_visible(false);
                    }
                }
                st.visible
            };
            if next_vis {
                flush_hidden_dirty(state);
                let st = state.borrow();
                for s in &st.surfaces {
                    s.window.set_visible(true);
                }
            }
            Reply::Ok
        }
        IpcCommand::LampPush { id, frame } => {
            if !accept_lamp(&mut state.borrow_mut(), &id, true) {
                return error_reply("too many lamps gantry.toml does not know");
            }
            let frame_arc = Arc::new(*frame);
            let saved = {
                let st = state.borrow();
                !st.demo_saved.is_empty() && st.demo_saved.contains_key(id.as_str())
            };
            if saved {
                state.borrow_mut().demo_saved.insert(id, Some(frame_arc));
            } else {
                apply_frame_highlight(state, id.as_str(), frame_arc);
            }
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
                let text = st
                    .frames
                    .get(pid_id)
                    .map(|f| f.text.clone())
                    .unwrap_or_default();
                if let Some(lamp) = lamps.iter_mut().find(|l| &l.id == pid_id) {
                    lamp.text = text;
                } else {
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
    }
}

fn handle_quit(state: &Rc<RefCell<BarState>>) {
    let mut st = state.borrow_mut();
    if let Some(hub) = st.ipc_hub.take() {
        hub.lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscribers
            .clear();
    }
    st.ambient_coord.stop();
    st.supervisor.take();
    for s in st.surfaces.drain(..) {
        if let Some(t) = s.tray_ctrl.as_ref() {
            t.dispose();
        }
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

fn demo_frame_for(id: &str, severity: &str) -> Arc<LampFrame> {
    let f = match (id, severity) {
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
    };
    Arc::new(f)
}

fn finish_demo_pulse(state: &Rc<RefCell<BarState>>, pulse_gen: u64) {
    let saved: Vec<(String, Option<Arc<LampFrame>>)> = {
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
                        let real_count = real_frame
                            .inferred_count_badge_cow()
                            .map(|c| c.into_owned());
                        st.prev_highlights.insert(id.clone(), (real_hl, real_count));
                    }
                }
                apply_frame_highlight(state, &id, real_frame);
            }
            None => apply_frame_clear(state, &id),
        }
    }
}

fn schedule_demo_step(
    state: &Rc<RefCell<BarState>>,
    pulse_gen: u64,
    delay_ms: u64,
    id: String,
    frame: Arc<LampFrame>,
) {
    let st_ref = Rc::clone(state);
    glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
        if st_ref.borrow().demo_gen != pulse_gen {
            return;
        }
        apply_frame_highlight(&st_ref, &id, frame);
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
            apply_frame_highlight(state, &id, demo_frame_for(&id, "red"));
        } else {
            apply_frame_highlight(state, &id, demo_frame_for(&id, "amber"));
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
        apply_frame_highlight(state, "switchyard", demo_frame_for("switchyard", "amber"));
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

fn seed_settled_highlights(
    anim: &AnimClock,
    frames: &HashMap<String, Arc<LampFrame>>,
    lamp_widgets: &HashMap<String, LampWidget>,
) {
    for (id, frame) in frames {
        if lamp_widgets.contains_key(id)
            && let Some(tone) = lamp_highlight_tone(id, Some(frame))
        {
            anim.set_highlight_settled(id, tone);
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
    window.set_exclusive_zone(cfg.height);
}

fn make_pill(cfg: &Config, spacing: i32) -> gtk::Box {
    let pill = Pill::new(spacing);
    pill.set_valign(edge_align(cfg.position));
    pill.upcast()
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

/// Drops what lamps last said when a reload removed them or gave them another command,
/// so a removed Points or Logbook does not mark workspaces for good.
fn forget_departed_lamps(st: &mut BarState, next: &BTreeMap<String, Arc<LampConfig>>) {
    let gone: Vec<String> = st
        .lamps_cfg
        .iter()
        .filter(|(id, old)| {
            !st.pushed_ids.contains(*id)
                && next
                    .get(*id)
                    .is_none_or(|new| new.exec.trim() != old.exec.trim())
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in &gone {
        st.frames.remove(id);
        st.prev_highlights.remove(id);
    }
    for s in &st.surfaces {
        s.anim.retain_highlights(|id| !gone.iter().any(|g| g == id));
    }
}

/// Applies gantry.toml to the running bar. On an error the bar keeps what it has.
fn apply_reload(state: &Rc<RefCell<BarState>>, force_rescan: bool) -> anyhow::Result<()> {
    let (mut cfg, _) = Config::load_or_default()?;
    let need_rerender = {
        let mut st = state.borrow_mut();
        if let Some(t) = &st.opts.theme_override {
            cfg.theme = t.clone();
        }
        if let Some(f) = &st.opts.form_override {
            cfg.form = match f.to_ascii_lowercase().as_str() {
                "rail" => BarForm::Rail,
                "island" => BarForm::Island,
                _ => BarForm::Pills,
            };
        }
        if let Some(ws) = &st.opts.ws_style_override {
            cfg.workspaces.style = parse_ws_style(ws).unwrap_or_default();
        }
        if let Some(ls) = &st.opts.lamp_style_override {
            cfg.lamps.style = parse_lamp_style(ls).unwrap_or_default();
        }
        let suite_changed = !st.cfg.suite.eq_ignore_ascii_case(&cfg.suite);
        if suite_changed || force_rescan {
            st.discovered = if cfg.suite.eq_ignore_ascii_case("auto") {
                discover_system_path()
            } else {
                Vec::new()
            };
        }
        let next_lamps = wrap_lamps_cfg(effective_lamps_from(&cfg, &st.discovered));
        let lamps_changed = st.lamps_cfg != next_lamps;
        if let Some(sup) = st.supervisor.as_mut() {
            sup.set_restart_interval(cfg.lamps.restart_interval_secs);
            if lamps_changed {
                sup.reconcile(&next_lamps);
            }
        }
        if lamps_changed {
            forget_departed_lamps(&mut st, &next_lamps);
        }
        let geom_changed = st.cfg.position != cfg.position
            || st.cfg.margins != cfg.margins
            || st.cfg.height != cfg.height;
        let layout_changed = st.cfg.layout != cfg.layout
            || st.cfg.form != cfg.form
            || st.cfg.spacing != cfg.spacing
            || st.cfg.font != cfg.font
            || st.cfg.font_size != cfg.font_size
            || st.cfg.monitors != cfg.monitors
            || st.cfg.overflow != cfg.overflow
            || st.cfg.tray != cfg.tray
            || st.cfg.workspaces.ignore_workspaces != cfg.workspaces.ignore_workspaces
            || st.cfg.workspaces.show_window_icons != cfg.workspaces.show_window_icons
            || geom_changed
            || lamps_changed;
        let ws_style_changed = st.cfg.workspaces.style != cfg.workspaces.style;
        let lamp_style_changed = st.cfg.lamps.style != cfg.lamps.style
            || st.cfg.lamps.show_values != cfg.lamps.show_values;

        if geom_changed {
            let reserved = slot_reserved(&cfg);
            for s in &mut st.surfaces {
                apply_layer_geometry(&s.window, &cfg);
                s.root_box.set_height_request(cfg.height);
                s.root_box.set_valign(edge_align(cfg.position));
                s.reserved = reserved;
            }
        }
        st.track_heat.store(
            cfg.workspaces.style == WorkspaceStyle::Heat,
            Ordering::Relaxed,
        );
        if let Some(th) = st.tray_handle.as_ref() {
            th.set_steam_enabled(cfg.tray.steam_friends);
        }
        st.cfg = cfg;
        st.lamps_cfg = next_lamps;
        let pal_changed = refresh_palette(&mut st);

        if !layout_changed {
            if ws_style_changed {
                let ws_style = st.cfg.workspaces.style;
                for s in &st.surfaces {
                    if let Some(ws) = &s.ws_view {
                        ws.set_style(ws_style, &st.hypr);
                    }
                }
            }
            if pal_changed || lamp_style_changed {
                if st.visible {
                    apply_theme_in_place(&mut st);
                } else {
                    st.dirty_theme_hidden = true;
                }
            }
            false
        } else {
            true
        }
    };
    if need_rerender {
        rerender_all(state);
    }
    Ok(())
}

fn reconcile_monitors(state: &Rc<RefCell<BarState>>) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let list = display.monitors();
    let count = list.n_items();
    let mut live: Vec<(String, (f64, f64), i32, gdk::Monitor)> = Vec::with_capacity(count as usize);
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
        let mon_scale = mon.scale_factor();
        live.push((mon_name, mon_size, mon_scale, mon));
    }

    let (app, cfg, coord, mon_tx, to_create) = {
        let mut st = state.borrow_mut();
        let mut keep = Vec::with_capacity(st.surfaces.len());
        let mut kept_monitors: Vec<gdk::Monitor> = Vec::new();
        for mut s in st.surfaces.drain(..) {
            // Only keep a surface when the exact underlying gdk::Monitor instance is still live, valid, and same scale.
            let matched = live.iter().any(|(n, sz, sc, mon)| {
                s.monitor == *mon
                    && mon.is_valid()
                    && s.monitor_name == *n
                    && s.monitor_size.0 as i32 == sz.0 as i32
                    && s.monitor_size.1 as i32 == sz.1 as i32
                    && s.monitor_scale == *sc
            });
            if matched && !kept_monitors.contains(&s.monitor) {
                kept_monitors.push(s.monitor.clone());
                keep.push(s);
            } else {
                if let Some(sig) = s.mon_geom_sig.take() {
                    s.monitor.disconnect(sig);
                }
                if let Some(sig) = s.mon_scale_sig.take() {
                    s.monitor.disconnect(sig);
                }
                if let Some(t) = s.tray_ctrl.as_ref() {
                    t.dispose();
                }
                for lw in s.lamp_widgets.values() {
                    lw.dispose();
                }
                s.anim.detach();
                s.window.close();
            }
        }
        st.surfaces = keep;
        let to_create: Vec<_> = live
            .into_iter()
            .filter(|(_, _, _, mon)| !kept_monitors.iter().any(|m| m == mon))
            .collect();
        (
            st.app.clone(),
            st.cfg.clone(),
            st.ambient_coord.clone(),
            st.tx.clone(),
            to_create,
        )
    };

    for (mon_name, mon_size, mon_scale, mon) in to_create {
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

        let anim = AnimClock::new_with_coordinator(coord.clone());
        anim.attach(&root_box);
        let reserved = slot_reserved(&cfg);

        let geom_tx = mon_tx.clone();
        let mon_geom_sig = Some(mon.connect_geometry_notify(move |_| {
            let _ = geom_tx.send_blocking(Msg::MonitorsChanged);
        }));
        let scale_tx = mon_tx.clone();
        let mon_scale_sig = Some(mon.connect_scale_factor_notify(move |_| {
            let _ = scale_tx.send_blocking(Msg::MonitorsChanged);
        }));
        let slot = SurfaceSlot {
            monitor: mon,
            mon_geom_sig,
            mon_scale_sig,
            monitor_name: mon_name,
            monitor_size: mon_size,
            monitor_scale: mon_scale,
            reserved,
            window: window.clone(),
            root_box,
            anim,
            lamp_widgets: HashMap::new(),
            groups: HashMap::new(),
            lamp_group: HashMap::new(),
            standalone_pills: HashMap::new(),
            quiet_controls: Vec::new(),
            chevron_color: Rc::new(Cell::new(state.borrow().palette_rgba.dim)),
            ws_view: None,
            window_label: None,
            window_max_chars: 48,
            tray_ctrl: None,
            right_side: None,
            edit_pill: None,
        };
        let idx = {
            let mut st = state.borrow_mut();
            let i = st.surfaces.len();
            st.surfaces.push(slot);
            i
        };
        rebuild_surface_at(state, idx);
        if state.borrow().editing {
            window.add_css_class("gantry-editing");
        }
        if state.borrow().visible {
            window.present();
        }
    }
}

struct BuildOutputs {
    lamp_widgets: HashMap<String, LampWidget>,
    groups: HashMap<String, GroupSlot>,
    lamp_group: HashMap<String, String>,
    standalone_pills: HashMap<String, gtk::Box>,
    quiet_controls: Vec<(gtk::Revealer, gtk::DrawingArea, Rc<Cell<bool>>)>,
    ws_view: Option<WorkspaceView>,
    window_label: Option<gtk::Label>,
    tray_ctrl: Option<TrayPillController>,
    edit_pill: Option<gtk::Box>,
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
        tray_icon_cache,
        shared_art,
        quiet_open,
        editing,
        mon_name,
        mon_size,
        window,
        root_box,
        anim,
        chevron_color,
    ) = {
        let st = state.borrow();
        let Some(s) = st.surfaces.get(idx) else {
            return;
        };
        if let Some(t) = s.tray_ctrl.as_ref() {
            t.dispose();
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
            st.tray_icon_cache.clone(),
            Rc::clone(&st.shared_art),
            st.quiet_open,
            st.editing,
            s.monitor_name.clone(),
            s.monitor_size,
            s.window.clone(),
            s.root_box.clone(),
            s.anim.clone(),
            Rc::clone(&s.chevron_color),
        )
    };

    anim.clear_targets();
    anim.clear_ambient();
    chevron_color.set(palette_rgba.dim);
    let budgets = compute_flex_char_budgets(&cfg, mon_size.0);
    let mut out = BuildOutputs {
        lamp_widgets: HashMap::new(),
        groups: HashMap::new(),
        lamp_group: HashMap::new(),
        standalone_pills: HashMap::new(),
        quiet_controls: Vec::new(),
        ws_view: None,
        window_label: None,
        tray_ctrl: None,
        edit_pill: None,
    };

    let start = build_side(
        state,
        &cfg,
        &palette_rgba,
        &lamps_cfg,
        &frames,
        &hypr,
        &tray_snap,
        tray_handle.as_ref(),
        &tray_icon_cache,
        &shared_art,
        quiet_open,
        editing,
        false,
        &cfg.layout.left,
        &mon_name,
        mon_size,
        budgets[0],
        &window,
        &anim,
        &chevron_color,
        &mut out,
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
            &tray_icon_cache,
            &shared_art,
            quiet_open,
            editing,
            false,
            &cfg.layout.center,
            &mon_name,
            mon_size,
            budgets[0],
            &window,
            &anim,
            &chevron_color,
            &mut out,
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
        &tray_icon_cache,
        &shared_art,
        quiet_open,
        editing,
        true,
        &cfg.layout.right,
        &mon_name,
        mon_size,
        budgets[0],
        &window,
        &anim,
        &chevron_color,
        &mut out,
    );

    populate_root_box(&root_box, &start, center.as_ref(), &end, cfg.position);
    apply_budgets_to_widgets(&out.lamp_widgets, out.window_label.as_ref(), budgets);
    // A lamp that left this surface must not come back in the colors it left with.
    anim.retain_highlights(|id| out.lamp_widgets.contains_key(id));
    seed_settled_highlights(&anim, &frames, &out.lamp_widgets);

    let mut st = state.borrow_mut();
    if let Some(slot) = st.surfaces.get_mut(idx) {
        slot.lamp_widgets = out.lamp_widgets;
        slot.groups = out.groups;
        slot.lamp_group = out.lamp_group;
        slot.standalone_pills = out.standalone_pills;
        slot.quiet_controls = out.quiet_controls;
        slot.ws_view = out.ws_view;
        slot.window_label = out.window_label;
        slot.window_max_chars = budgets[0];
        slot.tray_ctrl = out.tray_ctrl;
        slot.right_side = Some(end);
        slot.edit_pill = out.edit_pill;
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
    lamps_cfg: &BTreeMap<String, Arc<LampConfig>>,
    frames: &HashMap<String, Arc<LampFrame>>,
    hypr: &WorkspaceSnapshot,
    tray_snap: &TraySnapshot,
    tray_handle: Option<&TrayHandle>,
    tray_icon_cache: &TrayIconCache,
    shared_art: &SharedArtCache,
    quiet_open: bool,
    editing: bool,
    is_right_side: bool,
    entries: &[String],
    mon_name: &str,
    mon_size: (f64, f64),
    window_max_chars: i32,
    window: &gtk::ApplicationWindow,
    anim: &AnimClock,
    chevron_color: &Rc<Cell<Rgba>>,
    out: &mut BuildOutputs,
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
            let active_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            let drawer_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            drawer_box.set_margin_start(2);

            let mut configured_members = Vec::new();
            let mut in_drawer = HashSet::new();
            let mut has_any_quiet_capable = false;
            for member in members {
                if cfg.is_hidden_on(mon_name, member) {
                    continue;
                }
                let Some(lcfg) = lamps_cfg.get(member) else {
                    continue;
                };
                configured_members.push(member.clone());
                let frame = frames.get(member);
                let quiet_capable = lcfg.quiet_in.as_deref() == Some(group_name);
                if quiet_capable {
                    has_any_quiet_capable = true;
                }
                let is_quiet_slot =
                    quiet_capable && frame.is_none_or(|f| f.is_quiet(&lcfg.quiet_classes));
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
                if hides_when_empty(member) && is_lamp_hidden(member, frame.map(Arc::as_ref)) {
                    w.set_visible(false);
                }
                out.lamp_widgets.insert(member.clone(), lw);
                if quiet_capable {
                    out.lamp_group.insert(member.clone(), group_name.to_owned());
                }
                if is_quiet_slot {
                    in_drawer.insert(member.clone());
                    drawer_box.append(&w);
                } else {
                    active_box.append(&w);
                }
            }

            pill.append(&active_box);
            let revealer = gtk::Revealer::new();
            revealer.set_transition_type(gtk::RevealerTransitionType::SlideLeft);
            revealer.set_transition_duration(260);
            revealer.set_child(Some(&drawer_box));
            revealer.set_reveal_child(quiet_open);

            let quiet_wrap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            if has_any_quiet_capable {
                let open_cell = Rc::new(Cell::new(quiet_open));
                let chevron = gtk::DrawingArea::new();
                chevron.set_content_width(10);
                chevron.set_content_height((cfg.height - 8).clamp(24, 32));
                chevron.set_halign(gtk::Align::Center);
                chevron.set_valign(gtk::Align::Center);
                let chev_col = Rc::clone(chevron_color);
                let open_draw = Rc::clone(&open_cell);
                chevron.set_draw_func(move |_, cr, w, h| {
                    let cx = w as f64 * 0.5;
                    let cy = h as f64 * 0.5;
                    let half_w = 2.2;
                    let half_h = 4.2;
                    let (dr, dg, db, _) = chev_col.get();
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
                out.quiet_controls
                    .push((revealer.clone(), chevron, open_cell));
                quiet_wrap.append(&handle);
                quiet_wrap.append(&revealer);
                quiet_wrap.set_visible(!in_drawer.is_empty());
                pill.append(&quiet_wrap);
            } else {
                quiet_wrap.set_visible(false);
            }

            let gs = GroupSlot {
                pill: pill.clone(),
                active_box,
                quiet_wrap,
                drawer_box,
                members: configured_members,
                in_drawer,
            };
            apply_group_visibility(&gs, &out.lamp_widgets);
            out.groups.insert(group_name.to_owned(), gs);
            side.append(&pill);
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
                    hypr,
                    overlays,
                    anim.clone(),
                    Rc::new(compositor::focus_workspace),
                );
                let pill = make_pill(cfg, 0);
                pill.append(&view.widget());
                out.ws_view = Some(view);
                side.append(&pill);
            }
            "window" => {
                let pill = make_pill(cfg, 0);
                let lbl = gtk::Label::new(None);
                lbl.add_css_class("gantry-window");
                lbl.set_single_line_mode(true);
                lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
                pill.append(&lbl);
                update_window_label(&lbl, hypr, mon_name, window_max_chars);
                out.window_label = Some(lbl);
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
                    let mut ctrl = TrayPillController::new(pill.clone(), tray_icon_cache.clone());
                    ctrl.update(tray_snap, &cfg.tray, handle, cfg.height);
                    out.tray_ctrl = Some(ctrl);
                    side.append(&pill);
                }
            }
            id => {
                let Some(lcfg) = lamps_cfg.get(id) else {
                    continue;
                };
                let frame = frames.get(id);
                let is_hidden = is_lamp_hidden(id, frame.map(Arc::as_ref));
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
                pill.append(&lw.widget());
                pill.set_visible(!is_hidden);
                out.lamp_widgets.insert(id.to_owned(), lw);
                out.standalone_pills.insert(id.to_owned(), pill.clone());
                side.append(&pill);
            }
        }
    }

    if is_right_side && editing {
        let edit_pill = make_edit_pill(state, cfg);
        out.edit_pill = Some(edit_pill.clone());
        side.append(&edit_pill);
    }

    side
}

fn make_edit_pill(state: &Rc<RefCell<BarState>>, cfg: &Config) -> gtk::Box {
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
    edit_pill
}

fn build_ws_overlays(frames: &HashMap<String, Arc<LampFrame>>) -> WorkspaceOverlays {
    let muted_workspaces = frames
        .get("points")
        .map(|f| {
            if f.muted_workspaces.is_empty() {
                // A Points older than 0.5 says it in its tooltip only.
                parse_muted_workspaces(&f.tooltip)
            } else {
                f.muted_workspaces.clone()
            }
        })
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

fn parse_ws_style(s: &str) -> Option<WorkspaceStyle> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "tape" => WorkspaceStyle::Tape,
        "rail" => WorkspaceStyle::Rail,
        "shapes" => WorkspaceStyle::Shapes,
        "blueprint" => WorkspaceStyle::Blueprint,
        "heat" => WorkspaceStyle::Heat,
        "text" => WorkspaceStyle::Text,
        _ => return None,
    })
}

fn parse_lamp_style(s: &str) -> Option<LampStyle> {
    Some(match s.trim().to_ascii_lowercase().as_str() {
        "instruments" => LampStyle::Instruments,
        "waybar" => LampStyle::Waybar,
        "fresnel" => LampStyle::Fresnel,
        _ => return None,
    })
}

fn active_window_class_title<'a>(
    hypr: &'a WorkspaceSnapshot,
    mon_name: &str,
) -> Option<(&'a str, &'a str)> {
    let active_ws = hypr
        .monitors
        .iter()
        .find(|m| m.name == mon_name)
        .map(|m| m.active_workspace_id)?;
    if let Some(c) = hypr.clients.iter().find(|c| {
        hypr.active_window_address.as_deref() == Some(c.address.as_str())
            && c.workspace_id == active_ws
    }) {
        return Some((&c.class, &c.title));
    }
    let ws = hypr.workspaces.iter().find(|w| w.id == active_ws)?;
    if ws.last_window_title.is_empty() {
        return None;
    }
    let cls = hypr
        .clients
        .iter()
        .find(|c| c.workspace_id == active_ws && c.title == ws.last_window_title)
        .map_or("", |c| c.class.as_str());
    Some((cls, &ws.last_window_title))
}

fn toggle_edit(state: &Rc<RefCell<BarState>>) {
    let mut st = state.borrow_mut();
    st.editing = !st.editing;
    let editing = st.editing;
    let cfg = st.cfg.clone();
    for s in &mut st.surfaces {
        if editing {
            s.window.add_css_class("gantry-editing");
            if s.edit_pill.is_none()
                && let Some(side) = s.right_side.as_ref()
            {
                let ep = make_edit_pill(state, &cfg);
                side.append(&ep);
                s.edit_pill = Some(ep);
            }
        } else {
            s.window.remove_css_class("gantry-editing");
        }
        if let Some(ep) = &s.edit_pill {
            ep.set_visible(editing);
        }
    }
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
            let lcfg = st
                .lamps_cfg
                .get(&id)
                .map(|a| (**a).clone())
                .unwrap_or_default();
            edit::toggle_quiet_park(&mut st.cfg, &lcfg, &id);
            let next_lamps = wrap_lamps_cfg(effective_lamps_from(&st.cfg, &st.discovered));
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
            let next_lamps = wrap_lamps_cfg(effective_lamps_from(&st.cfg, &st.discovered));
            st.lamps_cfg = next_lamps;
            let show_value = st
                .lamps_cfg
                .get(&id)
                .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
            let pal = st.palette_rgba;
            let lamp_style = st.cfg.lamps.style;
            let pos = st.cfg.position;
            let height = st.cfg.height;
            for s in &st.surfaces {
                if let Some(lw) = s.lamp_widgets.get(&id) {
                    lw.update(
                        st.frames.get(&id),
                        &pal,
                        lamp_style,
                        pos,
                        height,
                        show_value,
                    );
                }
            }
        }
        EditAction::SetWsStyle(style) => {
            let mut st = state.borrow_mut();
            st.cfg.workspaces.style = style;
            st.track_heat
                .store(style == WorkspaceStyle::Heat, Ordering::Relaxed);
            for s in &st.surfaces {
                if let Some(ws) = &s.ws_view {
                    ws.set_style(style, &st.hypr);
                }
            }
        }
        EditAction::SetLampStyle(style) => {
            let mut st = state.borrow_mut();
            st.cfg.lamps.style = style;
            let pal = st.palette_rgba;
            let pos = st.cfg.position;
            let height = st.cfg.height;
            for s in &st.surfaces {
                for (id, lw) in &s.lamp_widgets {
                    let show_value = st
                        .lamps_cfg
                        .get(id)
                        .map_or(st.cfg.lamps.show_values, |l| st.cfg.lamp_show_value(l));
                    lw.update(st.frames.get(id), &pal, style, pos, height, show_value);
                }
            }
        }
        EditAction::SetTheme(name) => {
            let mut st = state.borrow_mut();
            if let Some(id) = bar_anchor::palette::ThemeId::parse(&name) {
                let _ = bar_anchor::palette::apply_suite(id, true);
                st.cfg.theme = "lamproom".into();
            } else {
                st.cfg.theme = name;
            }
            if refresh_palette(&mut st) {
                apply_theme_in_place(&mut st);
            }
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
    lcfg: &Arc<LampConfig>,
    frame: Option<&Arc<LampFrame>>,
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
    let id_rc: Rc<str> = Rc::from(id);
    let lw = LampWidget::new(
        Rc::clone(&id_rc),
        Arc::clone(lcfg),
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
                    live_frame.as_deref(),
                    is_parked,
                    show_value,
                    Rc::new(move |act| handle_edit_action(&st_cb, act)),
                );
                return;
            }
            if let Some(cmd) = &cmd_opt {
                let a = anchor_fn(btn.upcast_ref());
                match run_action(cmd, Some(&a), "gantry") {
                    Ok(Some(child)) => crate::reap_action(child, cmd),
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
        let st_rm = Rc::clone(state);
        let gesture = gtk::GestureClick::new();
        gesture.set_button(0);
        gesture.connect_pressed(move |g, _, _, _| {
            if st_rm.borrow().editing {
                return;
            }
            let cmd = match g.current_button() {
                3 => right.as_deref(),
                2 => middle.as_deref(),
                _ => None,
            };
            if let Some(c) = cmd
                && let Some(w) = g.widget()
            {
                let a = anchor_fn(&w);
                match run_action(c, Some(&a), "gantry") {
                    Ok(Some(child)) => crate::reap_action(child, c),
                    Ok(None) => {}
                    Err(e) => eprintln!("gantry-bar: click action failed: {e}"),
                }
            }
        });
        btn.add_controller(gesture);
    }

    if lcfg.on_scroll_up.is_some() || lcfg.on_scroll_down.is_some() {
        let up = lcfg.on_scroll_up.clone();
        let down = lcfg.on_scroll_down.clone();
        // Whole steps only: a touchpad or a high-resolution wheel sends many small
        // events per notch, and each one would run the command.
        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        scroll.connect_scroll(move |_, _, dy| {
            let cmd = if dy < 0.0 {
                up.as_deref()
            } else if dy > 0.0 {
                down.as_deref()
            } else {
                None
            };
            if let Some(c) = cmd {
                match run_action(c, None, "gantry") {
                    Ok(Some(child)) => crate::reap_action(child, c),
                    Ok(None) => {}
                    Err(e) => eprintln!("gantry-bar: scroll action failed: {e}"),
                }
            }
            glib::Propagation::Stop
        });
        btn.add_controller(scroll);
    }

    lw
}

fn update_window_label(lbl: &gtk::Label, hypr: &WorkspaceSnapshot, mon_name: &str, max_chars: i32) {
    let text = active_window_class_title(hypr, mon_name)
        .map(|(cls, title)| {
            let rw = rewrite_window_title_cow(cls, title);
            clamp_chars(&rw, 52)
        })
        .unwrap_or_default();
    if lbl.text().as_str() != text {
        lbl.set_text(&text);
    }
    let target_max = max_chars.max(0);
    if lbl.max_width_chars() != target_max {
        lbl.set_max_width_chars(target_max);
    }
    if let Some(parent) = lbl.parent() {
        let vis = max_chars > 2 && !text.is_empty();
        // Its own flag: is_visible() is false for everything in a hidden bar.
        if parent.get_visible() != vis {
            parent.set_visible(vis);
        }
    }
}

fn clamp_chars(s: &str, max: usize) -> String {
    if max > 0
        && let Some((cut, _)) = s.char_indices().nth(max - 1)
        && s[cut..].chars().nth(1).is_some()
    {
        let mut out = String::with_capacity(cut + '…'.len_utf8());
        out.push_str(&s[..cut]);
        out.push('…');
        return out;
    }
    s.to_owned()
}

struct UnifiedIpcGuard {
    stop: Arc<AtomicBool>,
    wake_wr: RawFd,
    thread: Option<std::thread::JoinHandle<()>>,
    _ctl_cleanup: SocketCleanup,
    _lamps_cleanup: SocketCleanup,
}

impl Drop for UnifiedIpcGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let b = [1u8; 1];
        // SAFETY: wake_wr stays valid until thread joins below.
        unsafe {
            let _ = libc::write(self.wake_wr, b.as_ptr().cast(), 1);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        // SAFETY: thread has joined so wake_wr has no remaining users.
        unsafe {
            libc::close(self.wake_wr);
        }
    }
}

struct PollClient {
    id: u64,
    stream: UnixStream,
    read_buf: Vec<u8>,
    write_buf: VecDeque<u8>,
    is_lamps: bool,
    is_sub: bool,
    read_eof: bool,
    pending_replies: u32,
    discarding_line: bool,
    deadline: Option<Instant>,
    id_cache: HashMap<String, Arc<str>>,
}

fn set_nonblocking_fd(fd: RawFd) {
    // SAFETY: standard POSIX fcntl call on owned fd.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn make_wake_pipe() -> Option<(RawFd, RawFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: fds is a valid 2-int array.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc == 0 {
        Some((fds[0], fds[1]))
    } else {
        None
    }
}

fn start_unified_ipc_server(
    tx: async_channel::Sender<Msg>,
) -> Option<(UnifiedIpcGuard, Arc<Mutex<SubHub>>)> {
    let ctl_path = socket_path()?;
    let lamps_path = lamps_socket_path()?;
    for p in [&ctl_path, &lamps_path] {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(p);
    }
    let ctl_listener = UnixListener::bind(&ctl_path).ok()?;
    let lamps_listener = UnixListener::bind(&lamps_path).ok()?;
    let _ = ctl_listener.set_nonblocking(true);
    let _ = lamps_listener.set_nonblocking(true);
    let (wake_rd, wake_wr) = make_wake_pipe()?;

    let hub = Arc::new(Mutex::new(SubHub {
        subscribers: HashMap::new(),
        replies: VecDeque::new(),
        wake_wr,
    }));
    let stop = Arc::new(AtomicBool::new(false));

    let t_hub = Arc::clone(&hub);
    let t_stop = Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        let mut next_id = 1u64;
        let mut clients: Vec<PollClient> = Vec::new();
        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(16);
        let mut tmp = [0u8; 4096];
        let ctl_fd = ctl_listener.as_raw_fd();
        let lamps_fd = lamps_listener.as_raw_fd();

        while !t_stop.load(Ordering::Acquire) {
            // Pull queued IPC replies and subscriber lines (bounded by MAX_SUB_WRITE_BUF so
            // SubHub's MAX_SUB_QUEUE drops slow subscribers instead of OOMing write_buf).
            let dropped_subs: Vec<u64> = {
                let mut h = t_hub.lock().unwrap_or_else(|e| e.into_inner());
                while let Some((cid, bytes)) = h.replies.pop_front() {
                    if let Some(c) = clients.iter_mut().find(|c| c.id == cid)
                        && !c.is_sub
                    {
                        c.pending_replies = c.pending_replies.saturating_sub(1);
                        c.write_buf.extend(bytes);
                    }
                }
                let mut dropped = Vec::new();
                for c in &mut clients {
                    if c.is_sub {
                        if let Some(q) = h.subscribers.get_mut(&c.id) {
                            while c.write_buf.len() < MAX_SUB_WRITE_BUF
                                && let Some(line) = q.pop_front()
                            {
                                c.write_buf.extend(line.as_bytes());
                            }
                        } else {
                            dropped.push(c.id);
                        }
                    }
                }
                dropped
            };
            // Drop evicted subscribers immediately before entering poll(..., -1).
            if !dropped_subs.is_empty() {
                clients.retain(|c| !dropped_subs.contains(&c.id));
            }

            fds.clear();
            fds.push(libc::pollfd {
                fd: wake_rd,
                events: libc::POLLIN,
                revents: 0,
            });
            fds.push(libc::pollfd {
                fd: ctl_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            fds.push(libc::pollfd {
                fd: lamps_fd,
                events: libc::POLLIN,
                revents: 0,
            });
            let mut min_wait_ms: i32 = -1;
            let now = Instant::now();
            for c in &clients {
                let mut ev = if c.read_eof { 0 } else { libc::POLLIN };
                if !c.write_buf.is_empty() {
                    ev |= libc::POLLOUT;
                }
                fds.push(libc::pollfd {
                    fd: c.stream.as_raw_fd(),
                    events: ev,
                    revents: 0,
                });
                if let Some(dl) = c.deadline {
                    let rem = dl.saturating_duration_since(now).as_millis() as i32;
                    min_wait_ms = if min_wait_ms < 0 {
                        rem.max(1)
                    } else {
                        min_wait_ms.min(rem.max(1))
                    };
                }
            }

            // SAFETY: fds slice contains valid open fds for the duration of poll().
            let rc =
                unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, min_wait_ms) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if t_stop.load(Ordering::Acquire) {
                break;
            }

            if fds[0].revents & libc::POLLIN != 0 {
                let mut drain = [0u8; 64];
                loop {
                    // SAFETY: non-blocking pipe read into valid buffer.
                    let n = unsafe { libc::read(wake_rd, drain.as_mut_ptr().cast(), drain.len()) };
                    if n <= 0 {
                        break;
                    }
                }
            }

            // Accept gantry.sock control clients (capped separately from subscribers).
            if fds[1].revents & libc::POLLIN != 0 {
                loop {
                    match ctl_listener.accept() {
                        Ok((stream, _)) => {
                            let ctl_count =
                                clients.iter().filter(|c| !c.is_lamps && !c.is_sub).count();
                            if ctl_count >= MAX_CTL_CLIENTS {
                                drop(stream);
                                continue;
                            }
                            set_nonblocking_fd(stream.as_raw_fd());
                            let id = next_id;
                            next_id += 1;
                            clients.push(PollClient {
                                id,
                                stream,
                                read_buf: Vec::with_capacity(256),
                                write_buf: VecDeque::new(),
                                is_lamps: false,
                                is_sub: false,
                                read_eof: false,
                                pending_replies: 0,
                                discarding_line: false,
                                deadline: Some(Instant::now() + Duration::from_secs(2)),
                                id_cache: HashMap::new(),
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(10));
                            break;
                        }
                    }
                }
            }

            // Accept lamps.sock push clients (capped, no idle timeout).
            if fds[2].revents & libc::POLLIN != 0 {
                loop {
                    match lamps_listener.accept() {
                        Ok((stream, _)) => {
                            let lamps_count = clients.iter().filter(|c| c.is_lamps).count();
                            if lamps_count >= MAX_LAMPS_CLIENTS {
                                drop(stream);
                                continue;
                            }
                            set_nonblocking_fd(stream.as_raw_fd());
                            let id = next_id;
                            next_id += 1;
                            clients.push(PollClient {
                                id,
                                stream,
                                read_buf: Vec::with_capacity(512),
                                write_buf: VecDeque::new(),
                                is_lamps: true,
                                is_sub: false,
                                read_eof: false,
                                pending_replies: 0,
                                discarding_line: false,
                                deadline: None,
                                id_cache: HashMap::new(),
                            });
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(10));
                            break;
                        }
                    }
                }
            }

            let now = Instant::now();
            let mut drop_indices: Vec<usize> = Vec::new();
            let mut sub_count = clients.iter().filter(|c| c.is_sub).count();
            let num_poll_clients = fds.len() - 3;
            for i in 0..num_poll_clients {
                let rev = fds[3 + i].revents;
                let c = &mut clients[i];
                let mut dead = rev & libc::POLLNVAL != 0;

                let process_line = |c: &mut PollClient, sub_count: &mut usize, dead: &mut bool| {
                    if let Ok(line) = std::str::from_utf8(&c.read_buf) {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            if c.is_lamps {
                                // No per-connection dedup: central apply_frame_highlight handles equality.
                                if let Some((lamp_id, frame)) = parse_push_line(trimmed) {
                                    let id_arc = match c.id_cache.get(&lamp_id) {
                                        Some(a) => Arc::clone(a),
                                        None => {
                                            let a: Arc<str> = Arc::from(lamp_id.as_str());
                                            if c.id_cache.len() < 128 {
                                                c.id_cache.insert(lamp_id, Arc::clone(&a));
                                            }
                                            a
                                        }
                                    };
                                    if tx
                                        .send_blocking(Msg::LampPush {
                                            id: id_arc,
                                            frame: Arc::new(frame),
                                        })
                                        .is_err()
                                    {
                                        *dead = true;
                                    }
                                }
                            } else {
                                match serde_json::from_str::<IpcCommand>(trimmed) {
                                    Ok(IpcCommand::SubscribeLamps) => {
                                        if c.pending_replies > 0 || *sub_count >= MAX_SUB_CLIENTS {
                                            *dead = true;
                                            return;
                                        }
                                        *sub_count += 1;
                                        c.is_sub = true;
                                        c.deadline = None;
                                        if let Ok(mut ack) = serde_json::to_vec(&Reply::Ok) {
                                            ack.push(b'\n');
                                            c.write_buf.extend(ack);
                                        }
                                        t_hub
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .subscribers
                                            .insert(c.id, VecDeque::new());
                                        let _ = tx.send_blocking(Msg::SubscribeLamps(c.id));
                                    }
                                    Ok(cmd) => {
                                        c.pending_replies = c.pending_replies.saturating_add(1);
                                        c.deadline = Some(Instant::now() + Duration::from_secs(4));
                                        let _ = tx.send_blocking(Msg::Ipc(cmd, c.id));
                                    }
                                    Err(_) => {
                                        *dead = true;
                                    }
                                }
                            }
                        }
                    } else if !c.is_lamps {
                        *dead = true;
                    }
                };

                if !dead && !c.read_eof && (rev & libc::POLLIN != 0) {
                    loop {
                        match c.stream.read(&mut tmp) {
                            Ok(0) => {
                                if !c.is_sub && !c.discarding_line && !c.read_buf.is_empty() {
                                    process_line(c, &mut sub_count, &mut dead);
                                    c.read_buf.clear();
                                }
                                if dead || c.is_lamps {
                                    dead = true;
                                } else if c.is_sub
                                    || c.pending_replies > 0
                                    || !c.write_buf.is_empty()
                                {
                                    // Preserve half-closed control clients and subscribers while reply/stream writes.
                                    c.read_eof = true;
                                } else {
                                    dead = true;
                                }
                                break;
                            }
                            Ok(n) => {
                                let slice = &tmp[..n];
                                if c.is_sub {
                                    // Subscribers don't send commands; break after one read so a
                                    // noisy subscriber cannot pin the IPC thread.
                                    break;
                                }
                                let mut start = 0usize;
                                while start < slice.len() {
                                    if let Some(rel) =
                                        slice[start..].iter().position(|&b| b == b'\n')
                                    {
                                        let seg = &slice[start..start + rel];
                                        start += rel + 1;
                                        if c.discarding_line {
                                            c.discarding_line = false;
                                            c.read_buf.clear();
                                            continue;
                                        }
                                        if c.read_buf.len() + seg.len() <= MAX_IPC_LINE_BYTES {
                                            c.read_buf.extend_from_slice(seg);
                                            process_line(c, &mut sub_count, &mut dead);
                                        } else if !c.is_lamps {
                                            dead = true;
                                        }
                                        c.read_buf.clear();
                                        if dead || c.is_sub {
                                            break;
                                        }
                                    } else {
                                        let seg = &slice[start..];
                                        if !c.discarding_line {
                                            if c.read_buf.len() + seg.len() > MAX_IPC_LINE_BYTES {
                                                c.read_buf.clear();
                                                c.discarding_line = true;
                                                if !c.is_lamps {
                                                    dead = true;
                                                    break;
                                                }
                                            } else {
                                                c.read_buf.extend_from_slice(seg);
                                            }
                                        }
                                        break;
                                    }
                                }
                                if dead || c.is_sub {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => {
                                dead = true;
                                break;
                            }
                        }
                    }
                }
                // POLLHUP/POLLERR after draining POLLIN so buffered bytes from a peer that
                // wrote and closed immediately (or has an unread reply) are still processed.
                // Dropping immediately prevents 100% CPU poll() spins on closed ctl clients with pending replies.
                if rev & (libc::POLLHUP | libc::POLLERR) != 0 {
                    dead = true;
                }
                if !dead && !c.write_buf.is_empty() {
                    loop {
                        let (a, b) = c.write_buf.as_slices();
                        let first = if !a.is_empty() { a } else { b };
                        if first.is_empty() {
                            break;
                        }
                        match c.stream.write(first) {
                            Ok(0) => {
                                dead = true;
                                break;
                            }
                            Ok(wrote) => {
                                c.write_buf.drain(..wrote);
                                break;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => {
                                dead = true;
                                break;
                            }
                        }
                    }
                }
                if !dead
                    && c.read_eof
                    && !c.is_lamps
                    && !c.is_sub
                    && c.pending_replies == 0
                    && c.write_buf.is_empty()
                {
                    dead = true;
                }
                if !dead && !c.is_lamps && !c.is_sub && c.deadline.is_some_and(|dl| now >= dl) {
                    dead = true;
                }
                if dead {
                    drop_indices.push(i);
                }
            }

            if !drop_indices.is_empty() {
                let mut h = t_hub.lock().unwrap_or_else(|e| e.into_inner());
                for idx in drop_indices.into_iter().rev() {
                    let c = clients.swap_remove(idx);
                    if c.is_sub {
                        h.subscribers.remove(&c.id);
                    }
                }
            }
        }
        // SAFETY: thread owns wake_rd exclusively.
        unsafe {
            libc::close(wake_rd);
        }
    });

    Some((
        UnifiedIpcGuard {
            stop,
            wake_wr,
            thread: Some(thread),
            _ctl_cleanup: SocketCleanup(ctl_path),
            _lamps_cleanup: SocketCleanup(lamps_path),
        },
        hub,
    ))
}

fn run_shoot(state: &Rc<RefCell<BarState>>, out_path: PathBuf) {
    let (app, cfg, palette_rgba, lamps_cfg, frames, hypr, shared_art, tray_icon_cache) = {
        let st = state.borrow();
        (
            st.app.clone(),
            st.cfg.clone(),
            st.palette_rgba,
            st.lamps_cfg.clone(),
            st.frames.clone(),
            st.hypr.clone(),
            Rc::clone(&st.shared_art),
            st.tray_icon_cache.clone(),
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
    let shoot_chev = Rc::new(Cell::new(palette_rgba.dim));
    let budgets = compute_flex_char_budgets(&cfg, mon_size.0);
    let mut out = BuildOutputs {
        lamp_widgets: HashMap::new(),
        groups: HashMap::new(),
        lamp_group: HashMap::new(),
        standalone_pills: HashMap::new(),
        quiet_controls: Vec::new(),
        ws_view: None,
        window_label: None,
        tray_ctrl: None,
        edit_pill: None,
    };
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
        &tray_icon_cache,
        &shared_art,
        false,
        false,
        false,
        &cfg.layout.left,
        "DP-3",
        mon_size,
        budgets[0],
        &window,
        &shoot_anim,
        &shoot_chev,
        &mut out,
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
            &tray_icon_cache,
            &shared_art,
            false,
            false,
            false,
            &cfg.layout.center,
            "DP-3",
            mon_size,
            budgets[0],
            &window,
            &shoot_anim,
            &shoot_chev,
            &mut out,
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
        &tray_icon_cache,
        &shared_art,
        false,
        false,
        true,
        &cfg.layout.right,
        "DP-3",
        mon_size,
        budgets[0],
        &window,
        &shoot_anim,
        &shoot_chev,
        &mut out,
    );
    populate_root_box(&root, &start, center.as_ref(), &end, cfg.position);
    apply_budgets_to_widgets(&out.lamp_widgets, out.window_label.as_ref(), budgets);
    seed_settled_highlights(&shoot_anim, &frames, &out.lamp_widgets);
    backdrop.append(&root);
    window.set_child(Some(&backdrop));
    window.present();

    let max_h = cfg.height;
    let captured = Rc::new(Cell::new(false));
    let lamps_rc = Rc::new(RefCell::new(out.lamp_widgets));
    let do_capture = {
        let captured = Rc::clone(&captured);
        let app_quit = app.clone();
        let root_chk = root.clone();
        let start_chk = start.clone();
        let end_chk = end.clone();
        let backdrop_cap = backdrop.clone();
        let root_cap = root.clone();
        let win_cap = window.clone();
        let out_p = out_path;
        let lamps_rc = Rc::clone(&lamps_rc);
        Rc::new(move || {
            if captured.replace(true) {
                return;
            }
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
            for (id, lw) in lamps_rc.borrow().iter() {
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
            let res = if root_cap.width() <= 0 || root_cap.height() <= 0 {
                Err(anyhow::anyhow!("shoot timed out before layout completed"))
            } else {
                save_widget_png(&backdrop_cap, &win_cap, &out_p)
            };
            for lw in lamps_rc.borrow().values() {
                lw.dispose();
            }
            if let Err(e) = res {
                eprintln!("gantry-bar --shoot failed: {e}");
                std::process::exit(1);
            }
            win_cap.close();
            app_quit.quit();
        })
    };

    // Capture right after layout + 2 frame-clock ticks (300 ms fallback).
    let tick_count = Rc::new(Cell::new(0u8));
    let cap_tick = Rc::clone(&do_capture);
    let root_tick = root.clone();
    let win_tick = window.clone();
    window.add_tick_callback(move |_, _| {
        if root_tick.width() > 0 && root_tick.height() > 0 && win_tick.renderer().is_some() {
            let n = tick_count.get().saturating_add(1);
            tick_count.set(n);
            if n >= 2 {
                let cap = Rc::clone(&cap_tick);
                glib::idle_add_local_once(move || cap());
                return glib::ControlFlow::Break;
            }
        }
        glib::ControlFlow::Continue
    });

    if std::env::var_os("GDK_BACKEND").as_deref() == Some(std::ffi::OsStr::new("broadway")) {
        let bw_ready = Rc::new(Cell::new(0u8));
        let cap_bw = Rc::clone(&do_capture);
        let root_bw = root.clone();
        let win_bw = window.clone();
        glib::timeout_add_local(Duration::from_millis(16), move || {
            if root_bw.width() > 0 && root_bw.height() > 0 && win_bw.renderer().is_some() {
                let n = bw_ready.get().saturating_add(1);
                bw_ready.set(n);
                if n >= 2 {
                    cap_bw();
                    return glib::ControlFlow::Break;
                }
            }
            glib::ControlFlow::Continue
        });
    }

    let cap_fb = do_capture;
    glib::timeout_add_local_once(Duration::from_millis(300), move || {
        cap_fb();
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

/// Returns `[window_chars, tannoy_chars, timetable_chars]` with zero heap allocations.
fn compute_flex_char_budgets(cfg: &Config, mon_w: f64) -> [i32; 3] {
    let fixed_estimate_px = if mon_w >= 2000.0 { 1120.0 } else { 940.0 };
    compute_flex_char_budgets_with(cfg, mon_w, fixed_estimate_px)
}

fn compute_flex_char_budgets_with(cfg: &Config, mon_w: f64, fixed_estimate_px: f64) -> [i32; 3] {
    let available = (mon_w - (cfg.margins[1] + cfg.margins[3]) as f64).max(200.0);
    let flex_budget = (available - fixed_estimate_px).max(160.0);
    let slots = [
        FlexSlot {
            min_w: 0.0,
            pref_w: 440.0,
            priority: shrink_priority(cfg, "window", 10),
        },
        FlexSlot {
            min_w: 110.0,
            pref_w: 360.0,
            priority: shrink_priority(cfg, "tannoy", 20),
        },
        FlexSlot {
            min_w: 165.0,
            pref_w: 320.0,
            priority: shrink_priority(cfg, "timetable", 30),
        },
    ];
    let widths = solve_widths_array(flex_budget, &slots);
    let char_px = (cfg.font_size.max(9) as f64 * 0.62).max(6.0);
    [
        ((widths[0] / char_px).floor() as i32).clamp(0, 52),
        ((widths[1] / char_px).floor() as i32).clamp(12, 42),
        ((widths[2] / char_px).floor() as i32).clamp(18, 44),
    ]
}

fn apply_budgets_to_widgets(
    lamp_widgets: &HashMap<String, LampWidget>,
    window_label: Option<&gtk::Label>,
    budgets: [i32; 3],
) {
    if let Some(lbl) = window_label {
        let chars = budgets[0];
        lbl.set_max_width_chars(chars.max(0));
        if let Some(parent) = lbl.parent() {
            parent.set_visible(chars > 2 && !lbl.text().is_empty());
        }
    }
    if let Some(lw) = lamp_widgets.get("tannoy") {
        lw.set_overflow_max_chars(Some(budgets[1]));
    }
    if let Some(lw) = lamp_widgets.get("timetable") {
        lw.set_overflow_max_chars(Some(budgets[2]));
    }
}

fn write_demo_art() -> Option<PathBuf> {
    let base = std::env::var_os("GANTRY_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let _ = std::fs::create_dir_all(&base);
    let path = base.join("gantry-demo-art.png");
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

fn demo_frames() -> HashMap<String, Arc<LampFrame>> {
    let mk = |text: &str, class: &str, tooltip: &str| {
        Arc::new(LampFrame {
            text: text.into(),
            class: ClassField::One(class.into()),
            tooltip: tooltip.into(),
            ..Default::default()
        })
    };
    let tannoy_text = match write_demo_art() {
        Some(p) => format!("\0icon\x1f{}\nMarlow Fen - Paper Lanterns", p.display()),
        None => "Marlow Fen - Paper Lanterns".into(),
    };
    let mut m = HashMap::new();
    m.insert(
        "tannoy".into(),
        Arc::new(LampFrame {
            text: tannoy_text,
            class: ClassField::One("playing progress-66".into()),
            tooltip: "Spotify".into(),
            progress: Some(0.66),
            ..Default::default()
        }),
    );
    m.insert(
        "roundhouse".into(),
        Arc::new(LampFrame {
            text: "●".into(),
            class: ClassField::One("calm".into()),
            tooltip: "FROSTYARCH calm · 54/95 C".into(),
            rings: vec![0.28, 0.44, 0.36],
            ..Default::default()
        }),
    );
    m.insert(
        "switchyard".into(),
        Arc::new(LampFrame {
            text: "◆".into(),
            class: ClassField::One("building".into()),
            tooltip: "dxt: skill-clips (rime)".into(),
            aspect: Some("amber".into()),
            steps: vec![0.9, 0.65, 0.4],
            ..Default::default()
        }),
    );
    m.insert("waybill".into(), mk("▤ 1", "needs-you", "1 open decision"));
    m.insert(
        "broker".into(),
        Arc::new(LampFrame {
            text: "◈".into(),
            class: ClassField::One("held".into()),
            tooltip: "2 active grants".into(),
            grants: vec![0.72],
            ..Default::default()
        }),
    );
    m.insert("tablet".into(), mk("◇", "held", "VPN probe ok"));
    m.insert(
        "logbook".into(),
        Arc::new(LampFrame {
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
        }),
    );
    m.insert(
        "tender".into(),
        Arc::new(LampFrame {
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
        }),
    );
    m.insert(
        "points".into(),
        Arc::new(LampFrame {
            text: "◁ Desk 50%".into(),
            class: ClassField::One("frost".into()),
            tooltip: "Desk speakers 50%\nMuted workspaces: 10".into(),
            vol: Some(0.50),
            ..Default::default()
        }),
    );
    m.insert(
        "coupler".into(),
        Arc::new(LampFrame {
            text: "▫ 85%".into(),
            class: ClassField::One("quiet".into()),
            tooltip: "MX Master 3S 85%\nKey lights on".into(),
            bat: Some(0.85),
            kelvin: Some(4200),
            ..Default::default()
        }),
    );
    m.insert(
        "coupler-drives".into(),
        Arc::new(LampFrame {
            text: "\u{f02ca} 38.4 MB/s".into(),
            class: ClassField::Many(vec!["amber".into(), "flushing".into()]),
            tooltip: "CAMERA_SD (64.0 GiB) flushing".into(),
            ..Default::default()
        }),
    );
    m.insert("telegraph".into(), mk("◔ 2", "frost", "2 unread"));
    m.insert("lineside".into(), mk("▣ 3", "quiet", "3 shots today"));
    m.insert("layover".into(), mk("☾", "armed", "armed"));
    m.insert("daypress".into(), mk("❧", "armed", "Nord plate active"));
    m.insert("concourse".into(), mk("▤", "recording", "clipboard active"));
    m.insert(
        "timetable".into(),
        Arc::new(LampFrame {
            text: "<span color='#B48EAD'>19:16</span>  Standup 7m".into(),
            class: ClassField::One("soon".into()),
            tooltip: "Next meeting in 7m".into(),
            strip: Some(Box::new(DayStrip {
                now: 0.56,
                events: vec![[0.12, 0.22], [0.34, 0.44], [0.78, 0.86]],
                next: Some([0.60, 0.72]),
                focus: None,
            })),
            ..Default::default()
        }),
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
        let wide = compute_flex_char_budgets_with(&cfg, 2560.0, 1120.0);
        assert_eq!(wide[0], 47);
        assert_eq!(wide[1], 38);
        assert_eq!(wide[2], 34);

        let narrow = compute_flex_char_budgets_with(&cfg, 1366.0, 940.0);
        assert_eq!(narrow[0], 0);
        assert!(narrow[1] < wide[1]);
        assert!(narrow[2] >= 18);

        let char_px = cfg.font_size as f64 * 0.62;
        let used_narrow =
            940.0 + (narrow[0] as f64 + narrow[1] as f64 + narrow[2] as f64) * char_px;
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

    #[test]
    fn coupler_drives_hides_when_missing_empty_or_offline() {
        assert!(is_lamp_hidden("coupler-drives", None));
        let stopped = LampFrame::parse_line(
            r#"{"text":"","class":["stopped"],"alt":"stopped","tooltip":"Nothing is playing"}"#,
        )
        .unwrap();
        assert!(is_lamp_hidden("tannoy", Some(&stopped)));
        assert!(!is_lamp_hidden("roundhouse", Some(&stopped)));
        let empty =
            LampFrame::parse_line(r#"{"text":"","class":["empty"],"alt":"empty","tooltip":""}"#)
                .unwrap();
        assert!(is_lamp_hidden("coupler-drives", Some(&empty)));
        let offline = LampFrame::parse_line(
            r#"{"text":"","class":["offline"],"alt":"offline","tooltip":"Coupler is not running"}"#,
        )
        .unwrap();
        assert!(is_lamp_hidden("coupler-drives", Some(&offline)));
        assert!(!is_lamp_hidden("coupler", Some(&offline)));

        let mounted = LampFrame::parse_line(
            r#"{"text":"\udb80\udf2a","class":["frost","mounted"],"alt":"mounted","tooltip":"SD"}"#,
        )
        .unwrap();
        assert!(!is_lamp_hidden("coupler-drives", Some(&mounted)));
        let flushing = LampFrame::parse_line(
            r#"{"text":"\udb80\udf2a 38.4 MB/s","class":["amber","flushing"],"alt":"flushing","tooltip":"SD"}"#,
        )
        .unwrap();
        assert!(!is_lamp_hidden("coupler-drives", Some(&flushing)));
    }

    #[test]
    fn group_visibility_tracks_own_flags_across_drawer_and_hidden_transitions() {
        let members = vec!["a".to_owned(), "b".to_owned()];
        let mut in_drawer = HashSet::new();
        let mut own: HashMap<&str, bool> = [("a", true), ("b", true)].into_iter().collect();

        // A: nothing quiet at build, then `b` moves to drawer.
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (false, true)
        );
        in_drawer.insert("b".to_owned());
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (true, true)
        );
        // A2: `a` moves to drawer too; pill stays shown because drawer is visible.
        in_drawer.insert("a".to_owned());
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (true, true)
        );
        // A3: `a` returns to active; drawer stays visible because `b` is visible in it.
        in_drawer.remove("a");
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (true, true)
        );
        // B: drawer member hidden, then shown again.
        own.insert("b", false);
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (false, true)
        );
        own.insert("b", true);
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (true, true)
        );
        // Both members hidden -> drawer and pill both hide.
        own.insert("a", false);
        own.insert("b", false);
        assert_eq!(
            group_container_visibility(&members, &in_drawer, |m| own[m]),
            (false, false)
        );

        // C/D: group with only coupler-drives transitions hidden -> mounted -> ejected -> remounted.
        let drives_only = vec!["coupler-drives".to_owned()];
        let empty_drawer = HashSet::new();
        assert_eq!(
            group_container_visibility(&drives_only, &empty_drawer, |_| false),
            (false, false)
        );
        assert_eq!(
            group_container_visibility(&drives_only, &empty_drawer, |_| true),
            (false, true)
        );
        assert_eq!(
            group_container_visibility(&drives_only, &empty_drawer, |_| false),
            (false, false)
        );
        assert_eq!(
            group_container_visibility(&drives_only, &empty_drawer, |_| true),
            (false, true)
        );

        // Stray non-member entry in in_drawer does not force drawer open.
        let mut stray = HashSet::new();
        stray.insert("not-a-member".to_owned());
        assert_eq!(
            group_container_visibility(&drives_only, &stray, |_| true),
            (false, true)
        );
    }
}
