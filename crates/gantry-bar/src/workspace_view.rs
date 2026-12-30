//! Custom `GskView` workspace widget supporting all 6 visual modes:
//! `tape`, `rail`, `shapes`, `blueprint`, `heat`, and `text`.
//!
//! Caches static workspace slots into a vector `gsk::RenderNode` keyed by
//! layout revision, palette, and style so 60-240 Hz focus-slide frames draw
//! only a native GSK rounded pill + one cached node (zero Cairo, zero font work,
//! exact HiDPI & font hinting fidelity).

use crate::anim::AnimClock;
use crate::gsk_view::GskView;
use gantry_core::config::WorkspaceStyle;
use gantry_core::theme::{PaletteRgba, Rgba};
use gantry_core::workspace::{
    AppShape, ClientInfo, TapeColumnGeom, WorkspaceInfo, WorkspaceSnapshot, compute_tape_geometry,
    window_class_shape, workspace_ignored,
};
use gtk::{cairo, gdk, glib, graphene, gsk, prelude::*};
use std::cell::RefCell;
use std::f64::consts::PI;
use std::rc::Rc;

/// Extra live cross-lamp overlay pips drawn inside workspaces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceOverlays {
    /// By id or name, as Points keeps them.
    pub muted_workspaces: Vec<String>,
    /// `None` = off, `Some(true)` = recording/dictating (red), `Some(false)` = app mic (frost).
    pub mic_recording: Option<bool>,
}

impl WorkspaceOverlays {
    fn mutes(&self, slot: &CachedSlot) -> bool {
        self.muted_workspaces
            .iter()
            .any(|m| *m == slot.name || m.parse() == Ok(slot.ws_id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TapeSlotRect {
    cw: f64,
    in_viewport: bool,
    shape: AppShape,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BlueprintRect {
    rx: f64,
    ry: f64,
    rw: f64,
    rh: f64,
    floating: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum SlotModeData {
    Tape {
        cols: Vec<TapeSlotRect>,
        dots: usize,
    },
    Rail {
        has_track: bool,
        dot_count: usize,
    },
    Shapes {
        shapes: Vec<AppShape>,
        dots: usize,
    },
    Blueprint {
        rects: Vec<BlueprintRect>,
        empty: bool,
    },
    Heat,
    Text,
}

#[derive(Debug, Clone, PartialEq)]
struct CachedSlot {
    x: f64,
    w: f64,
    ws_id: i64,
    name: String,
    active: bool,
    urgent: bool,
    separator_before: bool,
    label: String,
    heat_q: u16,
    mode: SlotModeData,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct CachedWsLayout {
    slots: Vec<CachedSlot>,
    total_width: i32,
    active_target: Option<(f64, f64)>,
}

struct CachedStaticWs {
    w: i32,
    h: i32,
    layout_rev: u64,
    palette: PaletteRgba,
    style: WorkspaceStyle,
    show_icons: bool,
    node: gsk::RenderNode,
}

struct WsViewState {
    mon_name: String,
    style: WorkspaceStyle,
    ignore: Vec<String>,
    palette: PaletteRgba,
    font: String,
    show_window_icons: bool,
    layout: CachedWsLayout,
    layout_rev: u64,
    overlays: WorkspaceOverlays,
    static_cache: RefCell<Option<CachedStaticWs>>,
    on_focus: Rc<dyn Fn(i64)>,
    tape_scratch: Vec<TapeColumnGeom>,
}

#[derive(Clone)]
pub struct WorkspaceView {
    area: GskView,
    state: Rc<RefCell<WsViewState>>,
    anim: AnimClock,
}

impl WorkspaceView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mon_name: String,
        style: WorkspaceStyle,
        ignore: Vec<String>,
        palette: PaletteRgba,
        font: String,
        show_window_icons: bool,
        bar_height: i32,
        snapshot: &WorkspaceSnapshot,
        overlays: WorkspaceOverlays,
        anim: AnimClock,
        on_focus: Rc<dyn Fn(i64)>,
    ) -> Self {
        let area = GskView::new_static();
        area.set_content_height((bar_height - 6).clamp(24, 34));
        area.set_valign(gtk::Align::Center);
        area.add_css_class("gantry-ws-canvas");

        let mut tape_scratch = Vec::new();
        let layout = build_layout(snapshot, &mon_name, &ignore, style, &mut tape_scratch);
        let initial_w = layout.total_width;
        let active_target = layout.active_target;

        let state = Rc::new(RefCell::new(WsViewState {
            mon_name,
            style,
            ignore,
            palette,
            font,
            show_window_icons,
            layout,
            layout_rev: 1,
            overlays,
            static_cache: RefCell::new(None),
            on_focus,
            tape_scratch,
        }));

        let view = Self { area, state, anim };
        view.anim.register_ws_target(&view.area);
        view.area.set_content_width(initial_w);
        if let Some((tx, tw)) = active_target {
            view.anim.set_ws_focus(tx, tw);
        }

        let st_draw = Rc::clone(&view.state);
        let anim_draw = view.anim.clone();
        view.area.set_snapshot_func(move |_, snap, w, h| {
            snapshot_workspaces(snap, w, h, &st_draw, &anim_draw);
        });

        let click = gtk::GestureClick::new();
        let st_click = Rc::clone(&view.state);
        click.connect_pressed(move |_, _, x, _| {
            let (ws_id, cb) = {
                let st = st_click.borrow();
                let id = st
                    .layout
                    .slots
                    .iter()
                    .find(|s| x >= s.x && x <= s.x + s.w)
                    .map(|s| s.ws_id);
                (id, Rc::clone(&st.on_focus))
            };
            if let Some(id) = ws_id {
                cb(id);
            }
        });
        view.area.add_controller(click);

        // One workspace per notch, however finely the wheel or touchpad reports it.
        let scroll = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        let st_scroll = Rc::clone(&view.state);
        scroll.connect_scroll(move |_, _, dy| {
            if dy == 0.0 {
                return glib::Propagation::Proceed;
            }
            let (target, cb) = {
                let st = st_scroll.borrow();
                let slots = &st.layout.slots;
                let id = if slots.len() < 2 {
                    None
                } else {
                    let cur = slots.iter().position(|s| s.active).unwrap_or(0);
                    let next = if dy > 0.0 {
                        (cur + 1) % slots.len()
                    } else if cur == 0 {
                        slots.len() - 1
                    } else {
                        cur - 1
                    };
                    Some(slots[next].ws_id)
                };
                (id, Rc::clone(&st.on_focus))
            };
            if let Some(id) = target {
                cb(id);
            }
            glib::Propagation::Stop
        });
        view.area.add_controller(scroll);

        view
    }

    pub fn widget(&self) -> gtk::Widget {
        self.area.clone().upcast()
    }

    pub fn update_snapshot(&self, snapshot: &WorkspaceSnapshot) {
        let (changed, next_w, active_target) = {
            let mut st = self.state.borrow_mut();
            let st_ref = &mut *st;
            let next = build_layout(
                snapshot,
                &st_ref.mon_name,
                &st_ref.ignore,
                st_ref.style,
                &mut st_ref.tape_scratch,
            );
            if next == st_ref.layout {
                return;
            }
            let nw = next.total_width;
            let at = next.active_target;
            st_ref.layout = next;
            st_ref.layout_rev = st_ref.layout_rev.wrapping_add(1);
            (true, nw, at)
        };
        if changed {
            if self.area.content_width() != next_w {
                self.area.set_content_width(next_w);
            }
            if let Some((tx, tw)) = active_target {
                self.anim.set_ws_focus(tx, tw);
            }
            self.area.queue_draw();
        }
    }

    pub fn set_palette(&self, palette: PaletteRgba) {
        let changed = {
            let mut st = self.state.borrow_mut();
            if st.palette == palette {
                false
            } else {
                st.palette = palette;
                true
            }
        };
        if changed {
            self.area.queue_draw();
        }
    }

    pub fn set_style(&self, style: WorkspaceStyle, snapshot: &WorkspaceSnapshot) {
        let (changed, next_w, active_target) = {
            let mut st = self.state.borrow_mut();
            let st_ref = &mut *st;
            if st_ref.style == style {
                return;
            }
            st_ref.style = style;
            let next = build_layout(
                snapshot,
                &st_ref.mon_name,
                &st_ref.ignore,
                st_ref.style,
                &mut st_ref.tape_scratch,
            );
            let nw = next.total_width;
            let at = next.active_target;
            st_ref.layout = next;
            st_ref.layout_rev = st_ref.layout_rev.wrapping_add(1);
            (true, nw, at)
        };
        if changed {
            if self.area.content_width() != next_w {
                self.area.set_content_width(next_w);
            }
            if let Some((tx, tw)) = active_target {
                self.anim.set_ws_focus(tx, tw);
            }
            self.area.queue_draw();
        }
    }

    pub fn update_overlays(&self, overlays: &WorkspaceOverlays) {
        let redraw = {
            let mut st = self.state.borrow_mut();
            if st.overlays == *overlays {
                false
            } else {
                let mut visible_changed = false;
                if st.overlays.mic_recording != overlays.mic_recording
                    && st.layout.slots.iter().any(|s| s.active)
                {
                    visible_changed = true;
                }
                if !visible_changed {
                    for s in &st.layout.slots {
                        if st.overlays.mutes(s) != overlays.mutes(s) {
                            visible_changed = true;
                            break;
                        }
                    }
                }
                st.overlays = overlays.clone();
                if visible_changed {
                    st.layout_rev = st.layout_rev.wrapping_add(1);
                }
                visible_changed
            }
        };
        if redraw {
            self.area.queue_draw();
        }
    }
}

fn monitor_bounds(snap: &WorkspaceSnapshot, mon_name: &str) -> (f64, f64, f64, f64) {
    snap.monitors
        .iter()
        .find(|m| m.name == mon_name)
        .map_or((0.0, 0.0, 2560.0, 1440.0), |m| {
            (m.x, m.y, m.width, m.height)
        })
}

fn build_layout(
    snap: &WorkspaceSnapshot,
    mon_name: &str,
    ignore: &[String],
    style: WorkspaceStyle,
    tape_scratch: &mut Vec<TapeColumnGeom>,
) -> CachedWsLayout {
    let mut visible: Vec<&WorkspaceInfo> = snap
        .workspaces
        .iter()
        .filter(|w| !workspace_ignored(&w.name, ignore))
        .filter(|w| w.monitor == mon_name || snap.monitors.len() <= 1 || w.monitor.is_empty())
        .collect();
    if visible.is_empty() {
        return CachedWsLayout {
            slots: Vec::new(),
            total_width: 28,
            active_target: None,
        };
    }
    visible.sort_by_key(|w| w.id);

    // Single O(C) pass bucketing clients into visible workspace slot indices.
    let mut buckets: Vec<Vec<&ClientInfo>> = vec![Vec::new(); visible.len()];
    for c in &snap.clients {
        if let Ok(idx) = visible.binary_search_by_key(&c.workspace_id, |w| w.id) {
            buckets[idx].push(c);
        }
    }

    let (mon_x, mon_y, mon_w, mon_h) = monitor_bounds(snap, mon_name);
    let mw = mon_w.max(1.0);
    let mh = mon_h.max(1.0);

    let mut slots = Vec::with_capacity(visible.len());
    let mut x = 4.0;
    let mut active_target = None;

    for (idx, ws) in visible.iter().enumerate() {
        let sep_before = ws.id == 10 && idx > 0;
        if sep_before {
            x += 9.0;
        }
        let clients = &buckets[idx];
        let count = clients.len().max(ws.windows);
        let num_w = if ws.id >= 10 { 26.0 } else { 18.0 };

        let (sw, mode, label) = match style {
            WorkspaceStyle::Tape => {
                compute_tape_geometry(clients.iter().copied(), ws.id, mon_x, mon_w, tape_scratch);
                let cols: Vec<TapeSlotRect> = tape_scratch
                    .iter()
                    .take(4)
                    .map(|c| TapeSlotRect {
                        cw: (c.width_ratio * 28.0).clamp(10.0, 30.0),
                        in_viewport: c.in_viewport,
                        shape: c.shape,
                    })
                    .collect();
                let tape_w = if cols.is_empty() {
                    (count.min(4) as f64) * 11.0
                } else {
                    cols.iter().map(|c| c.cw).sum::<f64>()
                        + (cols.len().saturating_sub(1) as f64) * 2.5
                };
                let w = (num_w + 8.0 + tape_w).clamp(num_w + 8.0, 148.0);
                (
                    w,
                    SlotModeData::Tape {
                        cols,
                        dots: ws.windows.min(4),
                    },
                    ws.id.to_string(),
                )
            }
            WorkspaceStyle::Rail => {
                let w = (num_w + 4.0 + (count.min(5) as f64) * 6.5).clamp(26.0, 62.0);
                (
                    w,
                    SlotModeData::Rail {
                        has_track: ws.windows > 0 || !clients.is_empty(),
                        dot_count: count.min(5),
                    },
                    String::new(),
                )
            }
            WorkspaceStyle::Shapes => {
                let w = (num_w + 6.0 + (count.min(5) as f64) * 12.0).clamp(26.0, 92.0);
                let shapes: Vec<AppShape> = clients
                    .iter()
                    .take(5)
                    .map(|c| window_class_shape(&c.class))
                    .collect();
                (
                    w,
                    SlotModeData::Shapes {
                        shapes,
                        dots: ws.windows.min(5),
                    },
                    ws.id.to_string(),
                )
            }
            WorkspaceStyle::Blueprint => {
                let w = if count == 0 { num_w + 8.0 } else { 50.0 };
                let rects: Vec<BlueprintRect> = clients
                    .iter()
                    .take(6)
                    .map(|c| {
                        let rx = ((c.x - mon_x) / mw).clamp(0.0, 0.86);
                        let ry = ((c.y - mon_y) / mh).clamp(0.0, 0.78);
                        let rw = (c.width / mw).clamp(0.08, (1.0 - rx).max(0.08));
                        let rh = (c.height / mh).clamp(0.16, (1.0 - ry).max(0.16));
                        BlueprintRect {
                            rx,
                            ry,
                            rw,
                            rh,
                            floating: c.floating,
                        }
                    })
                    .collect();
                (
                    w,
                    SlotModeData::Blueprint {
                        empty: clients.is_empty() && ws.windows == 0,
                        rects,
                    },
                    ws.id.to_string(),
                )
            }
            WorkspaceStyle::Heat => {
                let w = if ws.id >= 10 { 28.0 } else { 24.0 };
                (w, SlotModeData::Heat, ws.id.to_string())
            }
            WorkspaceStyle::Text => {
                let w = if count > 0 { num_w + 18.0 } else { num_w + 8.0 };
                let lbl = if ws.windows > 0 {
                    format!("{}·{}", ws.id, ws.windows)
                } else {
                    ws.id.to_string()
                };
                (w, SlotModeData::Text, lbl)
            }
        };

        let heat_q = if style == WorkspaceStyle::Heat {
            let hv = snap
                .heat
                .get(&ws.id)
                .copied()
                .unwrap_or(0.0)
                .clamp(0.0, 1.0);
            (hv * 1000.0).round() as u16
        } else {
            0
        };

        if ws.active {
            active_target = Some((x, sw));
        }
        slots.push(CachedSlot {
            x,
            w: sw,
            ws_id: ws.id,
            name: ws.name.clone(),
            active: ws.active,
            urgent: ws.urgent,
            separator_before: sep_before,
            label,
            heat_q,
            mode,
        });
        x += sw;
        if idx + 1 < visible.len() {
            x += 3.0;
        }
    }

    CachedWsLayout {
        slots,
        total_width: (x + 4.0).ceil() as i32,
        active_target,
    }
}

fn snapshot_workspaces(
    snap: &gtk::Snapshot,
    width: f32,
    height: f32,
    state_rc: &Rc<RefCell<WsViewState>>,
    anim: &AnimClock,
) {
    let st = state_rc.borrow();
    if st.layout.slots.is_empty() || width <= 1.0 || height <= 1.0 {
        return;
    }
    let pal = &st.palette;
    let (fx, fw, f_init) = anim.ws_focus();
    if st.layout.active_target.is_some() && f_init && fw > 1.0 {
        let fx32 = fx as f32;
        let fw32 = fw as f32;
        let fh32 = (height - 4.0).max(1.0);
        let fill_rr = gsk::RoundedRect::new(
            graphene::Rect::new(fx32, 2.0, fw32, fh32),
            graphene::Size::new(7.0, 7.0),
            graphene::Size::new(7.0, 7.0),
            graphene::Size::new(7.0, 7.0),
            graphene::Size::new(7.0, 7.0),
        );
        // Clip focus pill to widget bounds and expand border outward by half stroke width
        // (0.6 px) so the 1.2 px outline straddles the fill edge identically to Cairo.
        snap.push_clip(&graphene::Rect::new(0.0, 0.0, width, height));
        snap.push_rounded_clip(&fill_rr);
        snap.append_color(
            &gdk::RGBA::new(
                pal.hover_bg.0 as f32,
                pal.hover_bg.1 as f32,
                pal.hover_bg.2 as f32,
                (pal.hover_bg.3 * 0.92) as f32,
            ),
            &graphene::Rect::new(fx32, 2.0, fw32, fh32),
        );
        snap.pop();
        let border_rr = gsk::RoundedRect::new(
            graphene::Rect::new(fx32 - 0.6, 1.4, fw32 + 1.2, fh32 + 1.2),
            graphene::Size::new(7.6, 7.6),
            graphene::Size::new(7.6, 7.6),
            graphene::Size::new(7.6, 7.6),
            graphene::Size::new(7.6, 7.6),
        );
        let border_col = gdk::RGBA::new(
            pal.frost.0 as f32,
            pal.frost.1 as f32,
            pal.frost.2 as f32,
            (pal.frost.3 * 0.55) as f32,
        );
        snap.append_border(&border_rr, &[1.2; 4], &[border_col; 4]);
        snap.pop();
    }

    let w_i = width.round().max(1.0) as i32;
    let h_i = height.round().max(1.0) as i32;
    let mut cache = st.static_cache.borrow_mut();
    let hit = cache.as_ref().is_some_and(|c| {
        c.w == w_i
            && c.h == h_i
            && c.layout_rev == st.layout_rev
            && c.palette == st.palette
            && c.style == st.style
            && c.show_icons == st.show_window_icons
    });
    if !hit {
        match render_static_ws_node(w_i, h_i, &st) {
            Some(node) => {
                *cache = Some(CachedStaticWs {
                    w: w_i,
                    h: h_i,
                    layout_rev: st.layout_rev,
                    palette: st.palette,
                    style: st.style,
                    show_icons: st.show_window_icons,
                    node,
                });
            }
            None => *cache = None,
        }
    }
    if let Some(c) = cache.as_ref() {
        snap.append_node(&c.node);
    }
}

fn render_static_ws_node(w_i: i32, h_i: i32, st: &WsViewState) -> Option<gsk::RenderNode> {
    let sub = gtk::Snapshot::new();
    let cr = sub.append_cairo(&graphene::Rect::new(0.0, 0.0, w_i as f32, h_i as f32));
    draw_static_workspaces(&cr, h_i as f64, st);
    drop(cr);
    sub.to_node()
}

fn draw_static_workspaces(cr: &cairo::Context, height: f64, st: &WsViewState) {
    let slots = &st.layout.slots;
    if slots.is_empty() {
        return;
    }
    let pal = &st.palette;
    let show_icons = st.show_window_icons;
    let style = st.style;

    let font_size = if style == WorkspaceStyle::Heat {
        12.0
    } else {
        13.0
    };
    cr.select_font_face(&st.font, cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(font_size);
    let baseline_y = match cr.text_extents("0") {
        Ok(ext) => height * 0.5 - (ext.y_bearing() + ext.height() * 0.5),
        Err(_) => height * 0.5 + font_size * 0.35,
    };

    for s in slots {
        if s.separator_before {
            let sx = s.x - 5.5;
            set_rgba(cr, pal.dim, 0.55);
            cr.set_line_width(1.0);
            cr.set_dash(&[2.0, 2.0], 0.0);
            cr.move_to(sx, 5.0);
            cr.line_to(sx, height - 5.0);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        }
    }

    if style == WorkspaceStyle::Rail && slots.len() >= 2 {
        let mid_y = height * 0.52;
        let x0 = slots[0].x + 8.0;
        let last = &slots[slots.len() - 1];
        let x1 = last.x + last.w - 8.0;
        set_rgba(cr, pal.dim, 0.45);
        cr.set_line_width(1.5);
        cr.move_to(x0, mid_y);
        cr.line_to(x1, mid_y);
        let _ = cr.stroke();
    }

    for s in slots {
        let _ = cr.save();
        cr.rectangle(s.x, 0.0, s.w, height);
        cr.clip();

        if s.urgent {
            rounded_rect(cr, s.x, 2.0, s.w, height - 4.0, 7.0);
            set_rgba(cr, pal.red, 0.85);
            let _ = cr.fill();
        }

        match &s.mode {
            SlotModeData::Tape { cols, dots } => {
                draw_ws_num(cr, s.x + 5.0, baseline_y, s, pal);
                let mut cx = s.x + (if s.ws_id >= 10 { 26.0 } else { 18.0 });
                let col_h = (height * 0.52).clamp(13.0, 17.0);
                let col_y = (height - col_h) * 0.5;
                if cols.is_empty() {
                    for _ in 0..*dots {
                        rounded_rect(cr, cx, col_y + 2.0, 7.0, (col_h - 4.0).max(8.0), 2.5);
                        cx += 9.5;
                    }
                    if *dots > 0 {
                        set_rgba(cr, if s.active { pal.frost } else { pal.dim }, 0.7);
                        let _ = cr.fill();
                    }
                } else {
                    for col in cols {
                        rounded_rect(cr, cx, col_y, col.cw, col_h, 3.0);
                        if col.in_viewport && s.active {
                            set_rgba(cr, pal.frost, 0.36);
                            let _ = cr.fill_preserve();
                            set_rgba(cr, pal.frost, 0.95);
                            cr.set_line_width(1.1);
                            let _ = cr.stroke();
                        } else if col.in_viewport {
                            set_rgba(cr, pal.fg, 0.25);
                            let _ = cr.fill_preserve();
                            set_rgba(cr, pal.dim, 0.7);
                            cr.set_line_width(0.8);
                            let _ = cr.stroke();
                        } else {
                            set_rgba(cr, pal.dim, 0.22);
                            let _ = cr.fill();
                        }
                        if show_icons && col.cw >= 14.0 {
                            let icon_color = if col.in_viewport && s.active {
                                pal.bright
                            } else if col.in_viewport {
                                pal.fg
                            } else {
                                pal.dim
                            };
                            draw_app_shape(
                                cr,
                                col.shape,
                                cx + col.cw * 0.5,
                                height * 0.5,
                                3.4,
                                icon_color,
                            );
                        }
                        cx += col.cw + 2.5;
                    }
                }
            }
            SlotModeData::Rail {
                has_track,
                dot_count,
            } => {
                let mid_y = height * 0.52;
                if s.ws_id == 10 {
                    set_rgba(cr, pal.yellow, 0.8);
                    cr.set_line_width(1.2);
                    cr.move_to(s.x + 2.0, mid_y);
                    cr.line_to(s.x + s.w * 0.4, mid_y - 6.0);
                    cr.line_to(s.x + s.w - 2.0, mid_y - 6.0);
                    let _ = cr.stroke();
                } else if *has_track {
                    set_rgba(cr, if s.active { pal.frost } else { pal.dim }, 0.75);
                    cr.set_line_width(1.3);
                    cr.move_to(s.x + 3.0, mid_y);
                    cr.line_to(s.x + 7.0, mid_y - 6.0);
                    cr.line_to(s.x + s.w - 7.0, mid_y - 6.0);
                    cr.line_to(s.x + s.w - 3.0, mid_y);
                    let _ = cr.stroke();
                }
                let node_r = if s.active { 3.5 } else { 2.5 };
                cr.arc(s.x + 9.0, mid_y, node_r, 0.0, 2.0 * PI);
                set_rgba(
                    cr,
                    if s.urgent {
                        pal.well_bg
                    } else if s.active {
                        pal.frost
                    } else {
                        pal.dim
                    },
                    1.0,
                );
                let _ = cr.fill();
                for i in 0..*dot_count {
                    cr.new_sub_path();
                    cr.arc(s.x + 17.0 + i as f64 * 6.0, mid_y - 6.0, 2.0, 0.0, 2.0 * PI);
                }
                if *dot_count > 0 {
                    set_rgba(cr, if s.active { pal.bright } else { pal.fg }, 0.9);
                    let _ = cr.fill();
                }
            }
            SlotModeData::Shapes { shapes, dots } => {
                draw_ws_num(cr, s.x + 5.0, baseline_y, s, pal);
                let mut cx = s.x + (if s.ws_id >= 10 { 26.0 } else { 19.0 });
                let cy = height * 0.5;
                let color = if s.urgent {
                    pal.well_bg
                } else if s.active {
                    pal.frost
                } else {
                    pal.fg
                };
                if shapes.is_empty() {
                    for _ in 0..*dots {
                        draw_app_shape(cr, AppShape::Other, cx, cy, 3.6, color);
                        cx += 10.5;
                    }
                } else {
                    for &shape in shapes {
                        let sc = if shape == AppShape::Agent && s.ws_id == 10 {
                            pal.yellow
                        } else {
                            color
                        };
                        draw_app_shape(cr, shape, cx, cy, 3.9, sc);
                        cx += 10.5;
                    }
                }
            }
            SlotModeData::Blueprint { rects, empty } => {
                if *empty {
                    draw_ws_num(cr, s.x + 7.0, baseline_y, s, pal);
                } else {
                    let fx = s.x + 4.0;
                    let fy = 4.0;
                    let fw = (s.w - 8.0).max(20.0);
                    let fh = (height - 8.0).max(12.0);
                    rounded_rect(cr, fx, fy, fw, fh, 2.5);
                    set_rgba(cr, pal.well_bg, 0.72);
                    let _ = cr.fill_preserve();
                    set_rgba(cr, if s.active { pal.frost } else { pal.dim }, 0.6);
                    cr.set_line_width(0.9);
                    let _ = cr.stroke();
                    for r in rects {
                        let bx = fx + 1.5 + r.rx * (fw - 3.0);
                        let by = fy + 1.5 + r.ry * (fh - 3.0);
                        let bw = (r.rw * (fw - 3.0) - 1.2).max(2.5);
                        let bh = (r.rh * (fh - 3.0)).max(3.0);
                        cr.rectangle(bx + 0.6, by, bw, bh);
                        set_rgba(
                            cr,
                            if r.floating {
                                pal.yellow
                            } else if s.active {
                                pal.frost
                            } else {
                                pal.fg
                            },
                            if s.active { 0.82 } else { 0.48 },
                        );
                        let _ = cr.fill();
                    }
                }
            }
            SlotModeData::Heat => {
                let ratio = (s.heat_q as f64 / 1000.0).clamp(0.1, 1.0);
                let bar_h = (height - 9.0) * ratio;
                let color = if s.urgent {
                    pal.well_bg
                } else if ratio > 0.72 {
                    pal.orange
                } else if s.active {
                    pal.frost
                } else {
                    pal.green
                };
                rounded_rect(cr, s.x + 4.0, height - 4.5 - bar_h, s.w - 8.0, bar_h, 2.5);
                set_rgba(cr, color, if s.active { 0.92 } else { 0.68 });
                let _ = cr.fill();
                let nx = if s.ws_id >= 10 { s.x + 4.5 } else { s.x + 8.0 };
                let color_num = if s.urgent || ratio > 0.72 {
                    pal.well_bg
                } else if s.active {
                    pal.bright
                } else {
                    pal.fg
                };
                set_rgba(cr, color_num, 1.0);
                cr.move_to(nx, baseline_y);
                let _ = cr.show_text(&s.label);
            }
            SlotModeData::Text => {
                set_rgba(
                    cr,
                    if s.urgent {
                        pal.well_bg
                    } else if s.active {
                        pal.bright
                    } else {
                        pal.fg
                    },
                    1.0,
                );
                cr.move_to(s.x + 6.0, baseline_y);
                let _ = cr.show_text(&s.label);
            }
        }

        if st.overlays.mutes(s) {
            cr.arc(s.x + s.w - 4.0, 5.0, 2.2, 0.0, 2.0 * PI);
            set_rgba(cr, pal.yellow, 1.0);
            let _ = cr.fill();
        }
        if s.active
            && let Some(rec) = st.overlays.mic_recording
        {
            cr.arc(s.x + s.w - 4.0, height - 5.0, 2.2, 0.0, 2.0 * PI);
            set_rgba(cr, if rec { pal.red } else { pal.frost }, 1.0);
            let _ = cr.fill();
        }

        let _ = cr.restore();
    }
}

fn draw_ws_num(cr: &cairo::Context, x: f64, baseline_y: f64, s: &CachedSlot, pal: &PaletteRgba) {
    let color = if s.urgent {
        pal.well_bg
    } else if s.active {
        pal.bright
    } else {
        pal.dim
    };
    set_rgba(cr, color, if s.active || s.urgent { 1.0 } else { 0.85 });
    cr.move_to(x, baseline_y);
    let _ = cr.show_text(&s.label);
}

fn draw_app_shape(cr: &cairo::Context, shape: AppShape, cx: f64, cy: f64, r: f64, color: Rgba) {
    set_rgba(cr, color, 0.95);
    match shape {
        AppShape::Browser => {
            cr.arc(cx, cy, r, 0.0, 2.0 * PI);
            let _ = cr.fill();
        }
        AppShape::Code => {
            cr.move_to(cx, cy - r);
            cr.line_to(cx + r, cy);
            cr.line_to(cx, cy + r);
            cr.line_to(cx - r, cy);
            cr.close_path();
            let _ = cr.fill();
        }
        AppShape::Term => {
            rounded_rect(cr, cx - r * 0.88, cy - r * 0.88, r * 1.76, r * 1.76, 1.0);
            let _ = cr.fill();
        }
        AppShape::Comms => {
            cr.move_to(cx, cy - r);
            cr.line_to(cx + r, cy + r * 0.85);
            cr.line_to(cx - r, cy + r * 0.85);
            cr.close_path();
            let _ = cr.fill();
        }
        AppShape::Game => {
            for i in 0..6 {
                let a = (i as f64) * PI / 3.0 - PI / 6.0;
                let px = cx + a.cos() * r;
                let py = cy + a.sin() * r;
                if i == 0 {
                    cr.move_to(px, py);
                } else {
                    cr.line_to(px, py);
                }
            }
            cr.close_path();
            let _ = cr.fill();
        }
        AppShape::Agent => {
            let ri = r * 0.42;
            for i in 0..8 {
                let a = (i as f64) * PI / 4.0 - PI / 2.0;
                let rr = if i % 2 == 0 { r * 1.15 } else { ri };
                let px = cx + a.cos() * rr;
                let py = cy + a.sin() * rr;
                if i == 0 {
                    cr.move_to(px, py);
                } else {
                    cr.line_to(px, py);
                }
            }
            cr.close_path();
            let _ = cr.fill();
        }
        AppShape::Other => {
            rounded_rect(cr, cx - r * 0.9, cy - r * 0.65, r * 1.8, r * 1.3, 2.0);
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
