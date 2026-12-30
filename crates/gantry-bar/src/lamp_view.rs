//! Reusable micro-instrument lamp widget supporting 3 full-bar styles:
//! `instruments` (native Cairo gauges/meters), `waybar` (classic glyph + text),
//! and `fresnel` (compact glowing railway signal lenses).
//!
//! Updates **in-place** with zero `LampFrame` deep clones, caches settled backdrops
//! and negative cover-art lookups, splits the 11x11 EQ badge from static album art,
//! constrains the chrome underline strip, and instantiates optional sub-widgets lazily.

use crate::anim::{AnimClock, LampAmbient, sheen_band_in_bounds};
use crate::gsk_view::GskView;
use crate::peek::{PeekHandle, attach_hover_peek};
use bar_anchor::Anchor;
use gantry::runner::run_action;
use gantry_core::config::{BarPosition, LampConfig, LampStyle};
use gantry_core::protocol::{DayStrip, LampAction, LampFrame, LampTone, Tank};
use gantry_core::spring::ease_out_cubic;
use gantry_core::theme::{PaletteId, PaletteRgba, Rgba};
use gtk::{cairo, gdk, graphene, gsk, prelude::*};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ART_REV: AtomicU64 = AtomicU64::new(1);
static NEXT_ART_USE: AtomicU64 = AtomicU64::new(1);

fn next_art_rev() -> u64 {
    NEXT_ART_REV.fetch_add(1, Ordering::Relaxed)
}

fn next_art_use() -> u64 {
    NEXT_ART_USE.fetch_add(1, Ordering::Relaxed)
}

/// What Tannoy ends its text with to ask for a redraw (a zero-width space).
const REDRAW_MARK: char = '\u{200b}';
const MAX_ART_CACHE_ENTRIES: usize = 8;
const MAX_ART_FILE_DIM: i32 = 8192;
const MAX_STRIP_EVENTS: usize = 256;
const MAX_LOGBOOK_MARKS: usize = 256;
const MAX_LAMP_ACTIONS: usize = 16;

/// Decoded, prescaled cover-art cache entry shared across all monitor surfaces.
/// Keyed by `(path, target_px)` with file `(mtime, len, ino)` validation so
/// same-path overwrites reload immediately while unchanged `blank.png` hits cache.
pub struct ArtCacheEntry {
    rev: u64,
    last_used: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    len: u64,
    ino: u64,
    in_memory: bool,
    tex: Option<gdk::Texture>,
}

/// Bounded shared cover-art texture cache across all monitor surfaces.
pub type SharedArtCache = Rc<RefCell<HashMap<(PathBuf, i32), ArtCacheEntry>>>;

fn evict_lru_art(map: &mut HashMap<(PathBuf, i32), ArtCacheEntry>, incoming: &(PathBuf, i32)) {
    if map.len() < MAX_ART_CACHE_ENTRIES || map.contains_key(incoming) {
        return;
    }
    let victim = map
        .iter()
        .filter(|(_, e)| !e.in_memory)
        .min_by_key(|(_, e)| e.last_used)
        .or_else(|| map.iter().min_by_key(|(_, e)| e.last_used))
        .map(|(k, _)| k.clone());
    if let Some(k) = victim {
        map.remove(&k);
    }
}

#[inline]
fn to_gdk_rgba(c: Rgba, alpha: f64) -> gdk::RGBA {
    gdk::RGBA::new(c.0 as f32, c.1 as f32, c.2 as f32, (c.3 * alpha) as f32)
}

#[inline]
fn rounded_rect_gsk(x: f32, y: f32, w: f32, h: f32, r: f32) -> gsk::RoundedRect {
    let sz = graphene::Size::new(r, r);
    gsk::RoundedRect::new(graphene::Rect::new(x, y, w, h), sz, sz, sz, sz)
}

#[cfg(unix)]
fn file_stamp(meta: &std::fs::Metadata) -> (i64, u32, u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let mtime = meta.modified().ok();
    let (secs, nanos) = mtime
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()));
    (secs, nanos, meta.len(), meta.ino())
}

#[cfg(not(unix))]
fn file_stamp(meta: &std::fs::Metadata) -> (i64, u32, u64, u64) {
    let mtime = meta.modified().ok();
    let (secs, nanos) = mtime
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()));
    (secs, nanos, meta.len(), 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SwitchyardAspect {
    Red,
    Amber,
    #[default]
    Green,
    /// No light: Switchyard does not answer.
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DrivesAspect {
    #[default]
    Quiet,
    Mounted,
    Flushing,
    Locked,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TabletAspect {
    #[default]
    Off,
    Eth,
    Wifi,
    VpnEth,
    VpnWifi,
    Portal,
    Down,
}

#[derive(Debug, Clone, PartialEq)]
struct CachedLampVisual {
    tone: LampTone,
    highlight: Option<LampTone>,
    inverted: bool,
    sheen_mode: SheenMode,
    is_playing: bool,
    has_chrome: bool,
    progress: Option<f64>,
    rings: [f64; 3],
    aspect: SwitchyardAspect,
    tablet_aspect: TabletAspect,
    tablet_pct: Option<f64>,
    broker_fill: f64,
    broker_asking: bool,
    logbook_active: bool,
    logbook_recording: bool,
    logbook_note: LogbookNote,
    logbook_problem: bool,
    logbook_levels: [Option<f64>; 5],
    logbook_marks: Vec<f64>,
    tanks: Vec<Tank>,
    tender_locked: bool,
    points_vol: f64,
    points_muted: bool,
    /// `None` with no reading: the gauge is drawn empty.
    coupler_bat: Option<f64>,
    coupler_tone: LampTone,
    /// Bluetooth is off or missing: the gauge is crossed out.
    coupler_off: bool,
    coupler_lights_on: bool,
    drives_aspect: DrivesAspect,
    depot_light: bool,
    freight_pct: Option<u8>,
    freight_mounted: bool,
    freight_conflict: bool,
    strip: Option<Box<DayStrip>>,
}

/// Three empty tracks: Roundhouse is offline, or not heard from yet.
const NO_RINGS: [f64; 3] = [-1.0; 3];

impl Default for CachedLampVisual {
    fn default() -> Self {
        Self {
            tone: LampTone::Dim,
            highlight: None,
            inverted: false,
            sheen_mode: SheenMode::None,
            is_playing: false,
            has_chrome: false,
            progress: None,
            rings: NO_RINGS,
            aspect: SwitchyardAspect::Green,
            tablet_aspect: TabletAspect::Off,
            tablet_pct: None,
            broker_fill: 0.0,
            broker_asking: false,
            logbook_active: false,
            logbook_recording: false,
            logbook_note: LogbookNote::Idle,
            logbook_problem: false,
            logbook_levels: [None; 5],
            logbook_marks: Vec::new(),
            tanks: Vec::new(),
            tender_locked: false,
            points_vol: 0.5,
            points_muted: false,
            coupler_bat: None,
            coupler_tone: LampTone::Dim,
            coupler_off: false,
            coupler_lights_on: false,
            drives_aspect: DrivesAspect::Quiet,
            depot_light: false,
            freight_pct: None,
            freight_mounted: false,
            freight_conflict: false,
            strip: None,
        }
    }
}

impl CachedLampVisual {
    fn ambient_for(&self, eq_visible: bool) -> LampAmbient {
        LampAmbient {
            sheen: self.sheen_mode,
            art_playing: eq_visible,
        }
    }

    fn canvas_eq(&self, other: &Self, id: &str, style: LampStyle) -> bool {
        match style {
            LampStyle::Waybar => true,
            LampStyle::Fresnel => self.tone == other.tone && self.inverted == other.inverted,
            LampStyle::Instruments => {
                if self.tone != other.tone || self.inverted != other.inverted {
                    return false;
                }
                match id {
                    "roundhouse" => self.rings == other.rings,
                    "switchyard" => self.aspect == other.aspect,
                    "broker" => {
                        self.broker_fill == other.broker_fill
                            && self.broker_asking == other.broker_asking
                    }
                    "logbook" => {
                        self.logbook_active == other.logbook_active
                            && self.logbook_recording == other.logbook_recording
                            && self.logbook_note == other.logbook_note
                            && self.logbook_problem == other.logbook_problem
                            && self.logbook_levels == other.logbook_levels
                    }
                    "tender" => {
                        self.tanks == other.tanks && self.tender_locked == other.tender_locked
                    }
                    "points" => {
                        self.points_vol == other.points_vol
                            && self.points_muted == other.points_muted
                    }
                    "coupler" => {
                        self.coupler_bat == other.coupler_bat
                            && self.coupler_tone == other.coupler_tone
                            && self.coupler_off == other.coupler_off
                            && self.coupler_lights_on == other.coupler_lights_on
                    }
                    "coupler-drives" => self.drives_aspect == other.drives_aspect,
                    "depot" => self.depot_light == other.depot_light,
                    "freight" => {
                        self.freight_pct == other.freight_pct
                            && self.freight_mounted == other.freight_mounted
                            && self.freight_conflict == other.freight_conflict
                    }
                    "tablet" => {
                        self.tablet_aspect == other.tablet_aspect
                            && self.tablet_pct == other.tablet_pct
                    }
                    _ => true,
                }
            }
        }
    }
}

/// How one of Tender's tanks is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TankPaint {
    Out,
    Low,
    Ok,
    /// An old reading: still the best guess, drawn fainter.
    Stale,
    /// Only the outline.
    Empty,
}

/// Tender decides what counts as low or out. The levels are only judged here for a Tender too
/// old to say.
fn tank_paint(tank: &Tank) -> TankPaint {
    match tank.status.as_deref() {
        Some("out") => TankPaint::Out,
        Some("low") => TankPaint::Low,
        Some("ok") => TankPaint::Ok,
        Some("stale") => TankPaint::Stale,
        Some("unknown") => TankPaint::Empty,
        _ if tank.fill < 0.08 => TankPaint::Out,
        _ if tank.fill < 0.25 => TankPaint::Low,
        _ => TankPaint::Ok,
    }
}

fn compute_visual(id: &str, frame: Option<&LampFrame>) -> CachedLampVisual {
    let tone = frame.map_or(LampTone::Dim, |f| f.tone_for(id));
    let highlight = lamp_highlight_tone_for(id, tone);
    let inverted = highlight == Some(LampTone::Red);
    let sheen_mode = lamp_sheen_mode_for(id, frame, highlight);
    let is_playing = id == "tannoy" && frame.is_some_and(|f| f.has_class("playing"));
    let progress = (id == "tannoy")
        .then(|| frame.and_then(LampFrame::inferred_progress))
        .flatten();
    let strip = (id == "timetable")
        .then(|| {
            frame.and_then(|f| f.strip.as_deref()).map(|s| {
                let mut cloned = s.clone();
                if cloned.events.len() > MAX_STRIP_EVENTS {
                    cloned.events.truncate(MAX_STRIP_EVENTS);
                }
                Box::new(cloned)
            })
        })
        .flatten();
    let logbook_recording = id == "logbook"
        && frame.is_some_and(|f| f.has_class("recording") || f.has_class("dictating"));
    let logbook_marks = if id == "logbook"
        && let Some(f) = frame
        && f.has_class("recording")
        && !f.marks.is_empty()
    {
        let n = f.marks.len().min(MAX_LOGBOOK_MARKS);
        f.marks[..n].to_vec()
    } else {
        Vec::new()
    };
    let has_chrome = progress.is_some() || strip.is_some() || !logbook_marks.is_empty();

    let rings = if id == "roundhouse" {
        frame
            .and_then(LampFrame::inferred_roundhouse_rings)
            .unwrap_or(NO_RINGS)
    } else {
        NO_RINGS
    };
    let aspect = if id == "switchyard" && frame.is_none_or(|f| f.has_class("offline")) {
        // Nobody to ask is not "all quiet".
        SwitchyardAspect::Dark
    } else if id == "switchyard" {
        match frame.and_then(|f| f.aspect.as_deref()) {
            Some("red") => SwitchyardAspect::Red,
            Some("amber") => SwitchyardAspect::Amber,
            Some(_) => SwitchyardAspect::Green,
            None => match tone {
                LampTone::Red => SwitchyardAspect::Red,
                LampTone::Yellow | LampTone::Orange => SwitchyardAspect::Amber,
                _ => SwitchyardAspect::Green,
            },
        }
    } else {
        SwitchyardAspect::Green
    };
    let (broker_fill, broker_asking) = if id == "broker" {
        let fill = frame
            .and_then(|f| {
                f.grants
                    .first()
                    .copied()
                    .or(f.ring)
                    .or_else(|| f.percentage.map(|p| p / 100.0))
            })
            .unwrap_or(0.0);
        let asking = frame.is_some_and(|f| f.asking || f.has_class("asking"));
        (fill, asking)
    } else {
        (0.0, false)
    };
    let lb_active = id == "logbook" && logbook_active(frame);
    let mut logbook_levels = [None; 5];
    if lb_active && let Some(f) = frame {
        for (i, slot) in logbook_levels.iter_mut().enumerate() {
            *slot = f.levels.get(i).copied();
        }
    }
    let tanks = if id == "tender" {
        frame
            .map(|f| f.inferred_tender_tanks_cow().into_owned())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let (points_vol, points_muted) = if id == "points" {
        let vol = frame
            .and_then(LampFrame::inferred_points_vol)
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        let muted = frame.is_some_and(|f| f.has_class("muted") || f.has_class("warn"));
        (vol, muted)
    } else {
        (0.5, false)
    };
    let coupler = frame.filter(|_| id == "coupler");
    let coupler_bat = coupler.and_then(LampFrame::inferred_coupler_bat);
    let coupler_tone = coupler.map_or(LampTone::Dim, LampFrame::tone);
    let coupler_off = coupler.is_some_and(|f| {
        ["bluetooth-off", "bluetooth-missing", "offline"]
            .iter()
            .any(|c| f.has_class(c))
    });
    let coupler_lights_on = coupler.is_some_and(LampFrame::inferred_coupler_lights_on);
    let drives_aspect = if id == "coupler-drives" {
        match frame {
            Some(f) if f.has_class("blocked") || f.has_class("error") || f.has_class("red") => {
                DrivesAspect::Blocked
            }
            Some(f) if f.has_class("flushing") => DrivesAspect::Flushing,
            Some(f) if f.has_class("locked") => DrivesAspect::Locked,
            Some(f) if f.has_class("mounted") || f.has_class("frost") => DrivesAspect::Mounted,
            _ => DrivesAspect::Quiet,
        }
    } else {
        DrivesAspect::Quiet
    };

    let depot_light = id == "depot" && frame.is_some_and(|f| f.has_class("light"));
    let (freight_pct, freight_mounted, freight_conflict) = if id == "freight" {
        let pct = frame
            .and_then(|f| f.percentage)
            .filter(|p| p.is_finite())
            .map(|p| p.round().clamp(0.0, 100.0) as u8);
        let mounted = frame.is_some_and(|f| f.has_class("mounted"));
        let conflict = frame.is_some_and(|f| f.has_class("conflict") || f.has_class("stop"));
        (pct, mounted, conflict)
    } else {
        (None, false, false)
    };
    let (tablet_aspect, tablet_pct) = if id == "tablet" {
        let asp = match frame.and_then(|f| f.aspect.as_deref()) {
            Some("portal") => TabletAspect::Portal,
            Some("down") => TabletAspect::Down,
            Some("vpn-wifi") => TabletAspect::VpnWifi,
            Some("vpn-eth") => TabletAspect::VpnEth,
            Some("wifi") => TabletAspect::Wifi,
            Some("eth") => TabletAspect::Eth,
            Some("off") => TabletAspect::Off,
            _ => match frame {
                Some(f) if f.has_class("portal") => TabletAspect::Portal,
                Some(f) if f.has_class("down") => TabletAspect::Down,
                Some(f) if f.has_class("wifi-ok") => TabletAspect::Wifi,
                Some(f) if f.has_class("lan-ok") => TabletAspect::Eth,
                Some(f)
                    if f.has_class("held")
                        || f.has_class("unchecked")
                        || f.has_class("stale")
                        || f.has_class("degraded")
                        || f.has_class("connecting")
                        || f.has_class("signin")
                        || f.has_class("asking")
                        || f.has_class("failed")
                        || f.has_class("dropped")
                        || f.has_class("broken") =>
                {
                    TabletAspect::VpnEth
                }
                _ => TabletAspect::Off,
            },
        };
        let pct = matches!(asp, TabletAspect::Wifi | TabletAspect::Portal)
            .then(|| {
                frame
                    .and_then(|f| f.percentage)
                    .filter(|p| p.is_finite())
                    .map(|p| (p / 100.0).clamp(0.0, 1.0))
            })
            .flatten();
        (asp, pct)
    } else {
        (TabletAspect::Off, None)
    };

    CachedLampVisual {
        tone,
        highlight,
        inverted,
        sheen_mode,
        is_playing,
        has_chrome,
        progress,
        rings,
        aspect,
        tablet_aspect,
        tablet_pct,
        broker_fill,
        broker_asking,
        logbook_active: lb_active,
        logbook_recording,
        logbook_note: if id == "logbook" {
            logbook_note(frame)
        } else {
            LogbookNote::Idle
        },
        logbook_problem: id == "logbook" && frame.is_some_and(|f| f.has_class("problem")),
        logbook_levels,
        logbook_marks,
        tanks,
        tender_locked: id == "tender" && frame.is_some_and(|f| f.locked || f.has_class("locked")),
        points_vol,
        points_muted,
        coupler_bat,
        coupler_tone,
        coupler_off,
        coupler_lights_on,
        drives_aspect,
        depot_light,
        freight_pct,
        freight_mounted,
        freight_conflict,
        strip,
    }
}

struct CachedBackdropFill {
    w: i32,
    h: i32,
    scale: i32,
    tone: LampTone,
    palette: PaletteRgba,
    tex: gdk::MemoryTexture,
}

struct LampViewState {
    id: Rc<str>,
    palette: PaletteRgba,
    visual: CachedLampVisual,
    style: LampStyle,
    position: BarPosition,
    bar_height: i32,
    show_value: bool,
    has_visible_label: bool,
    overflow_max_chars: Option<i32>,
    initialized: bool,
    last_frame: Option<Arc<LampFrame>>,
    last_points_sig: Option<(String, u8, bool, Option<i32>)>,
    backdrop_fill_cache: RefCell<Option<CachedBackdropFill>>,
    last_tone_cls: Option<&'static str>,
    last_is_icon_slot: bool,
    last_is_icon_only: bool,
    last_has_alnum: bool,
    last_label_raw: String,
    last_label_plain: String,
    last_label_markup: bool,
    last_label_visible: bool,
    last_eff_max_chars: Option<i32>,
    last_canvas_w: i32,
    last_canvas_h: i32,
    last_art_px: i32,
    last_art_target_px: i32,
    last_art_rev: u64,
    current_art_path: Option<PathBuf>,
    current_art_tex: Option<gdk::Texture>,
    last_art_visible: bool,
    last_eq_visible: bool,
    last_backdrop_visible: bool,
    last_chrome_visible: bool,
    last_actions: Vec<LampAction>,
    last_palette: Option<PaletteRgba>,
    last_style: LampStyle,
    last_position: BarPosition,
}

struct ActionIconState {
    icon_name: String,
    fg_rgba: Rgba,
    red_rgba: Rgba,
    is_red: bool,
}

struct ActionSlot {
    id: String,
    btn: gtk::Button,
    icon_state: Rc<RefCell<ActionIconState>>,
    icon_area: gtk::DrawingArea,
    label: gtk::Label,
    cmd: Rc<RefCell<String>>,
    last_label: Option<String>,
    last_tooltip: Option<String>,
}

struct ArtBundle {
    overlay: gtk::Overlay,
    art: GskView,
    eq_badge: GskView,
}

struct ActionsBundle {
    revealer: gtk::Revealer,
    box_: gtk::Box,
    slots: Rc<RefCell<Vec<ActionSlot>>>,
}

#[derive(Clone)]
pub struct LampWidget {
    id: Rc<str>,
    lcfg: Arc<LampConfig>,
    container: gtk::Box,
    overlay: gtk::Overlay,
    btn: gtk::Button,
    inner_overlay: gtk::Overlay,
    backdrop: GskView,
    row: gtk::Box,
    canvas: gtk::DrawingArea,
    label: gtk::Label,
    art_bundle: Rc<RefCell<Option<ArtBundle>>>,
    chrome_slot: Rc<RefCell<Option<GskView>>>,
    actions_bundle: Rc<RefCell<Option<ActionsBundle>>>,
    anchor_for: Rc<dyn Fn(&gtk::Widget) -> Anchor>,
    state: Rc<RefCell<LampViewState>>,
    shared_art: SharedArtCache,
    peek: PeekHandle,
    anim: AnimClock,
}

impl LampWidget {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: Rc<str>,
        lcfg: Arc<LampConfig>,
        frame: Option<Arc<LampFrame>>,
        palette: PaletteRgba,
        style: LampStyle,
        position: BarPosition,
        bar_height: i32,
        show_value: bool,
        anim: AnimClock,
        shared_art: SharedArtCache,
        anchor_for: Rc<dyn Fn(&gtk::Widget) -> Anchor>,
    ) -> Self {
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        container.set_hexpand(false);
        container.set_vexpand(false);
        container.set_valign(gtk::Align::Center);

        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(false);
        overlay.set_vexpand(false);
        overlay.set_valign(gtk::Align::Center);

        let btn = gtk::Button::new();
        btn.add_css_class("gantry-mod");
        btn.add_css_class("gantry-lamp-btn");
        btn.set_valign(gtk::Align::Center);

        let inner_overlay = gtk::Overlay::new();

        let backdrop = GskView::new();
        backdrop.set_can_target(false);
        backdrop.set_visible(false);
        backdrop.set_halign(gtk::Align::Fill);
        backdrop.set_valign(gtk::Align::Fill);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        row.add_css_class("gantry-lamp-row");
        row.set_halign(gtk::Align::Center);
        row.set_valign(gtk::Align::Center);

        let canvas = gtk::DrawingArea::new();
        canvas.set_valign(gtk::Align::Center);
        canvas.set_visible(false);

        let label = gtk::Label::new(None);
        label.set_valign(gtk::Align::Center);
        label.set_single_line_mode(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_use_markup(false);

        row.append(&canvas);
        row.append(&label);

        inner_overlay.set_child(Some(&backdrop));
        inner_overlay.add_overlay(&row);
        inner_overlay.set_measure_overlay(&row, true);
        inner_overlay.set_clip_overlay(&row, false);
        btn.set_child(Some(&inner_overlay));

        overlay.set_child(Some(&btn));
        container.append(&overlay);

        let art_px = (bar_height - 10).clamp(20, 30);
        let peek = attach_hover_peek(&btn, Rc::clone(&id), Arc::clone(&lcfg), frame.clone());
        let state = Rc::new(RefCell::new(LampViewState {
            id: Rc::clone(&id),
            palette,
            visual: CachedLampVisual::default(),
            style,
            position,
            bar_height,
            show_value,
            has_visible_label: false,
            overflow_max_chars: None,
            initialized: false,
            last_frame: frame.clone(),
            last_points_sig: None,
            backdrop_fill_cache: RefCell::new(None),
            last_tone_cls: None,
            last_is_icon_slot: false,
            last_is_icon_only: false,
            last_has_alnum: false,
            last_label_raw: String::new(),
            last_label_plain: String::new(),
            last_label_markup: false,
            last_label_visible: false,
            last_eff_max_chars: None,
            last_canvas_w: 0,
            last_canvas_h: 0,
            last_art_px: art_px,
            last_art_target_px: art_px,
            last_art_rev: 0,
            current_art_path: None,
            current_art_tex: None,
            last_art_visible: false,
            last_eq_visible: false,
            last_backdrop_visible: false,
            last_chrome_visible: false,
            last_actions: Vec::new(),
            last_palette: None,
            last_style: style,
            last_position: position,
        }));

        let lw = Self {
            id,
            lcfg,
            container,
            overlay,
            btn,
            inner_overlay,
            backdrop,
            row,
            canvas,
            label,
            art_bundle: Rc::new(RefCell::new(None)),
            chrome_slot: Rc::new(RefCell::new(None)),
            actions_bundle: Rc::new(RefCell::new(None)),
            anchor_for,
            state,
            shared_art,
            peek,
            anim,
        };

        {
            let anim_pos = lw.anim.clone();
            let st_pos = Rc::clone(&lw.state);
            let row_weak = lw.row.downgrade();
            lw.inner_overlay
                .connect_get_child_position(move |ov, child| {
                    if !anim_pos.has_active_pop() {
                        return None;
                    }
                    let row_ref = row_weak.upgrade()?;
                    if child != row_ref.upcast_ref::<gtk::Widget>() {
                        return None;
                    }
                    let st = st_pos.borrow();
                    if !st.has_visible_label {
                        return None;
                    }
                    let (raw_y, _) = anim_pos.pop_transform(&st.id);
                    let pop_y = match st.position {
                        BarPosition::Bottom => raw_y,
                        BarPosition::Top => -raw_y,
                    };
                    if pop_y.abs() > 0.25 && ov.width() > 0 && ov.height() > 0 {
                        let (_, nat_w, _, _) = child.measure(gtk::Orientation::Horizontal, -1);
                        let alloc_w = nat_w.min(ov.width()).max(1);
                        let alloc_x = (ov.width() - alloc_w) / 2;
                        Some(gdk::Rectangle::new(
                            alloc_x,
                            pop_y.round() as i32,
                            alloc_w,
                            ov.height(),
                        ))
                    } else {
                        None
                    }
                });
        }

        let st_bg = Rc::clone(&lw.state);
        let anim_bg = lw.anim.clone();
        lw.backdrop.set_snapshot_func(move |w_obj, snap, w, h| {
            let st = st_bg.borrow();
            snapshot_backdrop(snap, w, h, w_obj.scale_factor().max(1), &st, &anim_bg);
        });

        let st_canvas = Rc::clone(&lw.state);
        let anim_canvas = lw.anim.clone();
        lw.canvas.set_draw_func(move |_, cr, w, h| {
            let st = st_canvas.borrow();
            draw_instrument(cr, w as f64, h as f64, &st, &anim_canvas);
        });

        lw.anim.register_lamp_targets(
            &lw.id,
            Some(&lw.backdrop),
            Some(&lw.canvas),
            None::<&gtk::Widget>,
            &lw.inner_overlay,
        );
        lw.sync_visuals(frame.as_deref());
        lw
    }

    pub fn widget(&self) -> gtk::Widget {
        self.container.clone().upcast()
    }

    pub fn button(&self) -> &gtk::Button {
        &self.btn
    }

    pub fn popdown_peek(&self) {
        self.peek.popdown();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        frame: Option<&Arc<LampFrame>>,
        palette: &PaletteRgba,
        style: LampStyle,
        position: BarPosition,
        bar_height: i32,
        show_value: bool,
    ) {
        self.peek.update(frame.cloned());
        {
            let mut st = self.state.borrow_mut();
            st.palette = *palette;
            st.style = style;
            st.position = position;
            st.bar_height = bar_height;
            st.show_value = show_value;
            st.last_frame = frame.cloned();
        }
        // Tannoy asks for a redraw nobody can see, to learn whether a recorder
        // still copies the bar. GTK draws nothing new for a zero-width space.
        let probe = frame.is_some_and(|f| f.text.ends_with(REDRAW_MARK));
        self.label.set_opacity(if probe { 0.99 } else { 1.0 });
        self.sync_visuals(frame.map(Arc::as_ref));
    }

    pub fn set_overflow_max_chars(&self, max_chars: Option<i32>) {
        let frame_to_sync = {
            let mut st = self.state.borrow_mut();
            let prev_eff = st.last_eff_max_chars;
            st.overflow_max_chars = max_chars;
            let eff = compute_eff_max_chars(&self.lcfg, max_chars);
            if prev_eff == eff {
                return;
            }
            st.last_frame.clone()
        };
        // Re-run sync_visuals so a label cleared at max_chars==0 restores cleanly and
        // `anim.set_lamp_layout` stays synchronized.
        self.sync_visuals(frame_to_sync.as_deref());
    }

    fn apply_eff_max_chars(&self, eff: Option<i32>) {
        match eff {
            Some(c) if c > 0 => {
                self.label.set_max_width_chars(c);
            }
            Some(_) => {
                self.label.set_max_width_chars(0);
                self.label.set_visible(false);
            }
            None => {
                self.label.set_max_width_chars(-1);
            }
        }
    }

    pub fn dispose(&self) {
        self.peek.dispose();
    }

    fn ensure_art_bundle(&self, art_px: i32) -> (gtk::Overlay, GskView, GskView) {
        if let Some(b) = self.art_bundle.borrow().as_ref() {
            return (b.overlay.clone(), b.art.clone(), b.eq_badge.clone());
        }
        let art_ov = gtk::Overlay::new();
        art_ov.set_valign(gtk::Align::Center);
        art_ov.set_hexpand(false);
        art_ov.set_vexpand(false);
        art_ov.set_visible(false);

        let art = GskView::new();
        art.set_content_width(art_px);
        art.set_content_height(art_px);
        art.set_valign(gtk::Align::Center);
        art.add_css_class("gantry-art");

        // 13x13 view with 11x11 badge drawn at (0.5, 0.5) matches baseline's (w-12.5, h-12.5) placement.
        let eq_badge = GskView::new();
        eq_badge.set_content_width(13);
        eq_badge.set_content_height(13);
        eq_badge.set_halign(gtk::Align::End);
        eq_badge.set_valign(gtk::Align::End);
        eq_badge.set_can_target(false);
        eq_badge.set_visible(false);

        art_ov.set_child(Some(&art));
        art_ov.add_overlay(&eq_badge);
        self.row.insert_child_after(&art_ov, Some(&self.canvas));

        let st_art = Rc::clone(&self.state);
        art.set_snapshot_func(move |_, snap, w, h| {
            let (pal, tex_opt) = {
                let st = st_art.borrow();
                (st.palette, st.current_art_tex.clone())
            };
            if let Some(tex) = tex_opt.as_ref() {
                snapshot_cover_art(snap, w, h, tex, &pal);
            }
        });

        let st_eq = Rc::clone(&self.state);
        let anim_eq = self.anim.clone();
        eq_badge.set_snapshot_func(move |_, snap, _, _| {
            let (pal, playing) = {
                let st = st_eq.borrow();
                (st.palette, st.visual.is_playing)
            };
            if playing {
                snapshot_eq_badge(snap, &pal, anim_eq.pulse_phase());
            }
        });

        // Register only the tiny 13x13 EQ badge as the 30 fps animation target.
        self.anim.register_lamp_targets(
            &self.id,
            Some(&self.backdrop),
            Some(&self.canvas),
            Some(&eq_badge),
            &self.inner_overlay,
        );
        *self.art_bundle.borrow_mut() = Some(ArtBundle {
            overlay: art_ov.clone(),
            art: art.clone(),
            eq_badge: eq_badge.clone(),
        });
        (art_ov, art, eq_badge)
    }

    fn ensure_chrome(&self) -> GskView {
        if let Some(c) = self.chrome_slot.borrow().as_ref() {
            return c.clone();
        }
        let chrome = GskView::new();
        chrome.set_can_target(false);
        chrome.set_visible(false);
        chrome.set_halign(gtk::Align::Fill);
        chrome.set_valign(gtk::Align::End);
        chrome.set_content_height(7);

        let st_chrome = Rc::clone(&self.state);
        chrome.set_snapshot_func(move |_, snap, w, h| {
            let st = st_chrome.borrow();
            snapshot_chrome_overlay(snap, w, h, &st);
        });

        self.overlay.add_overlay(&chrome);
        self.overlay.set_clip_overlay(&chrome, false);
        *self.chrome_slot.borrow_mut() = Some(chrome.clone());
        chrome
    }

    fn ensure_actions_bundle(&self) -> (gtk::Revealer, gtk::Box, Rc<RefCell<Vec<ActionSlot>>>) {
        if let Some(b) = self.actions_bundle.borrow().as_ref() {
            return (b.revealer.clone(), b.box_.clone(), Rc::clone(&b.slots));
        }
        let actions_box = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        actions_box.add_css_class("gantry-action-strip");
        actions_box.set_hexpand(false);
        actions_box.set_vexpand(false);
        actions_box.set_valign(gtk::Align::Center);

        let actions_revealer = gtk::Revealer::new();
        actions_revealer.set_transition_type(gtk::RevealerTransitionType::SlideLeft);
        actions_revealer.set_transition_duration(180);
        actions_revealer.set_hexpand(false);
        actions_revealer.set_vexpand(false);
        actions_revealer.set_valign(gtk::Align::Center);
        actions_revealer.set_visible(false);
        actions_revealer.set_child(Some(&actions_box));

        let slots: Rc<RefCell<Vec<ActionSlot>>> = Rc::new(RefCell::new(Vec::new()));
        let container_weak = self.container.downgrade();
        actions_revealer.connect_child_revealed_notify(move |rev| {
            if !rev.is_child_revealed() {
                rev.set_visible(false);
                if let Some(c) = container_weak.upgrade() {
                    c.remove_css_class("gantry-lamp-capsule");
                }
            }
        });

        self.container.append(&actions_revealer);
        *self.actions_bundle.borrow_mut() = Some(ActionsBundle {
            revealer: actions_revealer.clone(),
            box_: actions_box.clone(),
            slots: Rc::clone(&slots),
        });
        (actions_revealer, actions_box, slots)
    }

    fn sync_visuals(&self, frame: Option<&LampFrame>) {
        let id_str = self.id.as_ref();
        let visual = compute_visual(id_str, frame);
        let tone = visual.tone;
        let is_inverted = visual.inverted;

        let (
            initialized,
            style,
            position,
            bar_height,
            show_value,
            palette,
            prev_art_px,
            prev_art_rev,
            prev_art_vis,
            prev_eq_vis,
            prev_canvas_w,
            prev_canvas_h,
            prev_tone_cls,
            prev_icon_slot,
            prev_icon_only,
            prev_has_alnum,
            prev_lbl_markup,
            prev_lbl_vis,
            prev_eff_max_chars,
            prev_bg_vis,
            prev_chrome_vis,
            pal_changed,
            bg_dirty_flag,
            canvas_dirty_flag,
            art_playing_changed,
            chrome_dirty_flag,
            actions_changed,
            eff_max_chars,
        ) = {
            let st = self.state.borrow();
            let pal_changed = !st.initialized || st.last_palette != Some(st.palette);
            let style_changed = !st.initialized || st.last_style != st.style;
            let pos_changed = !st.initialized || st.last_position != st.position;
            let bg_dirty_flag = !st.initialized
                || pal_changed
                || pos_changed
                || st.visual.highlight != visual.highlight
                || st.visual.sheen_mode != visual.sheen_mode;
            let canvas_dirty_flag = !st.initialized
                || pal_changed
                || style_changed
                || !st.visual.canvas_eq(&visual, id_str, st.style);
            let art_playing_changed = st.visual.is_playing != visual.is_playing;
            let chrome_dirty_flag = !st.initialized
                || pal_changed
                || st.visual.progress != visual.progress
                || st.visual.is_playing != visual.is_playing
                || st.visual.strip != visual.strip
                || st.visual.logbook_marks != visual.logbook_marks;
            let raw_actions = frame.map(|f| f.actions.as_slice()).unwrap_or(&[]);
            let capped_len = raw_actions.len().min(MAX_LAMP_ACTIONS);
            let next_actions = &raw_actions[..capped_len];
            let actions_changed = (!st.initialized && !next_actions.is_empty())
                || (st.initialized
                    && (st.last_actions.as_slice() != next_actions
                        || (pal_changed && !next_actions.is_empty())));
            let eff_max = compute_eff_max_chars(&self.lcfg, st.overflow_max_chars);
            (
                st.initialized,
                st.style,
                st.position,
                st.bar_height,
                st.show_value,
                st.palette,
                st.last_art_px,
                st.last_art_rev,
                st.last_art_visible,
                st.last_eq_visible,
                st.last_canvas_w,
                st.last_canvas_h,
                st.last_tone_cls,
                st.last_is_icon_slot,
                st.last_is_icon_only,
                st.last_has_alnum,
                st.last_label_markup,
                st.last_label_visible,
                st.last_eff_max_chars,
                st.last_backdrop_visible,
                st.last_chrome_visible,
                pal_changed,
                bg_dirty_flag,
                canvas_dirty_flag,
                art_playing_changed,
                chrome_dirty_flag,
                actions_changed,
                eff_max,
            )
        };

        // Cover art handling (Tannoy or any lamp emitting Waybar icon prefix).
        let art_px = (bar_height - 10).clamp(20, 30);
        let raw_icon_present = if style != LampStyle::Fresnel {
            frame.and_then(|f| f.split_icon_and_text_ref().0)
        } else {
            None
        };
        let target_art_px = if raw_icon_present.is_some() {
            (art_px * self.max_monitor_scale()).max(art_px)
        } else {
            prev_art_px
        };
        let (has_art, art_changed, next_art_path, next_art_tex, next_art_rev) =
            if let Some(path) = raw_icon_present {
                let (tex_opt, art_rev) = self.load_art_texture_cached(path, target_art_px);
                let loaded = tex_opt.is_some();
                let path_changed = {
                    let st = self.state.borrow();
                    st.current_art_path.as_deref() != Some(path)
                        || st.last_art_target_px != target_art_px
                };
                (
                    loaded,
                    art_rev != prev_art_rev || path_changed || art_px != prev_art_px,
                    loaded.then(|| path.to_path_buf()),
                    tex_opt,
                    if loaded { art_rev } else { 0 },
                )
            } else {
                (false, prev_art_vis, None, None, 0)
            };
        let eq_visible = has_art && visual.is_playing;
        if has_art || self.art_bundle.borrow().is_some() {
            let (art_ov, art, eq_badge) = self.ensure_art_bundle(art_px);
            if art_px != prev_art_px {
                art.set_content_width(art_px);
                art.set_content_height(art_px);
            }
            if !initialized || has_art != prev_art_vis {
                art_ov.set_visible(has_art);
            }
            if !initialized || eq_visible != prev_eq_vis {
                eq_badge.set_visible(eq_visible);
            }
            if has_art && (art_changed || pal_changed) {
                art.queue_draw();
            }
            if eq_visible && (art_changed || pal_changed || art_playing_changed) {
                eq_badge.queue_draw();
            }
        }

        // Determine micro-instrument canvas width + visible label per style.
        let canvas_h = (bar_height - 8).clamp(24, 32);
        let canvas_w = match style {
            LampStyle::Fresnel => 20,
            LampStyle::Waybar => 0,
            LampStyle::Instruments => instrument_width(id_str, frame),
        };
        let canvas_visible = canvas_w > 0;
        if canvas_visible {
            if !initialized || canvas_w != prev_canvas_w {
                self.canvas.set_content_width(canvas_w);
            }
            if !initialized || canvas_h != prev_canvas_h {
                self.canvas.set_content_height(canvas_h);
            }
            if !initialized || prev_canvas_w <= 0 {
                self.canvas.set_visible(true);
            }
        } else if !initialized || prev_canvas_w > 0 {
            self.canvas.set_visible(false);
        }

        let mut next_points_sig: Option<(String, u8, bool, Option<i32>)> = None;
        let label_spec = match style {
            LampStyle::Fresnel => show_value
                .then(|| frame.and_then(LampFrame::inferred_count_badge))
                .flatten()
                .map(|b| (b, false)),
            LampStyle::Waybar => Some(classic_label_for(id_str, &self.lcfg, frame, show_value)),
            LampStyle::Instruments if id_str == "points" => {
                if let Some(f) = frame {
                    let flags = ((f.has_class("muted") || f.has_class("warn")) as u8)
                        | ((f.has_class("offline") as u8) << 1)
                        | ((f.has_class("amber") as u8) << 2);
                    let pct_key = f.inferred_points_vol().map(|v| (v * 100.0).round() as i32);
                    let cached_hit = {
                        let st = self.state.borrow();
                        st.last_points_sig.as_ref().is_some_and(|(t, fl, sv, p)| {
                            t == &f.text && *fl == flags && *sv == show_value && *p == pct_key
                        }) && !st.last_label_raw.is_empty()
                    };
                    if cached_hit {
                        let reuse = self.state.borrow().last_label_raw.clone();
                        next_points_sig = Some((f.text.clone(), flags, show_value, pct_key));
                        Some((reuse, false))
                    } else {
                        next_points_sig = Some((f.text.clone(), flags, show_value, pct_key));
                        points_label(&self.lcfg, Some(f), show_value)
                    }
                } else {
                    None
                }
            }
            LampStyle::Instruments => {
                instrument_label(id_str, &self.lcfg, frame, canvas_visible, show_value)
            }
        };

        let mut has_alnum_label = false;
        let mut is_icon_only = false;
        let mut has_visible_label = false;
        let mut next_lbl_markup = prev_lbl_markup;
        let mut update_lbl_raw: Option<String> = None;
        let mut update_lbl_plain: Option<String> = None;
        match label_spec {
            Some((txt, allow_markup)) if !txt.is_empty() && eff_max_chars != Some(0) => {
                let want_markup = allow_markup && !is_inverted;
                let raw_unchanged = initialized && want_markup == prev_lbl_markup && {
                    let st = self.state.borrow();
                    st.last_label_raw == txt
                };
                if raw_unchanged {
                    has_alnum_label = prev_has_alnum;
                    is_icon_only = prev_icon_only;
                } else {
                    let parsed_markup = want_markup
                        .then(|| gtk::pango::parse_markup(&txt, '\0').ok())
                        .flatten();
                    if let Some((attrs, plain, _)) = parsed_markup {
                        let trimmed = plain.trim();
                        has_alnum_label = trimmed.chars().any(char::is_alphanumeric);
                        is_icon_only = !has_alnum_label && trimmed.chars().count() <= 2;
                        let plain_same = {
                            let st = self.state.borrow();
                            st.last_label_plain == plain.as_str()
                        };
                        if !plain_same {
                            self.label.set_text(&plain);
                            update_lbl_plain = Some(plain.to_string());
                        }
                        self.label.set_attributes(Some(&attrs));
                        next_lbl_markup = true;
                    } else {
                        if prev_lbl_markup {
                            self.label.set_attributes(None);
                        }
                        let plain = LampFrame::strip_pango_cow(&txt);
                        let trimmed = plain.trim();
                        has_alnum_label = trimmed.chars().any(char::is_alphanumeric);
                        is_icon_only = !has_alnum_label && trimmed.chars().count() <= 2;
                        let plain_same = initialized && {
                            let st = self.state.borrow();
                            st.last_label_plain == plain.as_ref()
                        };
                        if !plain_same {
                            self.label.set_text(&plain);
                            update_lbl_plain = Some(plain.into_owned());
                        }
                        next_lbl_markup = false;
                    }
                    update_lbl_raw = Some(txt);
                }
                if !initialized || !prev_lbl_vis {
                    self.label.set_visible(true);
                }
                if !initialized || eff_max_chars != prev_eff_max_chars {
                    self.apply_eff_max_chars(eff_max_chars);
                }
                has_visible_label = true;
            }
            _ => {
                if prev_lbl_markup {
                    self.label.set_attributes(None);
                }
                next_lbl_markup = false;
                update_lbl_raw = Some(String::new());
                update_lbl_plain = Some(String::new());
                if !initialized || prev_lbl_vis {
                    self.label.set_visible(false);
                }
            }
        }
        if !initialized || is_icon_only != prev_icon_only {
            if is_icon_only {
                self.label.add_css_class("gantry-icon");
            } else {
                self.label.remove_css_class("gantry-icon");
            }
        }
        let is_icon_slot = !has_art && !has_alnum_label && (!has_visible_label || is_icon_only);
        if !initialized || is_icon_slot != prev_icon_slot {
            if is_icon_slot {
                self.btn.add_css_class("gantry-lamp-icon");
            } else {
                self.btn.remove_css_class("gantry-lamp-icon");
            }
        }
        let keep_fg = tone == LampTone::Dim
            && has_alnum_label
            && matches!(
                id_str,
                "points"
                    | "coupler"
                    | "broker"
                    | "roundhouse"
                    | "waybill"
                    | "lineside"
                    | "telegraph"
                    | "tablet"
            );
        let next_tone_cls = if is_inverted {
            Some("tone-inverted")
        } else if !keep_fg && frame.is_some() {
            Some(tone.css_class())
        } else if frame.is_none() && id_str == "power" {
            Some("tone-dim")
        } else {
            None
        };
        if !initialized || next_tone_cls != prev_tone_cls {
            if let Some(old) = prev_tone_cls {
                self.btn.remove_css_class(old);
            }
            if let Some(new_cls) = next_tone_cls {
                self.btn.add_css_class(new_cls);
            }
        }

        let backdrop_visible = visual.highlight.is_some() || self.anim.has_visible_curtain(id_str);
        if !initialized || backdrop_visible != prev_bg_vis {
            self.backdrop.set_visible(backdrop_visible);
        }

        let chrome_visible = visual.has_chrome;
        if chrome_visible || self.chrome_slot.borrow().is_some() {
            let chrome = self.ensure_chrome();
            if !initialized || chrome_visible != prev_chrome_vis {
                chrome.set_visible(chrome_visible);
            }
            if chrome_visible && chrome_dirty_flag {
                chrome.queue_draw();
            }
        }

        let ambient = visual.ambient_for(eq_visible);
        let raw_actions = frame.map(|f| f.actions.as_slice()).unwrap_or(&[]);
        let next_actions = &raw_actions[..raw_actions.len().min(MAX_LAMP_ACTIONS)];

        {
            let mut st = self.state.borrow_mut();
            st.visual = visual;
            st.has_visible_label = has_visible_label;
            st.initialized = true;
            st.last_tone_cls = next_tone_cls;
            st.last_is_icon_slot = is_icon_slot;
            st.last_is_icon_only = is_icon_only;
            st.last_has_alnum = has_alnum_label;
            if let Some(raw) = update_lbl_raw {
                st.last_label_raw = raw;
            }
            if let Some(plain) = update_lbl_plain {
                st.last_label_plain = plain;
            }
            st.last_label_markup = next_lbl_markup;
            st.last_label_visible = has_visible_label;
            st.last_eff_max_chars = eff_max_chars;
            st.last_canvas_w = canvas_w;
            st.last_canvas_h = canvas_h;
            st.last_art_px = art_px;
            st.last_art_target_px = target_art_px;
            st.last_art_rev = next_art_rev;
            st.current_art_path = next_art_path;
            st.current_art_tex = next_art_tex;
            st.last_art_visible = has_art;
            st.last_eq_visible = eq_visible;
            st.last_backdrop_visible = backdrop_visible;
            st.last_chrome_visible = chrome_visible;
            if actions_changed {
                st.last_actions.clear();
                st.last_actions.extend_from_slice(next_actions);
            }
            st.last_palette = Some(palette);
            st.last_style = style;
            st.last_position = position;
            st.last_points_sig = next_points_sig;
        }

        self.anim
            .set_lamp_layout(id_str, has_visible_label, canvas_visible);
        self.anim.set_lamp_ambient(id_str, ambient);

        if backdrop_visible && bg_dirty_flag {
            self.backdrop.queue_draw();
        }
        if canvas_visible && canvas_dirty_flag {
            self.canvas.queue_draw();
        }
        if actions_changed {
            self.sync_actions(next_actions, palette.fg, palette.red);
        }
    }

    fn sync_actions(&self, actions: &[LampAction], fg_rgba: Rgba, red_rgba: Rgba) {
        let has_actions = !actions.is_empty();
        if !has_actions && self.actions_bundle.borrow().is_none() {
            return;
        }
        let (revealer, actions_box, slots_rc) = self.ensure_actions_bundle();
        if has_actions {
            self.container.add_css_class("gantry-lamp-capsule");
            if !revealer.is_visible() {
                revealer.set_visible(true);
            }
            revealer.set_reveal_child(true);
        } else {
            // Remove capsule styling in connect_child_revealed_notify after close slide finishes.
            revealer.set_reveal_child(false);
            return;
        }

        let same_ids = {
            let slots = slots_rc.borrow();
            slots.len() == actions.len() && slots.iter().zip(actions).all(|(s, a)| s.id == a.id)
        };
        if same_ids {
            let mut slots = slots_rc.borrow_mut();
            for (slot, act) in slots.iter_mut().zip(actions) {
                let red = act.tone.as_deref() == Some("red");
                let redraw = {
                    let mut is = slot.icon_state.borrow_mut();
                    let icon_changed = is.icon_name != act.icon;
                    let pal_changed = is.fg_rgba != fg_rgba || is.red_rgba != red_rgba;
                    let red_changed = is.is_red != red;
                    if red_changed {
                        is.is_red = red;
                        if red {
                            slot.btn.add_css_class("tone-red");
                        } else {
                            slot.btn.remove_css_class("tone-red");
                        }
                    }
                    if icon_changed {
                        is.icon_name.clear();
                        is.icon_name.push_str(&act.icon);
                    }
                    is.fg_rgba = fg_rgba;
                    is.red_rgba = red_rgba;
                    icon_changed || pal_changed || red_changed
                };
                if slot.cmd.borrow().as_str() != act.cmd {
                    let mut c = slot.cmd.borrow_mut();
                    c.clear();
                    c.push_str(&act.cmd);
                }
                if slot.last_tooltip != act.tooltip {
                    slot.btn.set_tooltip_text(act.tooltip.as_deref());
                    slot.last_tooltip.clone_from(&act.tooltip);
                }
                let next_lbl = act.label.as_deref().filter(|s| !s.is_empty());
                if slot.last_label.as_deref() != next_lbl {
                    match next_lbl {
                        Some(txt) => {
                            slot.label.set_text(txt);
                            slot.label.set_visible(true);
                            slot.last_label = Some(txt.to_owned());
                        }
                        None => {
                            slot.label.set_text("");
                            slot.label.set_visible(false);
                            slot.last_label = None;
                        }
                    }
                }
                if redraw {
                    slot.icon_area.queue_draw();
                }
            }
            return;
        }

        while let Some(child) = actions_box.first_child() {
            actions_box.remove(&child);
        }
        let mut new_slots = Vec::with_capacity(actions.len());
        for act in actions {
            let btn = gtk::Button::new();
            btn.add_css_class("gantry-action-btn");
            btn.set_focus_on_click(false);
            btn.set_hexpand(false);
            btn.set_vexpand(false);
            btn.set_valign(gtk::Align::Center);
            let red = act.tone.as_deref() == Some("red");
            if red {
                btn.add_css_class("tone-red");
            }
            btn.set_tooltip_text(act.tooltip.as_deref());

            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 3);
            inner.set_hexpand(false);
            inner.set_vexpand(false);
            inner.set_halign(gtk::Align::Center);
            inner.set_valign(gtk::Align::Center);

            let icon_state = Rc::new(RefCell::new(ActionIconState {
                icon_name: act.icon.clone(),
                fg_rgba,
                red_rgba,
                is_red: red,
            }));
            let icon_area = gtk::DrawingArea::new();
            icon_area.set_content_width(12);
            icon_area.set_content_height(12);
            icon_area.set_hexpand(false);
            icon_area.set_vexpand(false);
            icon_area.set_valign(gtk::Align::Center);
            {
                let ic = Rc::clone(&icon_state);
                icon_area.set_draw_func(move |_, cr, w, h| {
                    let st = ic.borrow();
                    let col = if st.is_red { st.red_rgba } else { st.fg_rgba };
                    draw_action_icon(cr, w as f64, h as f64, &st.icon_name, col);
                });
            }

            let lbl = gtk::Label::new(None);
            lbl.set_single_line_mode(true);
            lbl.set_hexpand(false);
            lbl.set_vexpand(false);
            lbl.set_valign(gtk::Align::Center);
            let last_label = act
                .label
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            match last_label.as_deref() {
                Some(txt) => {
                    lbl.set_text(txt);
                    lbl.set_visible(true);
                }
                None => lbl.set_visible(false),
            }

            inner.append(&icon_area);
            inner.append(&lbl);
            btn.set_child(Some(&inner));

            let cmd_rc = Rc::new(RefCell::new(act.cmd.clone()));
            {
                let cmd_click = Rc::clone(&cmd_rc);
                let anchor_for = Rc::clone(&self.anchor_for);
                btn.connect_clicked(move |btn| {
                    let cmd = cmd_click.borrow().clone();
                    let anchor = anchor_for(btn.upcast_ref());
                    match run_action(&cmd, Some(&anchor), "gantry") {
                        Ok(Some(child)) => crate::reap_action(child, &cmd),
                        Ok(None) => {}
                        Err(e) => eprintln!("gantry-bar: inline action failed: {e}"),
                    }
                });
            }

            actions_box.append(&btn);
            new_slots.push(ActionSlot {
                id: act.id.clone(),
                btn,
                icon_state,
                icon_area,
                label: lbl,
                cmd: cmd_rc,
                last_label,
                last_tooltip: act.tooltip.clone(),
            });
        }
        *slots_rc.borrow_mut() = new_slots;
    }

    fn max_monitor_scale(&self) -> i32 {
        let monitors = self.btn.display().monitors();
        let mut max_scale = 1;
        for idx in 0..monitors.n_items() {
            if let Some(obj) = monitors.item(idx)
                && let Ok(mon) = obj.downcast::<gdk::Monitor>()
            {
                max_scale = max_scale.max(mon.scale_factor());
            }
        }
        max_scale.max(1)
    }

    /// Returns `(texture, entry_rev)`. Only caches confirmed `blank.png` /
    /// oversized rejects and successful decodes; missing/corrupt files retry on next update.
    /// Returning the entry revision ensures every monitor surface redraws on same-path overwrites.
    fn load_art_texture_cached(&self, path: &Path, target_px: i32) -> (Option<gdk::Texture>, u64) {
        let key = (path.to_path_buf(), target_px);
        {
            let mut map = self.shared_art.borrow_mut();
            if let Some(entry) = map.get_mut(&key)
                && entry.in_memory
            {
                entry.last_used = next_art_use();
                return (entry.tex.clone(), entry.rev);
            }
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return (None, 0);
        };
        let (secs, nanos, len, ino) = file_stamp(&meta);
        {
            let mut map = self.shared_art.borrow_mut();
            if let Some(entry) = map.get_mut(&key)
                && entry.mtime_secs == secs
                && entry.mtime_nanos == nanos
                && entry.len == len
                && entry.ino == ino
            {
                entry.last_used = next_art_use();
                return (entry.tex.clone(), entry.rev);
            }
        }
        match decode_art_texture(path, target_px) {
            ArtDecode::Loaded(tex) => {
                let rev = next_art_rev();
                let ret = tex.clone();
                let mut map = self.shared_art.borrow_mut();
                evict_lru_art(&mut map, &key);
                map.insert(
                    key,
                    ArtCacheEntry {
                        rev,
                        last_used: next_art_use(),
                        mtime_secs: secs,
                        mtime_nanos: nanos,
                        len,
                        ino,
                        in_memory: false,
                        tex: Some(tex),
                    },
                );
                (Some(ret), rev)
            }
            ArtDecode::RejectCacheable => {
                let rev = next_art_rev();
                let mut map = self.shared_art.borrow_mut();
                evict_lru_art(&mut map, &key);
                map.insert(
                    key,
                    ArtCacheEntry {
                        rev,
                        last_used: next_art_use(),
                        mtime_secs: secs,
                        mtime_nanos: nanos,
                        len,
                        ino,
                        in_memory: false,
                        tex: None,
                    },
                );
                (None, rev)
            }
            ArtDecode::RetryLater => (None, 0),
        }
    }
}

enum ArtDecode {
    Loaded(gdk::Texture),
    RejectCacheable,
    RetryLater,
}

fn compute_eff_max_chars(lcfg: &LampConfig, ov_max: Option<i32>) -> Option<i32> {
    match (lcfg.max_length.map(|m| m as i32), ov_max) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn decode_art_texture(path: &Path, target_px: i32) -> ArtDecode {
    let Some((_, w, h)) = gtk::gdk_pixbuf::Pixbuf::file_info(path) else {
        return ArtDecode::RetryLater;
    };
    // Ignore 1xN placeholder images (e.g. tannoy blank.png) and reject hostile huge dimensions.
    if w <= 2 || h <= 2 || w > MAX_ART_FILE_DIM || h > MAX_ART_FILE_DIM {
        return ArtDecode::RejectCacheable;
    }
    let scale = (target_px as f64 / w as f64).max(target_px as f64 / h as f64);
    let dw = ((w as f64 * scale).ceil() as i32).clamp(1, target_px * 4);
    let dh = ((h as f64 * scale).ceil() as i32).clamp(1, target_px * 4);
    let Ok(pb) = gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, dw, dh, true) else {
        return ArtDecode::RetryLater;
    };
    ArtDecode::Loaded(gdk::Texture::for_pixbuf(&pb))
}

fn snapshot_cover_art(snap: &gtk::Snapshot, w: f32, h: f32, tex: &gdk::Texture, pal: &PaletteRgba) {
    let sw = tex.width() as f32;
    let sh = tex.height() as f32;
    if sw <= 0.0 || sh <= 0.0 || w <= 2.0 || h <= 2.0 {
        return;
    }
    let scale = (w / sw).max(h / sh);
    let dw = sw * scale;
    let dh = sh * scale;
    let tx = (w - dw) * 0.5;
    let ty = (h - dh) * 0.5;
    let rr = rounded_rect_gsk(0.5, 0.5, w - 1.0, h - 1.0, 5.0);
    snap.push_rounded_clip(&rr);
    snap.append_texture(tex, &graphene::Rect::new(tx, ty, dw, dh));
    snap.pop();
    snap.append_border(&rr, &[0.8; 4], &[to_gdk_rgba(pal.pill_border, 0.65); 4]);
}

fn snapshot_eq_badge(snap: &gtk::Snapshot, pal: &PaletteRgba, phase: f64) {
    let ox = 0.5f32;
    let oy = 0.5f32;
    let bw = 11.0f32;
    let bh = 11.0f32;
    let bg_rr = rounded_rect_gsk(ox, oy, bw, bh, 2.0);
    snap.push_rounded_clip(&bg_rr);
    snap.append_color(
        &gdk::RGBA::new(21.0 / 255.0, 23.0 / 255.0, 26.0 / 255.0, 0.84),
        &graphene::Rect::new(ox, oy, bw, bh),
    );
    snap.pop();
    let frost = to_gdk_rgba(pal.frost, 0.96);
    for i in 0..3 {
        let lv = 0.28 + 0.72 * ((phase * 1.8 + i as f64 * 1.25).sin() * 0.5 + 0.5);
        let bar_h = ((lv * 8.0).max(2.0)) as f32;
        let rx = ox + 1.8 + i as f32 * 2.8;
        let ry = oy + bh - 1.5 - bar_h;
        snap.append_color(&frost, &graphene::Rect::new(rx, ry, 1.8, bar_h));
    }
}

/// Returns the Option A highlight tone given a precomputed `LampTone`.
pub fn lamp_highlight_tone_for(id: &str, tone: LampTone) -> Option<LampTone> {
    if id == "tannoy" && tone != LampTone::Red {
        return None;
    }
    match tone {
        LampTone::Yellow | LampTone::Orange | LampTone::Red => Some(tone),
        _ => None,
    }
}

/// Returns the Option A highlight tone for `id`, or `None` when the lamp is calm.
/// Tannoy playback is normal media activity, not an alert.
pub fn lamp_highlight_tone(id: &str, frame: Option<&LampFrame>) -> Option<LampTone> {
    let f = frame?;
    lamp_highlight_tone_for(id, f.tone_for(id))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SheenMode {
    #[default]
    None,
    Active,
    Waiting,
}

fn lamp_sheen_mode_for(
    id: &str,
    frame: Option<&LampFrame>,
    highlight: Option<LampTone>,
) -> SheenMode {
    if highlight.is_none() {
        return SheenMode::None;
    }
    let Some(f) = frame else {
        return SheenMode::None;
    };
    let active = match id {
        "switchyard" => f.has_class("building") || f.has_class("queued"),
        "logbook" => f.has_class("recording") || f.has_class("dictating"),
        "broker" => f.asking || f.has_class("asking") || f.has_class("open"),
        "coupler-drives" => {
            f.has_class("flushing") || f.has_class("blocked") || f.has_class("error")
        }
        "freight" => f.has_class("transfer") || f.has_class("conflict") || f.has_class("stop"),
        "tablet" => f.has_class("asking") || f.has_class("signin") || f.has_class("portal"),
        "tannoy" => false,
        _ => f.has_class("alarm") || f.has_class("critical"),
    };
    if active {
        SheenMode::Active
    } else {
        SheenMode::Waiting
    }
}

/// Classifies the diagonal sheen cadence for `id`: continuous for live work
/// and active alarms, calm periodic glint for waiting/attention highlights.
#[cfg(test)]
pub fn lamp_sheen_mode(id: &str, frame: Option<&LampFrame>) -> SheenMode {
    lamp_sheen_mode_for(id, frame, lamp_highlight_tone(id, frame))
}

#[cfg(test)]
pub fn lamp_needs_pulse(id: &str, frame: &LampFrame) -> bool {
    lamp_sheen_mode(id, Some(frame)) != SheenMode::None
        || (id == "tannoy" && frame.has_class("playing"))
}

/// What Logbook's mic says when no level meter stands in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum LogbookNote {
    /// Nothing listens.
    #[default]
    Idle,
    /// A capture is being saved or a transcript made.
    Busy,
    /// Who has the mic is not known: Logbook cannot see it, or is not there.
    Unknown,
}

fn logbook_note(frame: Option<&LampFrame>) -> LogbookNote {
    let has = |c: &str| frame.is_some_and(|f| f.has_class(c));
    if frame.is_none() || has("unknown") || has("offline") {
        LogbookNote::Unknown
    } else if has("processing") || has("transcribing") {
        LogbookNote::Busy
    } else {
        LogbookNote::Idle
    }
}

fn logbook_active(frame: Option<&LampFrame>) -> bool {
    frame.is_some_and(|f| {
        f.has_class("recording")
            || f.has_class("dictating")
            || f.has_class("mic")
            || f.has_class("running")
    })
}

fn instrument_width(id: &str, _frame: Option<&LampFrame>) -> i32 {
    match id {
        "roundhouse" => 22,
        "switchyard" => 16,
        "broker" => 22,
        "logbook" => 22,
        "tender" => 22,
        "points" => 30,
        "coupler" => 22,
        "coupler-drives" => 22,
        "freight" => 22,
        "depot" => 22,
        "tablet" => 22,
        _ => 0,
    }
}

fn is_numeric_badge(tok: &str) -> bool {
    let digits = tok
        .strip_suffix('%')
        .or_else(|| tok.strip_suffix('?'))
        .unwrap_or(tok);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn classic_label(id: &str, lcfg: &LampConfig, frame: Option<&LampFrame>) -> (String, bool) {
    let Some(f) = frame else {
        return (lcfg.icon.clone().unwrap_or_else(|| id.to_owned()), false);
    };
    let (_, body) = f.split_icon_and_text_ref();
    if body.is_empty() {
        return (lcfg.icon.clone().unwrap_or_else(|| id.to_owned()), false);
    }
    if id == "timetable" && body.contains('<') {
        return (body.to_owned(), true);
    }
    let plain = LampFrame::strip_pango_cow(body);
    (clamp_text(&plain, lcfg.max_length), false)
}

fn classic_label_for(
    id: &str,
    lcfg: &LampConfig,
    frame: Option<&LampFrame>,
    show_value: bool,
) -> (String, bool) {
    if show_value {
        return classic_label(id, lcfg, frame);
    }
    if id == "points" {
        return points_label(lcfg, frame, false).unwrap_or_else(|| classic_label(id, lcfg, frame));
    }
    let (txt, is_markup) = classic_label(id, lcfg, frame);
    if !is_markup && !matches!(id, "tannoy" | "timetable") {
        let mut it = txt.split_whitespace();
        if let (Some(first), Some(second), None) = (it.next(), it.next(), it.next())
            && !first.chars().any(char::is_alphanumeric)
            && is_numeric_badge(second)
        {
            return (first.to_owned(), false);
        }
    }
    (txt, is_markup)
}

fn points_label(
    lcfg: &LampConfig,
    frame: Option<&LampFrame>,
    show_value: bool,
) -> Option<(String, bool)> {
    let f = frame?;
    let muted = f.has_class("muted") || f.has_class("warn");
    let (_, body) = f.split_icon_and_text_ref();
    let plain = LampFrame::strip_pango_cow(body);
    let mut it = plain.split_whitespace();
    let fallback_glyph = if muted { "\u{f6a9}" } else { "\u{f028}" };
    let first = it.next();
    let (glyph, first_name_tok) = match first {
        Some(tok) if !tok.chars().any(char::is_alphanumeric) && tok != "…" => (tok, None),
        other => (fallback_glyph, other),
    };
    let mut last_tok: Option<&str> = None;
    let mut alnum_count = 0usize;
    let mut raw_name = String::new();
    for tok in first_name_tok.into_iter().chain(it) {
        if !tok.chars().any(char::is_alphanumeric) {
            continue;
        }
        if alnum_count > 0 {
            raw_name.push(' ');
        }
        raw_name.push_str(tok);
        last_tok = Some(tok);
        alnum_count += 1;
    }
    if alnum_count == 0 {
        let trimmed = plain.trim();
        return Some((
            if trimmed.is_empty() {
                glyph.to_owned()
            } else {
                trimmed.to_owned()
            },
            false,
        ));
    }
    let trim_last = |s: &mut String, last: &str| {
        let new_len = s.len().saturating_sub(last.len() + 1);
        s.truncate(new_len);
    };
    if muted {
        if alnum_count > 1
            && let Some(last) = last_tok
            && last.eq_ignore_ascii_case("muted")
        {
            trim_last(&mut raw_name, last);
        }
        return Some((
            format!("{glyph} {}", clamp_text(&raw_name, Some(16))),
            false,
        ));
    }
    let inferred_pct = f.inferred_points_vol().map(|v| (v * 100.0).round() as i32);
    let trailing_vol = last_tok.and_then(|tok| {
        let (num_s, has_pct) = match tok.strip_suffix('%') {
            Some(n) => (n, true),
            None => (tok, false),
        };
        if num_s.is_empty() || !num_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let n = num_s.parse::<i32>().ok()?;
        if has_pct {
            Some(n)
        } else {
            inferred_pct.filter(|&p| (p - n).abs() <= 1).map(|_| n)
        }
    });
    let vol_pct = match (trailing_vol, alnum_count > 1, last_tok) {
        (Some(pct), true, Some(last)) => {
            trim_last(&mut raw_name, last);
            Some(pct)
        }
        _ => None,
    };
    if !show_value {
        return Some((
            format!("{glyph} {}", clamp_text(&raw_name, Some(16))),
            false,
        ));
    }
    if let Some(pct) = vol_pct {
        return Some((
            format!("{glyph} {} {pct}%", clamp_text(&raw_name, Some(16))),
            false,
        ));
    }
    if lcfg.show_value == Some(true)
        && !f.has_class("offline")
        && !f.has_class("amber")
        && let Some(pct) = inferred_pct
    {
        return Some((
            format!("{glyph} {} {pct}%", clamp_text(&raw_name, Some(16))),
            false,
        ));
    }
    Some((
        format!("{glyph} {}", clamp_text(&raw_name, Some(16))),
        false,
    ))
}

fn instrument_label(
    id: &str,
    lcfg: &LampConfig,
    frame: Option<&LampFrame>,
    has_canvas: bool,
    show_value: bool,
) -> Option<(String, bool)> {
    let Some(f) = frame else {
        return (!has_canvas).then(|| (lcfg.icon.clone().unwrap_or_else(|| id.to_owned()), false));
    };
    match id {
        "roundhouse" => show_value
            .then(|| f.roundhouse_pin())
            .flatten()
            .map(|b| (b, false)),
        "broker" | "tender" | "switchyard" => show_value
            .then(|| f.inferred_count_badge_cow().map(Cow::into_owned))
            .flatten()
            .map(|b| (b, false)),
        "logbook" => {
            if f.has_class("recording")
                && let Some(ts) = f.format_elapsed()
            {
                return Some((ts, false));
            }
            // Logbook puts its own icon before what it says: the app on the
            // mic, `2/3`, `queued`, or `?` when it does not know.
            let (_, body) = f.split_icon_and_text_ref();
            let plain = LampFrame::strip_pango_cow(body);
            let said = plain.trim().split_once(char::is_whitespace)?.1.trim();
            let shown = show_value || f.has_class("unknown") || f.has_class("offline");
            (shown && !said.is_empty()).then(|| (clamp_text(said, Some(16)), false))
        }
        "points" => points_label(lcfg, frame, show_value),
        "coupler" => show_value
            .then(|| {
                f.inferred_coupler_bat()
                    .map(|b| format!("{}%", (b * 100.0).round() as i32))
            })
            .flatten()
            .map(|s| (s, false)),
        "coupler-drives" => {
            let (_, body) = f.split_icon_and_text_ref();
            let plain = LampFrame::strip_pango_cow(body);
            let mut it = plain.split_whitespace();
            let rest = match it.next() {
                Some(first) if !first.chars().any(char::is_alphanumeric) => {
                    it.collect::<Vec<_>>().join(" ")
                }
                _ => plain.trim().to_owned(),
            };
            (!rest.is_empty()).then(|| (clamp_text(&rest, lcfg.max_length), false))
        }
        "timetable" => {
            let (_, body) = f.split_icon_and_text_ref();
            if body.contains('<') {
                Some((body.to_owned(), true))
            } else {
                Some((clamp_text(body, lcfg.max_length), false))
            }
        }
        "depot" if has_canvas => {
            if matches!(f.tone_for("depot"), LampTone::Dim) {
                return None;
            }
            let (_, body) = f.split_icon_and_text_ref();
            let plain = LampFrame::strip_pango_cow(body);
            let mut it = plain.split_whitespace();
            let tok = match it.next() {
                Some(first) if !first.chars().any(char::is_alphanumeric) && first != "…" => {
                    it.collect::<Vec<_>>().join(" ")
                }
                _ => plain.trim().to_owned(),
            };
            (!tok.is_empty()).then(|| (clamp_text(&tok, lcfg.max_length), false))
        }
        "freight" if has_canvas => {
            if matches!(f.tone_for("freight"), LampTone::Dim) {
                return None;
            }
            let plain = LampFrame::strip_pango_cow(&f.text);
            let trimmed = plain.trim();
            (!trimmed.is_empty()).then(|| (clamp_text(trimmed, lcfg.max_length), false))
        }
        "tablet" if has_canvas => {
            let quiet = f.has_class("held")
                || f.has_class("lan-ok")
                || f.has_class("wifi-ok")
                || f.has_class("off")
                || f.has_class("unchecked");
            if quiet {
                return None;
            }
            let (_, body) = f.split_icon_and_text_ref();
            let plain = LampFrame::strip_pango_cow(body);
            let mut it = plain.split_whitespace();
            let word = match it.next() {
                Some(first) if !first.chars().any(char::is_alphanumeric) && first != "…" => {
                    it.collect::<Vec<_>>().join(" ")
                }
                _ => plain.trim().to_owned(),
            };
            (!word.is_empty()).then(|| (clamp_text(&word, lcfg.max_length), false))
        }
        _ => Some(classic_label_for(id, lcfg, frame, show_value)),
    }
}

fn clamp_text(s: &str, max: Option<usize>) -> String {
    match max {
        Some(m) if m > 1 => {
            if let Some((cut, _)) = s.char_indices().nth(m - 1)
                && s[cut..].chars().nth(1).is_some()
            {
                let mut out = String::with_capacity(cut + '…'.len_utf8());
                out.push_str(&s[..cut]);
                out.push('…');
                return out;
            }
            s.to_owned()
        }
        _ => s.to_owned(),
    }
}

fn render_backdrop_radial_tex(
    w_i: i32,
    h_i: i32,
    scale: i32,
    tone: LampTone,
    pal: &PaletteRgba,
) -> Option<gdk::MemoryTexture> {
    let pw = (w_i * scale).max(1);
    let ph = (h_i * scale).max(1);
    let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, pw, ph).ok()?;
    surf.set_device_scale(scale as f64, scale as f64);
    let cr = cairo::Context::new(&surf).ok()?;
    let wf = w_i as f64;
    let hf = h_i as f64;
    let rad = wf.max(hf) * 0.65;
    let c = pal.tone(tone);
    let grad = cairo::RadialGradient::new(wf * 0.5, hf * 0.5, 0.0, wf * 0.5, hf * 0.5, rad);
    grad.add_color_stop_rgba(0.0, c.0, c.1, c.2, c.3 * 0.36);
    grad.add_color_stop_rgba(1.0, c.0, c.1, c.2, c.3 * 0.17);
    let _ = cr.set_source(&grad);
    cr.rectangle(0.0, 0.0, wf, hf);
    let _ = cr.fill();
    drop(cr);
    surf.flush();
    let stride = surf.stride() as usize;
    let bytes = surf.take_data().ok()?;
    let gbytes = gtk::glib::Bytes::from_owned(bytes);
    Some(gdk::MemoryTexture::new(
        pw,
        ph,
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
        &gbytes,
        stride,
    ))
}

fn snapshot_backdrop(
    snap: &gtk::Snapshot,
    w: f32,
    h: f32,
    scale: i32,
    st: &LampViewState,
    anim: &AnimClock,
) {
    let v = &st.visual;
    let Some((fill, tone, ripple_progress)) = anim
        .curtain_snapshot(&st.id)
        .or_else(|| v.highlight.map(|t| (1.0, t, None)))
    else {
        return;
    };
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let pal = &st.palette;
    let bounds = graphene::Rect::new(0.0, 0.0, w, h);
    let rr = rounded_rect_gsk(0.0, 0.0, w, h, 7.0);
    snap.push_rounded_clip(&rr);

    let paint_fill = |clip_rect: Option<&graphene::Rect>| {
        if let Some(r) = clip_rect {
            snap.push_clip(r);
        }
        if tone == LampTone::Red {
            snap.append_color(&to_gdk_rgba(pal.red, 0.95), &bounds);
        } else {
            let w_i = w.round().max(1.0) as i32;
            let h_i = h.round().max(1.0) as i32;
            let mut cache = st.backdrop_fill_cache.borrow_mut();
            let hit = cache.as_ref().is_some_and(|c| {
                c.w == w_i && c.h == h_i && c.scale == scale && c.tone == tone && c.palette == *pal
            });
            if !hit {
                *cache = render_backdrop_radial_tex(w_i, h_i, scale, tone, pal).map(|tex| {
                    CachedBackdropFill {
                        w: w_i,
                        h: h_i,
                        scale,
                        tone,
                        palette: *pal,
                        tex,
                    }
                });
            }
            if let Some(c) = cache.as_ref() {
                snap.append_texture(&c.tex, &bounds);
            }
        }
        if clip_rect.is_some() {
            snap.pop();
        }
    };

    if fill >= 0.999 {
        paint_fill(None);
    } else {
        let ch = (h * fill as f32).clamp(0.0, h);
        let cy0 = match st.position {
            BarPosition::Bottom => h - ch,
            BarPosition::Top => 0.0,
        };
        if ch > 0.2 {
            let cr = graphene::Rect::new(0.0, cy0, w, ch);
            paint_fill(Some(&cr));
        }
    }

    if fill >= 0.95
        && v.sheen_mode != SheenMode::None
        && let Some(t) = anim.sheen_sweep_t(v.sheen_mode, tone == LampTone::Red)
        && sheen_band_in_bounds(w as f64, h as f64, t)
    {
        snapshot_sheen_band(
            snap,
            w as f64,
            h as f64,
            t,
            tone == LampTone::Red,
            v.sheen_mode,
        );
    }
    if let Some(p) = ripple_progress {
        snapshot_ripple(snap, w as f64, h as f64, p, tone, pal);
    }
    snap.pop();
}

fn snapshot_sheen_band(
    snap: &gtk::Snapshot,
    w: f64,
    h: f64,
    t: f64,
    is_red: bool,
    mode: SheenMode,
) {
    let sx = -w * 0.35 + t * (w * 1.70);
    let bw = (w * 0.26).clamp(8.0, 28.0);
    let (nx, ny) = (0.906, 0.423);
    let (r, g, b, peak) = match (is_red, mode) {
        (true, SheenMode::Active) => (1.0f32, 0.910f32, 0.922f32, 0.38f32),
        (true, SheenMode::Waiting) => (1.0, 0.910, 0.922, 0.32),
        (false, SheenMode::Active) => (1.0, 0.973, 0.878, 0.34),
        (false, SheenMode::Waiting) => (1.0, 0.973, 0.878, 0.28),
        (_, SheenMode::None) => return,
    };
    let cy = h * 0.5;
    if !crate::anim::sheen_band_in_bounds(w, h, t) {
        return;
    }
    let stops = [
        gsk::ColorStop::new(0.0, gdk::RGBA::new(r, g, b, 0.0)),
        gsk::ColorStop::new(0.38, gdk::RGBA::new(r, g, b, peak)),
        gsk::ColorStop::new(0.56, gdk::RGBA::new(r, g, b, peak * 0.25)),
        gsk::ColorStop::new(1.0, gdk::RGBA::new(r, g, b, 0.0)),
    ];
    // Keep full (0, 0, w, h) bounds: GTK 4.24's GskCairoRenderer partial-damage
    // redraw clips adjacent text glyph rows if the sheen gradient is narrowed to
    // the moving band after cover art was previously drawn.
    snap.append_linear_gradient(
        &graphene::Rect::new(0.0, 0.0, w as f32, h as f32),
        &graphene::Point::new((sx - bw * nx) as f32, (cy - bw * ny) as f32),
        &graphene::Point::new((sx + bw * nx) as f32, (cy + bw * ny) as f32),
        &stops,
    );
}

fn snapshot_ripple(
    snap: &gtk::Snapshot,
    w: f64,
    h: f64,
    p: f64,
    tone: LampTone,
    pal: &PaletteRgba,
) {
    let e = ease_out_cubic(p);
    // Panic-safe even when allocated height < 18.42 px.
    let max_r = (w.max(h) * 0.56).min(h * 0.95).max(2.5);
    let r = (2.5 + e * (max_r - 2.5)) as f32;
    let alpha = (1.0 - p) * 0.95;
    let (rc, ra) = if tone == LampTone::Red {
        (
            if pal.id == PaletteId::Paper {
                pal.ink
            } else {
                pal.bright
            },
            alpha * 0.90,
        )
    } else {
        (pal.tone(tone), alpha)
    };
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let rr = rounded_rect_gsk(cx - r, cy - r, r * 2.0, r * 2.0, r);
    snap.append_border(&rr, &[1.8; 4], &[to_gdk_rgba(rc, ra); 4]);
}

fn draw_instrument(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let pal = &st.palette;
    let v = &st.visual;
    let tone = v.tone;
    let inverted = v.inverted;
    let color = pal.tone(tone);
    let cy = h * 0.5;
    let (_, raw_flip, raw_y, pop_scale) = anim.instrument_motion(&st.id);
    let flip = raw_flip.clamp(-12.0, 12.0);
    let pop_y = match st.position {
        BarPosition::Bottom => raw_y,
        BarPosition::Top => -raw_y,
    };
    if st.has_visible_label {
        if flip.abs() > 0.05 {
            cr.translate(flip, 0.0);
        }
    } else if flip.abs() > 0.05 || pop_y.abs() > 0.05 || (pop_scale - 1.0).abs() > 0.005 {
        cr.translate(flip + w * 0.5, pop_y + h * 0.5);
        cr.scale(pop_scale, pop_scale);
        cr.translate(-w * 0.5, -h * 0.5);
    }

    if st.style == LampStyle::Fresnel {
        let cx = w * 0.5;
        let active = tone != LampTone::Dim;
        if active && !inverted {
            cr.arc(cx, cy, 8.0, 0.0, 2.0 * PI);
            set_rgba(cr, color, 0.22);
            let _ = cr.fill();
        }
        cr.arc(cx, cy, 5.4, 0.0, 2.0 * PI);
        set_rgba(cr, if inverted { pal.ink } else { pal.well_bg }, 0.9);
        let _ = cr.fill_preserve();
        set_rgba(cr, if inverted { pal.ink } else { pal.dim }, 0.65);
        cr.set_line_width(1.1);
        let _ = cr.stroke();
        cr.arc(cx, cy, 3.6, 0.0, 2.0 * PI);
        set_rgba(cr, color, if active { 1.0 } else { 0.45 });
        let _ = cr.fill();
        return;
    }

    cr.set_line_cap(cairo::LineCap::Round);
    match st.id.as_ref() {
        "roundhouse" => {
            let cx = w * 0.5;
            let arc_cy = cy + 1.3;
            cr.set_line_width(2.0);
            for idx in 0..3 {
                let r = 9.6 - idx as f64 * 3.0;
                cr.new_sub_path();
                cr.arc(cx, arc_cy, r, PI * 0.75, PI * 2.25);
            }
            if inverted {
                set_rgba(cr, pal.ink, 0.26);
            } else {
                set_rgba(cr, pal.dim, 0.30);
            }
            let _ = cr.stroke();

            // Roundhouse's lamp says when a reading is trouble: a build at 100% CPU is not.
            let calm_colors = [(pal.fg, 0.65), (pal.frost, 0.85), (pal.blue, 0.75)];
            for (idx, (&ratio, &(base_c, base_a))) in
                v.rings.iter().zip(calm_colors.iter()).enumerate()
            {
                if ratio < 0.0 {
                    continue;
                }
                let r = 9.6 - idx as f64 * 3.0;
                let span = (PI * 1.5) * ratio.clamp(0.05, 1.0);
                let (rc, ra) = if inverted {
                    (pal.ink, 0.94)
                } else if tone == LampTone::Red {
                    (pal.red, 0.95)
                } else if tone == LampTone::Orange {
                    (pal.orange, 0.95)
                } else if tone == LampTone::Yellow {
                    (pal.yellow, 0.95)
                } else {
                    (base_c, base_a)
                };
                cr.arc(cx, arc_cy, r, PI * 0.75, PI * 0.75 + span);
                set_rgba(cr, rc, ra);
                let _ = cr.stroke();
            }
        }
        "switchyard" => {
            let hw = 13.0;
            let hh = 22.0;
            let hx = (w - hw) * 0.5;
            let hy = cy - hh * 0.5;
            rounded_rect(cr, hx, hy, hw, hh, 5.5);
            if inverted {
                set_rgba(cr, pal.ink, 0.92);
                let _ = cr.fill_preserve();
                set_rgba(cr, pal.ink, 0.98);
            } else {
                set_rgba(cr, pal.well_bg, 0.95);
                let _ = cr.fill_preserve();
                set_rgba(cr, pal.dim, 0.65);
            }
            cr.set_line_width(1.1);
            let _ = cr.stroke();
            let lx = w * 0.5;
            for (idx, (aspect, col)) in [
                (SwitchyardAspect::Red, pal.red),
                (SwitchyardAspect::Amber, pal.yellow),
                (SwitchyardAspect::Green, pal.green),
            ]
            .into_iter()
            .enumerate()
            {
                let ly = hy + 4.4 + idx as f64 * 6.6;
                let lit = v.aspect == aspect;
                if lit && !inverted && aspect != SwitchyardAspect::Green {
                    cr.arc(lx, ly, 4.6, 0.0, 2.0 * PI);
                    set_rgba(cr, col, 0.26);
                    let _ = cr.fill();
                }
                cr.arc(lx, ly, if lit { 2.7 } else { 1.7 }, 0.0, 2.0 * PI);
                let alpha = if lit {
                    if aspect == SwitchyardAspect::Green && tone == LampTone::Green {
                        0.78
                    } else {
                        1.0
                    }
                } else {
                    0.18
                };
                set_rgba(cr, col, alpha);
                let _ = cr.fill();
            }
        }
        "broker" => {
            let cx = w * 0.5;
            let fill = v.broker_fill;
            cr.set_line_width(2.2);
            cr.arc(cx, cy, 9.0, 0.0, 2.0 * PI);
            set_rgba(
                cr,
                if inverted { pal.ink } else { pal.dim },
                if inverted { 0.26 } else { 0.32 },
            );
            let _ = cr.stroke();
            if fill > 0.01 {
                cr.arc(
                    cx,
                    cy,
                    9.0,
                    -PI / 2.0,
                    -PI / 2.0 + 2.0 * PI * fill.clamp(0.0, 1.0),
                );
                set_rgba(
                    cr,
                    if inverted { pal.ink } else { pal.frost },
                    if inverted { 0.94 } else { 0.95 },
                );
                let _ = cr.stroke();
            }
            cr.arc(cx, cy, 3.0, 0.0, 2.0 * PI);
            set_rgba(
                cr,
                if inverted {
                    pal.ink
                } else if v.broker_asking {
                    pal.yellow
                } else if tone == LampTone::Dim {
                    pal.fg
                } else {
                    color
                },
                if inverted {
                    0.94
                } else if v.broker_asking {
                    1.0
                } else if tone == LampTone::Dim {
                    0.65
                } else {
                    0.92
                },
            );
            let _ = cr.fill();
        }
        "logbook" => {
            if v.logbook_active {
                let rec = v.logbook_recording;
                let bar_w = 2.8;
                let step = 4.5;
                let x0 = (w - 20.8) * 0.5;
                for (i, explicit) in v.logbook_levels.iter().enumerate() {
                    // No level is drawn as none: a made-up one would say the
                    // mic hears something.
                    let lv = explicit.unwrap_or(if rec {
                        0.0
                    } else {
                        0.28 + 0.25 * (i % 2) as f64
                    });
                    let bh = (lv.clamp(0.18, 1.0) * 20.0).max(4.0);
                    rounded_rect(cr, x0 + i as f64 * step, cy - bh * 0.5, bar_w, bh, 1.3);
                }
                let col = if inverted {
                    pal.ink
                } else if rec {
                    pal.red
                } else {
                    pal.frost
                };
                set_rgba(cr, col, 0.95);
                let _ = cr.fill();
            } else {
                let cx = w * 0.5;
                let (col, alpha) = match v.logbook_note {
                    _ if inverted => (pal.ink, 0.9),
                    LogbookNote::Busy => (pal.yellow, 0.95),
                    LogbookNote::Unknown => (pal.dim, 0.7),
                    LogbookNote::Idle => (pal.dim, 0.85),
                };
                set_rgba(cr, col, alpha);
                cr.set_line_width(1.6);
                if v.logbook_note == LogbookNote::Unknown {
                    cr.set_dash(&[2.2, 1.8], 0.0);
                }
                rounded_rect(cr, cx - 3.2, cy - 8.0, 6.4, 9.8, 3.2);
                cr.new_sub_path();
                cr.arc(cx, cy - 0.8, 6.0, 0.0, PI);
                cr.move_to(cx, cy + 5.2);
                cr.line_to(cx, cy + 8.2);
                cr.move_to(cx - 3.2, cy + 8.2);
                cr.line_to(cx + 3.2, cy + 8.2);
                let _ = cr.stroke();
                cr.set_dash(&[], 0.0);
            }
            if v.logbook_problem {
                set_rgba(cr, if inverted { pal.ink } else { pal.red }, 1.0);
                cr.new_sub_path();
                cr.arc(w - 2.6, cy - 8.0, 2.4, 0.0, 2.0 * PI);
                let _ = cr.fill();
            }
        }
        "tender" => {
            let tank_w = 4.0;
            let step = 5.6;
            let x0 = (w - 20.8) * 0.5;
            let tank_h = 19.0;
            let y0 = cy - 9.5;
            // With nothing true to draw, four empty tanks.
            let shown = if v.tanks.is_empty() {
                4
            } else {
                v.tanks.len().min(4)
            };
            for i in 0..shown {
                let bx = x0 + i as f64 * step;
                rounded_rect(cr, bx, y0, tank_w, tank_h, 1.4);
            }
            if inverted {
                set_rgba(cr, pal.ink, 0.26);
            } else {
                set_rgba(cr, pal.dim, 0.28);
            }
            let _ = cr.fill();
            for (i, tank) in v.tanks.iter().take(4).enumerate() {
                let bx = x0 + i as f64 * step;
                let fh = (tank_h * tank.fill.clamp(0.08, 1.0)).max(3.0);
                let (c, a) = match tank_paint(tank) {
                    TankPaint::Empty => continue,
                    _ if inverted => (pal.ink, 0.94),
                    TankPaint::Out => (pal.red, 0.95),
                    TankPaint::Low => (pal.yellow, 0.95),
                    TankPaint::Ok => (pal.fg, 0.62),
                    TankPaint::Stale => (pal.fg, 0.34),
                };
                rounded_rect(cr, bx, y0 + tank_h - fh, tank_w, fh, 1.4);
                set_rgba(cr, c, a);
                let _ = cr.fill();
            }
            if v.tender_locked {
                // Paid calls are locked: a bar across the tanks, on a gap so it reads over any fill.
                rounded_rect(cr, x0 - 0.6, cy - 2.6, 22.0, 5.2, 2.0);
                cr.set_operator(gtk::cairo::Operator::Clear);
                let _ = cr.fill();
                cr.set_operator(gtk::cairo::Operator::Over);
                rounded_rect(cr, x0 - 0.6, cy - 1.3, 22.0, 2.6, 1.3);
                set_rgba(cr, if inverted { pal.ink } else { pal.purple }, 1.0);
                let _ = cr.fill();
            }
        }
        "points" => {
            let vol = v.points_vol;
            let muted = v.points_muted;
            let track_x = 1.0;
            let track_w = (w - 2.0).max(8.0);
            rounded_rect(cr, track_x, cy - 2.5, track_w, 5.0, 2.5);
            if inverted {
                set_rgba(cr, pal.ink, 0.26);
            } else {
                set_rgba(cr, pal.dim, 0.30);
            }
            let _ = cr.fill();
            let fw = (track_w * vol).max(3.0);
            rounded_rect(cr, track_x, cy - 2.5, fw, 5.0, 2.5);
            set_rgba(
                cr,
                if inverted {
                    pal.ink
                } else if muted {
                    pal.dim
                } else {
                    pal.frost
                },
                if inverted { 0.85 } else { 0.92 },
            );
            let _ = cr.fill();
            let knob_r = 3.5;
            let knob_x = (track_x + fw).clamp(track_x + knob_r, w - 1.0 - knob_r);
            cr.arc(knob_x, cy, knob_r, 0.0, 2.0 * PI);
            set_rgba(
                cr,
                if inverted {
                    pal.ink
                } else if muted {
                    pal.dim
                } else {
                    pal.bright
                },
                1.0,
            );
            let _ = cr.fill();
        }
        "coupler" => {
            let outline = if inverted { pal.ink } else { pal.dim };
            rounded_rect(cr, 1.2, cy - 5.5, 16.8, 11.0, 2.3);
            set_rgba(cr, outline, if inverted { 0.94 } else { 0.78 });
            cr.set_line_width(1.4);
            let _ = cr.stroke();
            rounded_rect(cr, 19.0, cy - 2.5, 2.0, 5.0, 0.8);
            set_rgba(cr, outline, if inverted { 0.94 } else { 0.78 });
            let _ = cr.fill();
            if let Some(bat) = v.coupler_bat {
                // Coupler decides what is low (its thresholds and hours left are the user's).
                let (bc, ba) = match v.coupler_tone {
                    _ if inverted => (pal.ink, 0.94),
                    LampTone::Red => (pal.red, 0.95),
                    LampTone::Yellow => (pal.yellow, 0.95),
                    LampTone::Frost => (pal.frost, 0.90),
                    _ => (pal.fg, 0.72),
                };
                let bw = (12.8 * bat.clamp(0.08, 1.0)).max(2.4);
                rounded_rect(cr, 3.2, cy - 3.5, bw, 7.0, 1.2);
                set_rgba(cr, bc, ba);
                let _ = cr.fill();
            }
            if v.coupler_off {
                cr.move_to(4.4, cy + 7.2);
                cr.line_to(15.0, cy - 7.2);
                cr.set_line_width(1.4);
                set_rgba(cr, outline, 0.94);
                let _ = cr.stroke();
            }
            if v.coupler_lights_on {
                cr.arc(18.6, cy - 5.8, 3.1, 0.0, 2.0 * PI);
                set_rgba(cr, if inverted { pal.red } else { pal.well_bg }, 0.95);
                let _ = cr.fill();
                cr.arc(18.6, cy - 5.8, 2.1, 0.0, 2.0 * PI);
                set_rgba(cr, if inverted { pal.ink } else { pal.yellow }, 0.98);
                let _ = cr.fill();
            }
        }
        "coupler-drives" => {
            let outline = if inverted {
                pal.ink
            } else {
                match v.drives_aspect {
                    DrivesAspect::Blocked => pal.red,
                    DrivesAspect::Flushing | DrivesAspect::Locked => pal.yellow,
                    DrivesAspect::Mounted => pal.frost,
                    DrivesAspect::Quiet => pal.dim,
                }
            };
            let mark = if inverted { pal.red } else { outline };
            // USB drive body + right-side plug tab with two pin notches.
            rounded_rect(cr, 1.6, cy - 5.5, 13.8, 11.0, 2.4);
            if inverted {
                set_rgba(cr, pal.ink, 0.94);
                let _ = cr.fill();
            } else {
                if v.drives_aspect == DrivesAspect::Mounted {
                    set_rgba(cr, outline, 0.16);
                    let _ = cr.fill_preserve();
                }
                set_rgba(cr, outline, 0.92);
                cr.set_line_width(1.4);
                let _ = cr.stroke();
            }
            rounded_rect(cr, 15.4, cy - 3.2, 5.0, 6.4, 1.1);
            set_rgba(cr, outline, if inverted { 0.94 } else { 0.85 });
            cr.set_line_width(1.25);
            let _ = cr.stroke();
            for dy in [-1.3, 1.3] {
                cr.arc(17.9, cy + dy, 0.75, 0.0, 2.0 * PI);
                set_rgba(cr, outline, if inverted { 0.94 } else { 0.85 });
                let _ = cr.fill();
            }
            match v.drives_aspect {
                DrivesAspect::Blocked => {
                    rounded_rect(cr, 7.6, cy - 3.4, 1.8, 4.2, 0.8);
                    set_rgba(cr, mark, 0.98);
                    let _ = cr.fill();
                    cr.arc(8.5, cy + 2.6, 1.0, 0.0, 2.0 * PI);
                    set_rgba(cr, mark, 0.98);
                    let _ = cr.fill();
                }
                DrivesAspect::Flushing => {
                    for (i, bh) in [4.0, 6.8, 5.0].into_iter().enumerate() {
                        rounded_rect(cr, 4.3 + i as f64 * 3.1, cy + 3.2 - bh, 1.9, bh, 0.7);
                        set_rgba(cr, mark, 0.96);
                        let _ = cr.fill();
                    }
                }
                DrivesAspect::Locked => {
                    cr.arc(8.5, cy - 1.2, 2.1, PI, 0.0);
                    set_rgba(cr, mark, 0.96);
                    cr.set_line_width(1.3);
                    let _ = cr.stroke();
                    rounded_rect(cr, 5.6, cy - 0.8, 5.8, 4.4, 1.0);
                    set_rgba(cr, mark, 0.96);
                    let _ = cr.fill();
                }
                DrivesAspect::Mounted => {
                    cr.arc(6.0, cy, 2.0, 0.0, 2.0 * PI);
                    set_rgba(cr, mark, 0.96);
                    let _ = cr.fill();
                }
                DrivesAspect::Quiet => {}
            }
        }
        "tablet" => {
            let cx = w * 0.5;
            let main_col = if inverted {
                pal.ink
            } else if tone == LampTone::Dim {
                pal.dim
            } else {
                color
            };
            // On inverted red alert pills, shapes fill with `pal.ink`, so inner
            // cutouts (X, token, jack pins) punch through in `pal.red` (>= 6:1).
            let mark_col = if inverted { pal.red } else { main_col };
            match v.tablet_aspect {
                TabletAspect::Eth => {
                    let jw = 13.0;
                    let jh = 11.0;
                    let jx = cx - jw * 0.5;
                    let jy = cy - jh * 0.5 - 0.5;
                    rounded_rect(cr, jx, jy, jw, jh, 2.0);
                    set_rgba(cr, if inverted { pal.ink } else { pal.well_bg }, 0.92);
                    let _ = cr.fill_preserve();
                    set_rgba(cr, main_col, 0.92);
                    cr.set_line_width(1.3);
                    let _ = cr.stroke();
                    // Latch notch on bottom edge.
                    rounded_rect(cr, cx - 2.6, jy + jh - 0.6, 5.2, 2.2, 0.7);
                    set_rgba(cr, main_col, 0.92);
                    let _ = cr.fill();
                    // 4 pins inside.
                    cr.set_line_width(1.1);
                    for i in 0..4 {
                        let px = cx - 3.3 + i as f64 * 2.2;
                        cr.move_to(px, jy + 2.6);
                        cr.line_to(px, jy + 6.4);
                    }
                    set_rgba(cr, mark_col, 0.90);
                    let _ = cr.stroke();
                }
                TabletAspect::Wifi | TabletAspect::Portal => {
                    let base_y = cy + 5.2;
                    let pct = v.tablet_pct.unwrap_or(1.0);
                    let levels = [pct > 0.0, pct >= 0.25, pct >= 0.55, pct >= 0.80];
                    let is_portal = v.tablet_aspect == TabletAspect::Portal;
                    let arc_col = if inverted {
                        pal.ink
                    } else if is_portal {
                        pal.orange
                    } else {
                        main_col
                    };
                    let unlit_col = if inverted { pal.ink } else { pal.dim };
                    cr.set_line_width(1.55);
                    for (idx, r) in [3.8, 6.8, 9.8].into_iter().enumerate() {
                        cr.new_sub_path();
                        cr.arc(cx, base_y, r, -PI * 0.76, -PI * 0.24);
                        let lit = levels[idx + 1];
                        set_rgba(
                            cr,
                            if lit { arc_col } else { unlit_col },
                            if lit { 0.95 } else { 0.28 },
                        );
                        let _ = cr.stroke();
                    }
                    cr.arc(cx, base_y, 1.5, 0.0, 2.0 * PI);
                    set_rgba(cr, arc_col, if levels[0] { 0.98 } else { 0.35 });
                    let _ = cr.fill();
                    if is_portal {
                        cr.arc(cx + 6.8, cy - 5.2, 2.6, 0.0, 2.0 * PI);
                        set_rgba(cr, if inverted { pal.red } else { pal.well_bg }, 0.95);
                        let _ = cr.fill();
                        cr.arc(cx + 6.8, cy - 5.2, 1.8, 0.0, 2.0 * PI);
                        set_rgba(cr, if inverted { pal.ink } else { pal.orange }, 0.98);
                        let _ = cr.fill();
                    }
                }
                TabletAspect::Down => {
                    let bw = 13.0;
                    let bh = 11.0;
                    let bx = cx - bw * 0.5;
                    let by = cy - bh * 0.5;
                    rounded_rect(cr, bx, by, bw, bh, 2.2);
                    set_rgba(cr, if inverted { pal.ink } else { pal.well_bg }, 0.94);
                    let _ = cr.fill_preserve();
                    set_rgba(cr, main_col, 0.92);
                    cr.set_line_width(1.3);
                    let _ = cr.stroke();
                    cr.move_to(bx + 3.2, by + 2.6);
                    cr.line_to(bx + bw - 3.2, by + bh - 2.6);
                    cr.move_to(bx + bw - 3.2, by + 2.6);
                    cr.line_to(bx + 3.2, by + bh - 2.6);
                    set_rgba(cr, mark_col, 0.96);
                    cr.set_line_width(1.5);
                    let _ = cr.stroke();
                }
                TabletAspect::Off | TabletAspect::VpnEth | TabletAspect::VpnWifi => {
                    let r = 6.2;
                    let arch_y = cy - 0.8;
                    let base_y = cy + 6.2;
                    // Railway tunnel portal arch.
                    cr.new_path();
                    cr.move_to(cx - r, base_y);
                    cr.line_to(cx - r, arch_y);
                    cr.arc(cx, arch_y, r, PI, 0.0);
                    cr.line_to(cx + r, base_y);
                    cr.close_path();
                    if v.tablet_aspect == TabletAspect::Off {
                        let (c, a) = if inverted || tone != LampTone::Dim {
                            (main_col, 0.95)
                        } else {
                            (pal.dim, 0.55)
                        };
                        set_rgba(cr, c, a);
                        cr.set_line_width(1.35);
                        let _ = cr.stroke();
                    } else {
                        set_rgba(cr, if inverted { pal.ink } else { pal.well_bg }, 0.95);
                        let _ = cr.fill_preserve();
                        set_rgba(cr, main_col, 0.95);
                        cr.set_line_width(1.35);
                        let _ = cr.stroke();
                        // Single-line railway token inside the portal.
                        cr.arc(cx, cy + 0.8, 2.7, 0.0, 2.0 * PI);
                        set_rgba(cr, mark_col, 0.98);
                        let _ = cr.fill();
                        // Carrier pip at lower-right.
                        if v.tablet_aspect == TabletAspect::VpnWifi {
                            cr.arc(cx + 6.3, base_y - 1.2, 2.6, 0.0, 2.0 * PI);
                            set_rgba(cr, if inverted { pal.red } else { pal.well_bg }, 0.95);
                            let _ = cr.fill();
                            cr.new_sub_path();
                            cr.arc(cx + 6.3, base_y + 0.2, 2.4, -PI * 0.78, -PI * 0.22);
                            set_rgba(cr, if inverted { pal.ink } else { pal.green }, 0.95);
                            cr.set_line_width(1.1);
                            let _ = cr.stroke();
                        } else {
                            rounded_rect(cr, cx + 4.4, base_y - 2.9, 3.6, 3.6, 0.9);
                            set_rgba(cr, if inverted { pal.red } else { pal.well_bg }, 0.95);
                            let _ = cr.fill();
                            rounded_rect(cr, cx + 5.1, base_y - 2.2, 2.2, 2.2, 0.5);
                            set_rgba(cr, if inverted { pal.ink } else { pal.green }, 0.94);
                            let _ = cr.fill();
                        }
                    }
                }
            }
        }
        "depot" => {
            let x0 = 3.0;
            let x1 = w - 3.0;
            let span = (x1 - x0).max(8.0);
            let (k0, k1, k2) = if v.depot_light {
                (0.28, 0.66, 0.36)
            } else {
                (0.72, 0.34, 0.64)
            };
            let accent = if inverted {
                pal.ink
            } else {
                match tone {
                    LampTone::Red => pal.red,
                    LampTone::Orange => pal.orange,
                    LampTone::Yellow => pal.yellow,
                    _ => pal.frost,
                }
            };
            let track_col = if inverted { pal.ink } else { pal.fg };
            let hollow_fill = if inverted { pal.red } else { pal.well_bg };
            let hollow_ring = if inverted { pal.ink } else { pal.bright };
            let tracks = [
                (cy - 5.5, x0 + span * k0, false),
                (cy, x0 + span * k1, true),
                (cy + 5.5, x0 + span * k2, false),
            ];
            for (ty, kx, solid) in tracks {
                cr.set_line_width(1.55);
                cr.move_to(x0, ty);
                cr.line_to(x1, ty);
                if solid {
                    set_rgba(cr, accent, if inverted { 0.96 } else { 0.92 });
                } else {
                    set_rgba(cr, track_col, if inverted { 0.72 } else { 0.62 });
                }
                let _ = cr.stroke();

                if solid
                    && !inverted
                    && matches!(tone, LampTone::Yellow | LampTone::Orange | LampTone::Red)
                {
                    cr.arc(kx, ty, 4.1, 0.0, 2.0 * PI);
                    set_rgba(cr, accent, 0.24);
                    let _ = cr.fill();
                }
                cr.arc(kx, ty, 2.35, 0.0, 2.0 * PI);
                if solid {
                    set_rgba(cr, accent, 0.98);
                    let _ = cr.fill();
                } else {
                    set_rgba(cr, hollow_fill, 0.98);
                    let _ = cr.fill_preserve();
                    set_rgba(cr, hollow_ring, 0.95);
                    cr.set_line_width(1.25);
                    let _ = cr.stroke();
                }
            }
        }
        "freight" => {
            let outline = if inverted {
                pal.ink
            } else if v.freight_conflict {
                pal.red
            } else if v.freight_pct.is_some() {
                pal.frost
            } else {
                pal.dim
            };
            rounded_rect(cr, 1.5, cy - 5.5, 19.0, 9.5, 1.8);
            if inverted {
                set_rgba(cr, pal.ink, 0.94);
                let _ = cr.fill();
            } else {
                if v.freight_pct.is_some() {
                    set_rgba(cr, outline, 0.14);
                    let _ = cr.fill_preserve();
                }
                set_rgba(cr, outline, 0.92);
                cr.set_line_width(1.35);
                let _ = cr.stroke();
            }
            if v.freight_conflict {
                rounded_rect(cr, 10.1, cy - 3.6, 1.8, 4.1, 0.6);
                set_rgba(cr, pal.red, 0.98);
                let _ = cr.fill();
                cr.arc(11.0, cy + 2.0, 0.95, 0.0, 2.0 * PI);
                let _ = cr.fill();
            } else if let Some(pct) = v.freight_pct {
                let fill_w = (15.0 * (pct as f64 / 100.0)).clamp(2.0, 15.0);
                rounded_rect(cr, 3.5, cy - 3.5, fill_w, 5.5, 0.9);
                set_rgba(cr, if inverted { pal.ink } else { pal.frost }, 0.92);
                let _ = cr.fill();
            } else {
                rounded_rect(cr, 7.5, cy - 4.0, 7.0, 6.5, 0.9);
                set_rgba(cr, outline, if inverted { 0.85 } else { 0.45 });
                let _ = cr.fill();
                if v.freight_mounted {
                    cr.arc(11.0, cy - 0.8, 1.5, 0.0, 2.0 * PI);
                    set_rgba(cr, pal.yellow, 0.96);
                    let _ = cr.fill();
                }
            }
            for wx in [6.0, 16.0] {
                cr.arc(wx, cy + 6.0, 1.6, 0.0, 2.0 * PI);
                set_rgba(cr, outline, 0.92);
                let _ = cr.fill();
            }
        }
        _ => {}
    }
}

fn snapshot_chrome_overlay(snap: &gtk::Snapshot, w: f32, h: f32, st: &LampViewState) {
    let pal = &st.palette;
    let v = &st.visual;

    let append_pill = |x: f32, y: f32, pw: f32, ph: f32, r: f32, col: gdk::RGBA| {
        let rr = rounded_rect_gsk(x, y, pw, ph, r);
        snap.push_rounded_clip(&rr);
        snap.append_color(&col, &graphene::Rect::new(x, y, pw, ph));
        snap.pop();
    };

    if let Some(p) = v.progress {
        let bw = (w - 12.0).max(4.0);
        let y = h - 3.0;
        append_pill(6.0, y, bw, 2.2, 1.1, to_gdk_rgba(pal.dim, 0.35));
        append_pill(
            6.0,
            y,
            (bw * p as f32).max(2.0),
            2.2,
            1.1,
            to_gdk_rgba(
                if v.is_playing { pal.frost } else { pal.dim },
                if v.is_playing { 0.95 } else { 0.75 },
            ),
        );
    }

    if let Some(strip) = v.strip.as_deref() {
        let bw = (w - 10.0).max(8.0);
        let y = h - 2.0;
        append_pill(5.0, y, bw, 1.8, 0.9, to_gdk_rgba(pal.dim, 0.25));
        if !strip.events.is_empty() {
            let col = to_gdk_rgba(pal.purple, 0.85);
            for [a, b] in &strip.events {
                let x0 = 5.0 + a.clamp(0.0, 1.0) as f32 * bw;
                let x1 = 5.0 + b.clamp(0.0, 1.0) as f32 * bw;
                append_pill(x0, y, (x1 - x0).max(2.0), 1.8, 0.9, col);
            }
        }
        if let Some([a, b]) = strip.next {
            let x0 = 5.0 + a.clamp(0.0, 1.0) as f32 * bw;
            let x1 = 5.0 + b.clamp(0.0, 1.0) as f32 * bw;
            append_pill(
                x0,
                y,
                (x1 - x0).max(2.0),
                1.8,
                0.9,
                to_gdk_rgba(pal.yellow, 0.95),
            );
        }
        let nx = 5.0 + strip.now.clamp(0.0, 1.0) as f32 * bw;
        append_pill(
            nx - 1.8,
            y - 0.9,
            3.6,
            3.6,
            1.8,
            to_gdk_rgba(pal.bright, 1.0),
        );
    }

    if !v.logbook_marks.is_empty() {
        let bw = (w - 10.0).max(6.0);
        let y = h - 4.8;
        append_pill(5.0, y, bw, 2.0, 1.0, to_gdk_rgba(pal.ink, 0.28));
        let col = to_gdk_rgba(pal.yellow, 0.96);
        for &m in &v.logbook_marks {
            let tx = 5.0 + m.clamp(0.0, 1.0) as f32 * bw;
            append_pill((tx - 1.2).max(5.0), y - 0.3, 2.4, 2.6, 1.0, col);
        }
    }
}

fn draw_action_icon(cr: &cairo::Context, w: f64, h: f64, icon: &str, col: Rgba) {
    set_rgba(cr, col, 0.95);
    cr.set_line_width(1.3);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.set_line_join(cairo::LineJoin::Round);
    let cx = w * 0.5;
    let cy = h * 0.5;
    match icon {
        "flag" => {
            cr.move_to(cx - 2.8, cy + 4.2);
            cr.line_to(cx - 2.8, cy - 4.0);
            let _ = cr.stroke();
            cr.move_to(cx - 2.8, cy - 3.8);
            cr.line_to(cx + 3.4, cy - 1.6);
            cr.line_to(cx - 2.8, cy + 0.6);
            cr.close_path();
            let _ = cr.fill();
        }
        "note" => {
            rounded_rect(cr, cx - 3.6, cy - 4.2, 7.2, 8.4, 1.2);
            let _ = cr.stroke();
            cr.move_to(cx - 1.8, cy - 1.2);
            cr.line_to(cx + 1.8, cy - 1.2);
            cr.move_to(cx - 1.8, cy + 1.5);
            cr.line_to(cx + 1.0, cy + 1.5);
            let _ = cr.stroke();
        }
        "stop" => {
            rounded_rect(cr, cx - 3.2, cy - 3.2, 6.4, 6.4, 1.3);
            let _ = cr.fill();
        }
        _ => {
            cr.arc(cx, cy, 2.2, 0.0, 2.0 * PI);
            let _ = cr.fill();
        }
    }
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let rr = r.min(w * 0.5).min(h * 0.5).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - rr, y + rr, rr, -PI / 2.0, 0.0);
    cr.arc(x + w - rr, y + h - rr, rr, 0.0, PI / 2.0);
    cr.arc(x + rr, y + h - rr, rr, PI / 2.0, PI);
    cr.arc(x + rr, y + rr, rr, PI, 3.0 * PI / 2.0);
    cr.close_path();
}

fn set_rgba(cr: &cairo::Context, (r, g, b, a): Rgba, alpha_mul: f64) {
    cr.set_source_rgba(r, g, b, a * alpha_mul);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gantry_core::protocol::ClassField;

    fn frame(text: &str, class: &str) -> LampFrame {
        LampFrame {
            text: text.into(),
            class: ClassField::One(class.into()),
            ..Default::default()
        }
    }

    #[test]
    fn points_label_preserves_glyph_and_handles_show_value() {
        let cfg = LampConfig::default();
        let desk_pct = LampFrame {
            text: "\u{f04c3} Desk 50%".into(),
            class: ClassField::One("quiet".into()),
            percentage: Some(50.0),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("points", &cfg, Some(&desk_pct), true, true),
            Some(("\u{f04c3} Desk 50%".into(), false))
        );
        assert_eq!(
            instrument_label("points", &cfg, Some(&desk_pct), true, false),
            Some(("\u{f04c3} Desk".into(), false))
        );

        let desk_legacy = LampFrame {
            text: "\u{f04c3} Desk 50".into(),
            class: ClassField::One("quiet".into()),
            percentage: Some(50.0),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("points", &cfg, Some(&desk_legacy), true, true),
            Some(("\u{f04c3} Desk 50%".into(), false))
        );
        assert_eq!(
            instrument_label("points", &cfg, Some(&desk_legacy), true, false),
            Some(("\u{f04c3} Desk".into(), false))
        );

        let headset = LampFrame {
            text: "\u{f02ce} Arctis 65%".into(),
            class: ClassField::One("quiet".into()),
            percentage: Some(65.0),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("points", &cfg, Some(&headset), true, false),
            Some(("\u{f02ce} Arctis".into(), false))
        );

        let mon2 = LampFrame {
            text: "\u{f0841} Monitor 2".into(),
            class: ClassField::One("quiet".into()),
            percentage: Some(50.0),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("points", &cfg, Some(&mon2), true, false),
            Some(("\u{f0841} Monitor 2".into(), false))
        );
        assert_eq!(
            instrument_label("points", &cfg, Some(&mon2), true, true),
            Some(("\u{f0841} Monitor 2".into(), false))
        );
        let forced = LampConfig {
            show_value: Some(true),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("points", &forced, Some(&mon2), true, true),
            Some(("\u{f0841} Monitor 2 50%".into(), false))
        );

        let muted = frame("\u{f075f} Desk muted", "muted");
        assert_eq!(
            instrument_label("points", &cfg, Some(&muted), true, false),
            Some(("\u{f075f} Desk".into(), false))
        );
        let muted_only = frame("\u{f075f} muted", "muted");
        assert_eq!(
            instrument_label("points", &cfg, Some(&muted_only), true, false),
            Some(("\u{f075f} muted".into(), false))
        );

        let offline = frame("\u{f0581} …", "offline");
        assert_eq!(
            instrument_label("points", &cfg, Some(&offline), true, false),
            Some(("\u{f0581} …".into(), false))
        );
        assert_eq!(
            classic_label_for("points", &cfg, Some(&desk_pct), false),
            ("\u{f04c3} Desk".into(), false)
        );
        assert_eq!(
            classic_label_for(
                "points",
                &cfg,
                Some(&frame("\u{f0581} nothing", "amber")),
                false
            ),
            ("\u{f0581} nothing".into(), false)
        );
    }

    #[test]
    fn coupler_gauge_shows_only_what_coupler_says() {
        assert_eq!(compute_visual("coupler", None).coupler_bat, None);
        let off = LampFrame {
            class: ClassField::Many(vec!["quiet".into(), "bluetooth-off".into()]),
            lights_on: Some(false),
            tooltip: "Key lights on".into(),
            ..Default::default()
        };
        let v = compute_visual("coupler", Some(&off));
        assert!(v.coupler_bat.is_none() && v.coupler_off && !v.coupler_lights_on);
        // 60% can still be amber: it will not last the day.
        let short = LampFrame {
            class: ClassField::One("amber".into()),
            percentage: Some(60.0),
            ..Default::default()
        };
        let v = compute_visual("coupler", Some(&short));
        assert_eq!(
            (v.coupler_bat, v.coupler_tone),
            (Some(0.6), LampTone::Yellow)
        );
    }

    #[test]
    fn instrument_and_classic_labels_respect_show_value() {
        let cfg = LampConfig::default();
        let coupler = LampFrame {
            text: "\u{f037d} 80%".into(),
            class: ClassField::One("quiet".into()),
            percentage: Some(80.0),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("coupler", &cfg, Some(&coupler), true, true),
            Some(("80%".into(), false))
        );
        assert_eq!(
            instrument_label("coupler", &cfg, Some(&coupler), true, false),
            None
        );

        for id in ["broker", "tender", "switchyard"] {
            let f = frame("● 2", "frost");
            assert_eq!(
                instrument_label(id, &cfg, Some(&f), true, true),
                Some(("2".into(), false))
            );
            assert_eq!(instrument_label(id, &cfg, Some(&f), true, false), None);
        }
        let pinned = frame("● 54°", "calm");
        assert_eq!(
            instrument_label("roundhouse", &cfg, Some(&pinned), true, true),
            Some(("54°".into(), false))
        );
        assert_eq!(
            instrument_label("roundhouse", &cfg, Some(&pinned), true, false),
            None
        );
        let rec = frame("\u{f044a} 3", "recording");
        assert_eq!(
            instrument_label("logbook", &cfg, Some(&rec), true, true),
            Some(("3".into(), false))
        );
        assert_eq!(
            instrument_label("logbook", &cfg, Some(&rec), true, false),
            None
        );
        let idle = frame("\u{f036c}", "quiet");
        assert_eq!(
            instrument_label("logbook", &cfg, Some(&idle), true, false),
            None
        );

        assert_eq!(
            instrument_label("waybill", &cfg, Some(&frame("● 8", "frost")), false, true),
            Some(("● 8".into(), false))
        );
        assert_eq!(
            instrument_label("waybill", &cfg, Some(&frame("● 8", "frost")), false, false),
            Some(("●".into(), false))
        );
        assert_eq!(
            instrument_label(
                "telegraph",
                &cfg,
                Some(&frame("\u{f009a} 9", "frost")),
                false,
                true
            ),
            Some(("\u{f009a} 9".into(), false))
        );
        assert_eq!(
            instrument_label(
                "telegraph",
                &cfg,
                Some(&frame("\u{f009a} 9", "frost")),
                false,
                false
            ),
            Some(("\u{f009a}".into(), false))
        );
        assert_eq!(
            instrument_label(
                "lineside",
                &cfg,
                Some(&frame("\u{f0100} 2", "quiet")),
                false,
                false
            ),
            Some(("\u{f0100}".into(), false))
        );
        assert_eq!(
            instrument_label(
                "lineside",
                &cfg,
                Some(&frame("\u{f0100} 1?", "amber")),
                false,
                false
            ),
            Some(("\u{f0100}".into(), false))
        );

        assert_eq!(
            instrument_label(
                "tannoy",
                &cfg,
                Some(&frame("Artist - Track 2", "playing")),
                true,
                false
            ),
            Some(("Artist - Track 2".into(), false))
        );
        assert_eq!(
            instrument_label(
                "timetable",
                &cfg,
                Some(&frame("\u{f009b} Event 08:25", "next")),
                false,
                false
            ),
            Some(("\u{f009b} Event 08:25".into(), false))
        );
        assert_eq!(
            instrument_label(
                "layover",
                &cfg,
                Some(&frame("\u{f0594} 4m", "armed")),
                false,
                false
            ),
            Some(("\u{f0594} 4m".into(), false))
        );
        assert_eq!(
            instrument_label(
                "tablet",
                &cfg,
                Some(&frame("\u{f0319} stale", "stale")),
                false,
                false
            ),
            Some(("\u{f0319} stale".into(), false))
        );

        assert_eq!(
            classic_label_for(
                "telegraph",
                &cfg,
                Some(&frame("\u{f009a} 9", "frost")),
                false
            ),
            ("\u{f009a}".into(), false)
        );
        assert_eq!(
            classic_label_for("coupler", &cfg, Some(&coupler), false),
            ("\u{f037d}".into(), false)
        );
    }

    #[test]
    fn instrument_widths_stay_constant_across_states() {
        let idle = frame("●", "quiet");
        let building = LampFrame {
            text: "◆".into(),
            class: ClassField::One("building".into()),
            steps: vec![0.8, 0.4, 0.2],
            ..Default::default()
        };
        assert_eq!(
            instrument_width("switchyard", Some(&idle)),
            instrument_width("switchyard", Some(&building))
        );
        assert_eq!(instrument_width("switchyard", Some(&building)), 16);

        let recording = frame("◉", "recording");
        assert_eq!(
            instrument_width("logbook", Some(&idle)),
            instrument_width("logbook", Some(&recording))
        );
        assert_eq!(instrument_width("logbook", Some(&recording)), 22);

        let lights_on = LampFrame {
            text: "▫ 85%".into(),
            class: ClassField::One("quiet".into()),
            kelvin: Some(4200),
            ..Default::default()
        };
        assert_eq!(
            instrument_width("coupler", Some(&idle)),
            instrument_width("coupler", Some(&lights_on))
        );
        assert_eq!(instrument_width("coupler", Some(&lights_on)), 22);

        let playing = frame("Artist - Track", "playing");
        assert_eq!(
            instrument_width("tannoy", Some(&idle)),
            instrument_width("tannoy", Some(&playing))
        );
        assert_eq!(instrument_width("tannoy", Some(&playing)), 0);

        assert_eq!(instrument_width("roundhouse", Some(&idle)), 22);
        assert_eq!(instrument_width("broker", Some(&idle)), 22);
        assert_eq!(instrument_width("tender", Some(&idle)), 22);
        assert_eq!(instrument_width("points", Some(&idle)), 30);
        assert_eq!(instrument_width("depot", Some(&idle)), 22);
        assert_eq!(instrument_width("tablet", Some(&idle)), 22);
        let cfg = LampConfig::default();
        assert_eq!(
            instrument_label(
                "depot",
                &cfg,
                Some(&frame("\u{2699}\u{fe0e}", "dark")),
                true,
                false
            ),
            None
        );
        assert_eq!(
            instrument_label(
                "depot",
                &cfg,
                Some(&frame("\u{2699}\u{fe0e}", "light")),
                true,
                false
            ),
            None
        );
        assert_eq!(
            instrument_label(
                "depot",
                &cfg,
                Some(&frame("\u{2699}\u{fe0e} 11s", "caution")),
                true,
                false
            ),
            Some(("11s".into(), false))
        );
        assert_eq!(
            instrument_label(
                "depot",
                &cfg,
                Some(&frame("\u{2699}\u{fe0e} err", "stop")),
                true,
                false
            ),
            Some(("err".into(), false))
        );
        assert!(compute_visual("depot", Some(&frame("\u{2699}\u{fe0e}", "light"))).depot_light);
        assert!(!compute_visual("depot", Some(&frame("\u{2699}\u{fe0e}", "dark"))).depot_light);
        assert_eq!(
            instrument_label("tablet", &cfg, Some(&frame("●", "lan-ok")), true, false),
            None
        );
        assert_eq!(
            instrument_label(
                "tablet",
                &cfg,
                Some(&frame("\u{f0319} portal", "portal")),
                true,
                false
            ),
            Some(("portal".into(), false))
        );
    }

    #[test]
    fn highlight_tone_and_sheen_rules() {
        assert_eq!(lamp_highlight_tone("waybill", None), None);
        assert_eq!(
            lamp_highlight_tone("waybill", Some(&frame("●", "calm"))),
            None
        );
        assert_eq!(
            lamp_highlight_tone("waybill", Some(&frame("▤ 1", "needs-you"))),
            Some(LampTone::Yellow)
        );
        assert_eq!(
            lamp_highlight_tone("logbook", Some(&frame("◉", "recording"))),
            Some(LampTone::Red)
        );
        assert_eq!(
            lamp_highlight_tone("tannoy", Some(&frame("Track", "playing"))),
            None
        );
        assert_eq!(
            lamp_highlight_tone("tannoy", Some(&frame("Err", "error"))),
            Some(LampTone::Red)
        );

        assert_eq!(
            lamp_sheen_mode("switchyard", Some(&frame("◆", "building"))),
            SheenMode::Active
        );
        assert_eq!(
            lamp_sheen_mode("logbook", Some(&frame("◉", "recording"))),
            SheenMode::Active
        );
        assert_eq!(
            lamp_sheen_mode("broker", Some(&frame("◈", "asking"))),
            SheenMode::Active
        );
        assert_eq!(
            lamp_sheen_mode("broker", Some(&frame("◈", "open"))),
            SheenMode::Active
        );
        assert_eq!(
            lamp_sheen_mode("waybill", Some(&frame("▤ 1", "needs-you"))),
            SheenMode::Waiting
        );
        assert_eq!(
            lamp_sheen_mode("switchyard", Some(&frame("◆", "overdue"))),
            SheenMode::Waiting
        );
        assert_eq!(
            lamp_sheen_mode("timetable", Some(&frame("19:16 Standup", "soon"))),
            SheenMode::Waiting
        );
        assert_eq!(
            lamp_sheen_mode("tannoy", Some(&frame("Track", "playing"))),
            SheenMode::None
        );
        assert!(lamp_needs_pulse("waybill", &frame("▤ 1", "needs-you")));
        assert!(lamp_needs_pulse("tannoy", &frame("Track", "playing")));
        assert!(!lamp_needs_pulse("switchyard", &frame("◆", "idle")));
    }

    #[test]
    fn logbook_says_who_has_the_mic_and_when_it_does_not_know() {
        let cfg = LampConfig::default();
        let label = |text: &str, class: &str, show: bool| {
            instrument_label("logbook", &cfg, Some(&frame(text, class)), true, show).map(|l| l.0)
        };
        assert_eq!(
            label("\u{f036c} chrome", "mic", true),
            Some("chrome".into())
        );
        assert_eq!(
            label("\u{f051f} 2/3", "transcribing", true),
            Some("2/3".into())
        );
        assert_eq!(label("\u{f051f} 2/3", "transcribing", false), None);
        assert_eq!(label("\u{f036c} ?", "unknown", false), Some("?".into()));
        assert_eq!(label("\u{f036c}", "off", true), None);
        assert_eq!(logbook_note(None), LogbookNote::Unknown);
        assert_eq!(
            logbook_note(Some(&frame("\u{f036c} \u{2026}", "offline"))),
            LogbookNote::Unknown
        );
        assert_eq!(
            logbook_note(Some(&frame("\u{f051f} queued", "transcribing"))),
            LogbookNote::Busy
        );
    }

    #[test]
    fn logbook_recording_shows_elapsed_even_without_show_value() {
        let cfg = LampConfig::default();
        let rec = LampFrame {
            text: "◉ 00:14:22".into(),
            class: ClassField::One("recording meeting".into()),
            elapsed: Some(862),
            ..Default::default()
        };
        assert_eq!(
            instrument_label("logbook", &cfg, Some(&rec), true, false),
            Some(("14:22".into(), false))
        );
    }

    #[test]
    fn coupler_drives_instrument_metrics_and_tones() {
        let cfg = LampConfig {
            max_length: Some(24),
            ..Default::default()
        };
        let mk = |text: &str, cls: &str| LampFrame {
            text: text.into(),
            class: ClassField::One(cls.into()),
            tooltip: "Drive".into(),
            ..Default::default()
        };
        let mounted = mk("\u{f02ca}", "mounted");
        let multi = mk("\u{f02ca} 2", "mounted");
        let flushing = mk("\u{f02ca} 38.4 MB/s", "flushing");
        let locked = mk("\u{f02ca} 1", "locked");
        let blocked = mk("\u{f02ca} 1", "blocked");

        assert_eq!(instrument_width("coupler-drives", Some(&mounted)), 22);
        assert_eq!(
            instrument_label("coupler-drives", &cfg, Some(&mounted), true, false),
            None
        );
        assert_eq!(
            instrument_label("coupler-drives", &cfg, Some(&multi), true, false),
            Some(("2".into(), false))
        );
        assert_eq!(
            instrument_label("coupler-drives", &cfg, Some(&flushing), true, false),
            Some(("38.4 MB/s".into(), false))
        );
        assert_eq!(
            instrument_label("coupler-drives", &cfg, Some(&blocked), true, false),
            Some(("1".into(), false))
        );
        assert_eq!(lamp_highlight_tone("coupler-drives", Some(&mounted)), None);
        assert_eq!(
            lamp_sheen_mode("coupler-drives", Some(&mounted)),
            SheenMode::None
        );
        assert_eq!(
            lamp_sheen_mode("coupler-drives", Some(&flushing)),
            SheenMode::Active
        );
        assert_eq!(
            lamp_sheen_mode("coupler-drives", Some(&locked)),
            SheenMode::Waiting
        );
        assert_eq!(
            lamp_highlight_tone("coupler-drives", Some(&blocked)),
            Some(LampTone::Red)
        );
    }

    #[test]
    fn freight_instrument_width_labels_and_sheen() {
        let cfg = LampConfig {
            exec: "freight bar".into(),
            ..Default::default()
        };
        let idle = LampFrame {
            text: String::new(),
            class: ClassField::Many(vec!["quiet".into(), "idle".into()]),
            ..Default::default()
        };
        let xfer = LampFrame {
            text: "64%".into(),
            class: ClassField::Many(vec!["busy".into(), "transfer".into()]),
            percentage: Some(64.0),
            ..Default::default()
        };
        let conflict = LampFrame {
            text: "!".into(),
            class: ClassField::Many(vec!["busy".into(), "conflict".into()]),
            ..Default::default()
        };
        assert_eq!(instrument_width("freight", Some(&idle)), 22);
        assert_eq!(
            instrument_label("freight", &cfg, Some(&idle), true, false),
            None
        );
        assert_eq!(
            instrument_label("freight", &cfg, Some(&xfer), true, false),
            Some(("64%".into(), false))
        );
        assert_eq!(
            instrument_label("freight", &cfg, Some(&conflict), true, false),
            Some(("!".into(), false))
        );
        assert_eq!(lamp_sheen_mode("freight", Some(&idle)), SheenMode::None);
        assert_eq!(lamp_sheen_mode("freight", Some(&xfer)), SheenMode::None);
        assert_eq!(
            lamp_highlight_tone("freight", Some(&conflict)),
            Some(LampTone::Red)
        );
        assert_eq!(
            lamp_sheen_mode("freight", Some(&conflict)),
            SheenMode::Active
        );
    }

    #[test]
    fn tender_tanks_are_tenders_own_or_empty() {
        let tank = |fill: f64, status: Option<&str>| Tank {
            label: "SU".into(),
            fill,
            status: status.map(Into::into),
        };
        assert_eq!(tank_paint(&tank(0.87, Some("out"))), TankPaint::Out);
        assert_eq!(tank_paint(&tank(0.10, Some("ok"))), TankPaint::Ok);
        assert_eq!(tank_paint(&tank(0.10, None)), TankPaint::Low);
        let error = LampFrame {
            text: "!".into(),
            locked: true,
            ..Default::default()
        };
        let v = compute_visual("tender", Some(&error));
        assert!(v.tanks.is_empty() && v.tender_locked);
        assert!(compute_visual("tender", None).tanks.is_empty());
    }
}
