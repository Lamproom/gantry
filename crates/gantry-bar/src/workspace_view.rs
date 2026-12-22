//! Custom Cairo `DrawingArea` workspace widget supporting all 6 visual modes:
//! `tape`, `rail`, `shapes`, `blueprint`, `heat`, and `text`.

use crate::anim::AnimClock;
use gantry_core::config::WorkspaceStyle;
use gantry_core::theme::Palette;
use gantry_core::workspace::{
    AppShape, ClientInfo, WorkspaceInfo, WorkspaceSnapshot, compute_tape_columns,
    window_class_shape, workspace_ignored,
};
use gtk::cairo;
use gtk::glib;
use gtk::prelude::*;
use std::cell::RefCell;
use std::f64::consts::PI;
use std::rc::Rc;

/// Extra live cross-lamp overlay pips drawn inside workspaces.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceOverlays {
    pub muted_workspaces: Vec<i64>,
    /// `None` = off, `Some(true)` = recording/dictating (red), `Some(false)` = app mic (frost).
    pub mic_recording: Option<bool>,
}

struct WsViewState {
    mon_name: String,
    style: WorkspaceStyle,
    ignore: Vec<String>,
    palette: Palette,
    font: String,
    show_window_icons: bool,
    bar_height: i32,
    snapshot: WorkspaceSnapshot,
    overlays: WorkspaceOverlays,
    hit_rects: Vec<(f64, f64, i64)>,
    on_focus: Rc<dyn Fn(i64)>,
}

#[derive(Clone)]
pub struct WorkspaceView {
    area: gtk::DrawingArea,
    state: Rc<RefCell<WsViewState>>,
    anim: AnimClock,
}

impl WorkspaceView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mon_name: String,
        style: WorkspaceStyle,
        ignore: Vec<String>,
        palette: Palette,
        font: String,
        show_window_icons: bool,
        bar_height: i32,
        snapshot: WorkspaceSnapshot,
        overlays: WorkspaceOverlays,
        anim: AnimClock,
        on_focus: Rc<dyn Fn(i64)>,
    ) -> Self {
        let area = gtk::DrawingArea::new();
        area.set_content_height((bar_height - 6).clamp(24, 34));
        area.set_valign(gtk::Align::Center);
        area.add_css_class("gantry-ws-canvas");

        let state = Rc::new(RefCell::new(WsViewState {
            mon_name,
            style,
            ignore,
            palette,
            font,
            show_window_icons,
            bar_height,
            snapshot,
            overlays,
            hit_rects: Vec::new(),
            on_focus,
        }));

        let view = Self { area, state, anim };
        view.anim.register_target(&view.area);

        // Compute initial content width so parent pill sizes correctly.
        let initial_w = compute_total_width(&view.state.borrow());
        view.area.set_content_width(initial_w.ceil() as i32);

        let st_draw = Rc::clone(&view.state);
        let anim_draw = view.anim.clone();
        view.area.set_draw_func(move |_, cr, w, h| {
            draw_workspaces(cr, w as f64, h as f64, &st_draw, &anim_draw);
        });

        let click = gtk::GestureClick::new();
        let st_click = Rc::clone(&view.state);
        click.connect_pressed(move |_, _, x, _| {
            let ws_id = {
                let st = st_click.borrow();
                st.hit_rects
                    .iter()
                    .find(|(x0, x1, _)| x >= *x0 && x <= *x1)
                    .map(|(_, _, id)| *id)
            };
            if let Some(id) = ws_id {
                (st_click.borrow().on_focus)(id);
            }
        });
        view.area.add_controller(click);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let st_scroll = Rc::clone(&view.state);
        scroll.connect_scroll(move |_, _, dy| {
            let target = {
                let st = st_scroll.borrow();
                let list = visible_workspaces(&st.snapshot, &st.mon_name, &st.ignore);
                if list.len() < 2 {
                    None
                } else {
                    let cur = list.iter().position(|w| w.active).unwrap_or(0);
                    let next = if dy > 0.0 {
                        (cur + 1) % list.len()
                    } else if cur == 0 {
                        list.len() - 1
                    } else {
                        cur - 1
                    };
                    Some(list[next].id)
                }
            };
            if let Some(id) = target {
                (st_scroll.borrow().on_focus)(id);
            }
            glib::Propagation::Stop
        });
        view.area.add_controller(scroll);

        view
    }

    pub fn widget(&self) -> gtk::Widget {
        self.area.clone().upcast()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        style: WorkspaceStyle,
        palette: &Palette,
        font: &str,
        show_window_icons: bool,
        bar_height: i32,
        snapshot: &WorkspaceSnapshot,
        overlays: &WorkspaceOverlays,
    ) {
        {
            let mut st = self.state.borrow_mut();
            st.style = style;
            st.palette = palette.clone();
            st.font = font.to_owned();
            st.show_window_icons = show_window_icons;
            st.bar_height = bar_height;
            st.snapshot = snapshot.clone();
            st.overlays = overlays.clone();
        }
        self.area.set_content_height((bar_height - 6).clamp(24, 34));
        let w = compute_total_width(&self.state.borrow());
        self.area.set_content_width(w.ceil() as i32);
        self.area.queue_draw();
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

fn visible_workspaces<'a>(
    snap: &'a WorkspaceSnapshot,
    mon_name: &str,
    ignore: &[String],
) -> Vec<&'a WorkspaceInfo> {
    let mut list: Vec<&WorkspaceInfo> = snap
        .workspaces
        .iter()
        .filter(|w| !workspace_ignored(&w.name, ignore))
        .filter(|w| w.monitor == mon_name || snap.monitors.len() <= 1 || w.monitor.is_empty())
        .collect();
    list.sort_by_key(|w| w.id);
    list
}

fn slot_width(
    ws: &WorkspaceInfo,
    snap: &WorkspaceSnapshot,
    mon_x: f64,
    mon_w: f64,
    style: WorkspaceStyle,
) -> f64 {
    let count = snap
        .clients
        .iter()
        .filter(|c| c.workspace_id == ws.id)
        .count()
        .max(ws.windows);
    let num_w = if ws.id >= 10 { 26.0 } else { 18.0 };
    match style {
        WorkspaceStyle::Tape => {
            let cols = compute_tape_columns(&snap.clients, ws.id, mon_x, mon_w);
            let tape_w = if cols.is_empty() {
                (count.min(4) as f64) * 11.0
            } else {
                cols.iter()
                    .take(4)
                    .map(|c| (c.width_ratio * 28.0).clamp(10.0, 30.0))
                    .sum::<f64>()
                    + (cols.len().min(4).saturating_sub(1) as f64) * 2.5
            };
            (num_w + 8.0 + tape_w).clamp(num_w + 8.0, 148.0)
        }
        WorkspaceStyle::Rail => (num_w + 4.0 + (count.min(5) as f64) * 6.5).clamp(26.0, 62.0),
        WorkspaceStyle::Shapes => (num_w + 6.0 + (count.min(5) as f64) * 12.0).clamp(26.0, 92.0),
        WorkspaceStyle::Blueprint => {
            if count == 0 {
                num_w + 8.0
            } else {
                50.0
            }
        }
        WorkspaceStyle::Heat => {
            if ws.id >= 10 {
                28.0
            } else {
                24.0
            }
        }
        WorkspaceStyle::Text => {
            if count > 0 {
                num_w + 18.0
            } else {
                num_w + 8.0
            }
        }
    }
}

fn compute_total_width(st: &WsViewState) -> f64 {
    let list = visible_workspaces(&st.snapshot, &st.mon_name, &st.ignore);
    if list.is_empty() {
        return 28.0;
    }
    let (mon_x, _, mon_w, _) = monitor_bounds(&st.snapshot, &st.mon_name);
    let mut total = 4.0;
    for (idx, ws) in list.iter().enumerate() {
        if ws.id == 10 && idx > 0 {
            total += 9.0; // WS 10 agent playpen siding separator
        }
        total += slot_width(ws, &st.snapshot, mon_x, mon_w, st.style);
        if idx + 1 < list.len() {
            total += 3.0;
        }
    }
    total + 4.0
}

fn draw_workspaces(
    cr: &cairo::Context,
    _width: f64,
    height: f64,
    state_rc: &Rc<RefCell<WsViewState>>,
    anim: &AnimClock,
) {
    let mut st = state_rc.borrow_mut();
    st.hit_rects.clear();
    let list: Vec<WorkspaceInfo> = visible_workspaces(&st.snapshot, &st.mon_name, &st.ignore)
        .into_iter()
        .cloned()
        .collect();
    if list.is_empty() {
        return;
    }
    let (mon_x, mon_y, mon_w, mon_h) = monitor_bounds(&st.snapshot, &st.mon_name);
    let pal = st.palette.clone();
    let font = st.font.clone();
    let show_icons = st.show_window_icons;
    let style = st.style;

    // Layout slots and locate active focus target.
    let mut slots: Vec<(f64, f64, WorkspaceInfo)> = Vec::with_capacity(list.len());
    let mut x = 4.0;
    let mut active_target = None;
    for (idx, ws) in list.into_iter().enumerate() {
        if ws.id == 10 && idx > 0 {
            // Dashed vertical separator before WS 10 agent playpen siding.
            let sx = x + 3.5;
            set_hex(cr, &pal.dim, 0.55);
            cr.set_line_width(1.0);
            cr.set_dash(&[2.0, 2.0], 0.0);
            cr.move_to(sx, 5.0);
            cr.line_to(sx, height - 5.0);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
            x += 9.0;
        }
        let sw = slot_width(&ws, &st.snapshot, mon_x, mon_w, style);
        if ws.active {
            active_target = Some((x, sw));
        }
        st.hit_rects.push((x, x + sw, ws.id));
        slots.push((x, sw, ws));
        x += sw + 3.0;
    }

    // Update sliding focus indicator spring target.
    if let Some((tx, tw)) = active_target {
        anim.set_ws_focus(tx, tw);
    }
    let (fx, fw, f_init) = anim.ws_focus();
    if active_target.is_some() && f_init && fw > 1.0 {
        rounded_rect(cr, fx, 2.0, fw, height - 4.0, 7.0);
        set_hex(cr, &pal.hover_bg, 0.92);
        let _ = cr.fill_preserve();
        set_hex(cr, &pal.frost, 0.55);
        cr.set_line_width(1.2);
        let _ = cr.stroke();
    }

    // Rail mode draws a continuous main track line across all slots.
    if style == WorkspaceStyle::Rail && slots.len() >= 2 {
        let mid_y = height * 0.52;
        let x0 = slots[0].0 + 8.0;
        let x1 = slots[slots.len() - 1].0 + slots[slots.len() - 1].1 - 8.0;
        set_hex(cr, &pal.dim, 0.45);
        cr.set_line_width(1.5);
        cr.move_to(x0, mid_y);
        cr.line_to(x1, mid_y);
        let _ = cr.stroke();
    }

    for (sx, sw, ws) in &slots {
        let clients: Vec<&ClientInfo> = st
            .snapshot
            .clients
            .iter()
            .filter(|c| c.workspace_id == ws.id)
            .collect();

        let _ = cr.save();
        cr.rectangle(*sx, 0.0, *sw, height);
        cr.clip();

        if ws.urgent {
            rounded_rect(cr, *sx, 2.0, *sw, height - 4.0, 7.0);
            set_hex(cr, &pal.red, 0.85);
            let _ = cr.fill();
        }

        match style {
            WorkspaceStyle::Tape => draw_tape_slot(
                cr, *sx, *sw, height, ws, &clients, mon_x, mon_w, show_icons, &font, &pal,
            ),
            WorkspaceStyle::Rail => draw_rail_slot(cr, *sx, *sw, height, ws, &clients, &pal),
            WorkspaceStyle::Shapes => {
                draw_shapes_slot(cr, *sx, *sw, height, ws, &clients, &font, &pal)
            }
            WorkspaceStyle::Blueprint => draw_blueprint_slot(
                cr, *sx, *sw, height, ws, &clients, mon_x, mon_y, mon_w, mon_h, &font, &pal,
            ),
            WorkspaceStyle::Heat => {
                let hval = st.snapshot.heat.get(&ws.id).copied().unwrap_or(0.0);
                draw_heat_slot(cr, *sx, *sw, height, ws, hval, &font, &pal);
            }
            WorkspaceStyle::Text => draw_text_slot(cr, *sx, *sw, height, ws, &font, &pal),
        }

        // Cross-lamp overlay pip: Points muted workspace (amber).
        if st.overlays.muted_workspaces.contains(&ws.id) {
            cr.arc(*sx + *sw - 4.0, 5.0, 2.2, 0.0, 2.0 * PI);
            set_hex(cr, &pal.yellow, 1.0);
            let _ = cr.fill();
        }
        // Cross-lamp overlay pip: Logbook active mic on active workspace.
        if ws.active
            && let Some(rec) = st.overlays.mic_recording
        {
            cr.arc(*sx + *sw - 4.0, height - 5.0, 2.2, 0.0, 2.0 * PI);
            set_hex(cr, if rec { &pal.red } else { &pal.frost }, 1.0);
            let _ = cr.fill();
        }

        let _ = cr.restore();
    }
}

fn draw_centered_text(cr: &cairo::Context, x: f64, h: f64, text: &str, font: &str, size: f64) {
    cr.select_font_face(font, cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(size);
    let ty = match cr.text_extents(text) {
        Ok(ext) => h * 0.5 - (ext.y_bearing() + ext.height() * 0.5),
        Err(_) => h * 0.5 + size * 0.35,
    };
    cr.move_to(x, ty);
    let _ = cr.show_text(text);
}

fn draw_ws_num(cr: &cairo::Context, x: f64, h: f64, ws: &WorkspaceInfo, font: &str, pal: &Palette) {
    let color = if ws.urgent {
        &pal.well_bg
    } else if ws.active {
        &pal.bright
    } else {
        &pal.dim
    };
    set_hex(cr, color, if ws.active || ws.urgent { 1.0 } else { 0.85 });
    draw_centered_text(cr, x, h, &ws.id.to_string(), font, 13.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_tape_slot(
    cr: &cairo::Context,
    x: f64,
    _w: f64,
    h: f64,
    ws: &WorkspaceInfo,
    clients: &[&ClientInfo],
    mon_x: f64,
    mon_w: f64,
    show_window_icons: bool,
    font: &str,
    pal: &Palette,
) {
    draw_ws_num(cr, x + 5.0, h, ws, font, pal);
    let mut cx = x + (if ws.id >= 10 { 26.0 } else { 18.0 });
    let owned: Vec<ClientInfo> = clients.iter().map(|c| (*c).clone()).collect();
    let cols = compute_tape_columns(&owned, ws.id, mon_x, mon_w);
    let col_h = (h * 0.52).clamp(13.0, 17.0);
    let col_y = (h - col_h) * 0.5;
    if cols.is_empty() {
        let dots = ws.windows.min(4);
        for _ in 0..dots {
            rounded_rect(cr, cx, col_y + 2.0, 7.0, (col_h - 4.0).max(8.0), 2.5);
            set_hex(cr, if ws.active { &pal.frost } else { &pal.dim }, 0.7);
            let _ = cr.fill();
            cx += 9.5;
        }
        return;
    }
    for col in cols.iter().take(4) {
        let cw = (col.width_ratio * 28.0).clamp(10.0, 30.0);
        rounded_rect(cr, cx, col_y, cw, col_h, 3.0);
        if col.in_viewport && ws.active {
            set_hex(cr, &pal.frost, 0.36);
            let _ = cr.fill_preserve();
            set_hex(cr, &pal.frost, 0.95);
            cr.set_line_width(1.1);
            let _ = cr.stroke();
        } else if col.in_viewport {
            set_hex(cr, &pal.fg, 0.25);
            let _ = cr.fill_preserve();
            set_hex(cr, &pal.dim, 0.7);
            cr.set_line_width(0.8);
            let _ = cr.stroke();
        } else {
            set_hex(cr, &pal.dim, 0.22);
            let _ = cr.fill();
        }
        if show_window_icons && cw >= 14.0 {
            let icon_color = if col.in_viewport && ws.active {
                &pal.bright
            } else if col.in_viewport {
                &pal.fg
            } else {
                &pal.dim
            };
            draw_app_shape(cr, col.shape, cx + cw * 0.5, h * 0.5, 3.4, icon_color);
        }
        cx += cw + 2.5;
    }
}

fn draw_rail_slot(
    cr: &cairo::Context,
    x: f64,
    w: f64,
    h: f64,
    ws: &WorkspaceInfo,
    clients: &[&ClientInfo],
    pal: &Palette,
) {
    let mid_y = h * 0.52;
    if ws.id == 10 {
        set_hex(cr, &pal.yellow, 0.8);
        cr.set_line_width(1.2);
        cr.move_to(x + 2.0, mid_y);
        cr.line_to(x + w * 0.4, mid_y - 6.0);
        cr.line_to(x + w - 2.0, mid_y - 6.0);
        let _ = cr.stroke();
    } else if ws.windows > 0 || !clients.is_empty() {
        set_hex(cr, if ws.active { &pal.frost } else { &pal.dim }, 0.75);
        cr.set_line_width(1.3);
        cr.move_to(x + 3.0, mid_y);
        cr.line_to(x + 7.0, mid_y - 6.0);
        cr.line_to(x + w - 7.0, mid_y - 6.0);
        cr.line_to(x + w - 3.0, mid_y);
        let _ = cr.stroke();
    }
    let node_r = if ws.active { 3.5 } else { 2.5 };
    cr.arc(x + 9.0, mid_y, node_r, 0.0, 2.0 * PI);
    set_hex(
        cr,
        if ws.urgent {
            &pal.well_bg
        } else if ws.active {
            &pal.frost
        } else {
            &pal.dim
        },
        1.0,
    );
    let _ = cr.fill();
    let count = clients.len().max(ws.windows).min(5);
    for i in 0..count {
        cr.arc(x + 17.0 + i as f64 * 6.0, mid_y - 6.0, 2.0, 0.0, 2.0 * PI);
        set_hex(cr, if ws.active { &pal.bright } else { &pal.fg }, 0.9);
        let _ = cr.fill();
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_shapes_slot(
    cr: &cairo::Context,
    x: f64,
    _w: f64,
    h: f64,
    ws: &WorkspaceInfo,
    clients: &[&ClientInfo],
    font: &str,
    pal: &Palette,
) {
    draw_ws_num(cr, x + 5.0, h, ws, font, pal);
    let mut cx = x + (if ws.id >= 10 { 26.0 } else { 19.0 });
    let cy = h * 0.5;
    let color = if ws.urgent {
        &pal.well_bg
    } else if ws.active {
        &pal.frost
    } else {
        &pal.fg
    };
    if clients.is_empty() {
        for _ in 0..ws.windows.min(5) {
            draw_app_shape(cr, AppShape::Other, cx, cy, 3.6, color);
            cx += 10.5;
        }
        return;
    }
    for c in clients.iter().take(5) {
        let shape = window_class_shape(&c.class);
        let sc = if shape == AppShape::Agent && ws.id == 10 {
            &pal.yellow
        } else {
            color
        };
        draw_app_shape(cr, shape, cx, cy, 3.9, sc);
        cx += 10.5;
    }
}

fn draw_app_shape(cr: &cairo::Context, shape: AppShape, cx: f64, cy: f64, r: f64, hex: &str) {
    set_hex(cr, hex, 0.95);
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

#[allow(clippy::too_many_arguments)]
fn draw_blueprint_slot(
    cr: &cairo::Context,
    x: f64,
    w: f64,
    h: f64,
    ws: &WorkspaceInfo,
    clients: &[&ClientInfo],
    mon_x: f64,
    mon_y: f64,
    mon_w: f64,
    mon_h: f64,
    font: &str,
    pal: &Palette,
) {
    if clients.is_empty() && ws.windows == 0 {
        draw_ws_num(cr, x + 7.0, h, ws, font, pal);
        return;
    }
    let fx = x + 4.0;
    let fy = 4.0;
    let fw = (w - 8.0).max(20.0);
    let fh = (h - 8.0).max(12.0);
    rounded_rect(cr, fx, fy, fw, fh, 2.5);
    set_hex(cr, &pal.well_bg, 0.72);
    let _ = cr.fill_preserve();
    set_hex(cr, if ws.active { &pal.frost } else { &pal.dim }, 0.6);
    cr.set_line_width(0.9);
    let _ = cr.stroke();

    let mw = mon_w.max(1.0);
    let mh = mon_h.max(1.0);
    for c in clients.iter().take(6) {
        let rx = ((c.x - mon_x) / mw).clamp(0.0, 0.86);
        let ry = ((c.y - mon_y) / mh).clamp(0.0, 0.78);
        let rw = (c.width / mw).clamp(0.08, (1.0 - rx).max(0.08));
        let rh = (c.height / mh).clamp(0.16, (1.0 - ry).max(0.16));
        let bx = fx + 1.5 + rx * (fw - 3.0);
        let by = fy + 1.5 + ry * (fh - 3.0);
        let bw = (rw * (fw - 3.0) - 1.2).max(2.5);
        let bh = (rh * (fh - 3.0)).max(3.0);
        cr.rectangle(bx + 0.6, by, bw, bh);
        set_hex(
            cr,
            if c.floating {
                &pal.yellow
            } else if ws.active {
                &pal.frost
            } else {
                &pal.fg
            },
            if ws.active { 0.82 } else { 0.48 },
        );
        let _ = cr.fill();
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_heat_slot(
    cr: &cairo::Context,
    x: f64,
    w: f64,
    h: f64,
    ws: &WorkspaceInfo,
    heat: f64,
    font: &str,
    pal: &Palette,
) {
    let ratio = heat.clamp(0.1, 1.0);
    let bar_h = (h - 9.0) * ratio;
    let color = if ws.urgent {
        &pal.well_bg
    } else if ratio > 0.72 {
        &pal.orange
    } else if ws.active {
        &pal.frost
    } else {
        &pal.green
    };
    rounded_rect(cr, x + 4.0, h - 4.5 - bar_h, w - 8.0, bar_h, 2.5);
    set_hex(cr, color, if ws.active { 0.92 } else { 0.68 });
    let _ = cr.fill();
    let nx = if ws.id >= 10 { x + 4.5 } else { x + 8.0 };
    let color_num = if ws.urgent || ratio > 0.72 {
        &pal.well_bg
    } else if ws.active {
        &pal.bright
    } else {
        &pal.fg
    };
    set_hex(cr, color_num, 1.0);
    draw_centered_text(cr, nx, h, &ws.id.to_string(), font, 12.0);
}

fn draw_text_slot(
    cr: &cairo::Context,
    x: f64,
    _w: f64,
    h: f64,
    ws: &WorkspaceInfo,
    font: &str,
    pal: &Palette,
) {
    let label = if ws.windows > 0 {
        format!("{}·{}", ws.id, ws.windows)
    } else {
        ws.id.to_string()
    };
    set_hex(
        cr,
        if ws.urgent {
            &pal.well_bg
        } else if ws.active {
            &pal.bright
        } else {
            &pal.fg
        },
        1.0,
    );
    draw_centered_text(cr, x + 6.0, h, &label, font, 13.0);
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

fn set_hex(cr: &cairo::Context, s: &str, alpha_mul: f64) {
    let (r, g, b, a) = parse_color(s);
    cr.set_source_rgba(r, g, b, a * alpha_mul);
}

fn parse_color(s: &str) -> (f64, f64, f64, f64) {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix('#')
        && hex.len() == 6
    {
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(200) as f64 / 255.0;
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(200) as f64 / 255.0;
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(200) as f64 / 255.0;
        return (r, g, b, 1.0);
    }
    if let Some(inner) = t.strip_prefix("rgba(").and_then(|x| x.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() == 4 {
            let r = parts[0].trim().parse::<f64>().unwrap_or(129.0) / 255.0;
            let g = parts[1].trim().parse::<f64>().unwrap_or(161.0) / 255.0;
            let b = parts[2].trim().parse::<f64>().unwrap_or(193.0) / 255.0;
            let a = parts[3].trim().parse::<f64>().unwrap_or(0.2);
            return (r, g, b, a);
        }
    }
    (0.53, 0.75, 0.82, 1.0)
}
