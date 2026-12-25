//! Reusable micro-instrument lamp widget supporting 3 full-bar styles:
//! `instruments` (native Cairo gauges/meters), `waybar` (classic glyph + text),
//! and `fresnel` (compact glowing railway signal lenses).
//!
//! Updates **in-place** without destroying GTK widgets on every frame, keeps
//! cover art textures cached by path, validates Pango markup before applying it,
//! and overlays Fresnel urgency bloom + continuous progress underlines.

use crate::anim::AnimClock;
use crate::peek::{PeekHandle, attach_hover_peek};
use bar_anchor::Anchor;
use gantry::runner::run_action;
use gantry_core::config::{BarPosition, LampConfig, LampStyle};
use gantry_core::protocol::{LampAction, LampFrame, LampTone};
use gantry_core::spring::ease_out_cubic;
use gantry_core::theme::{Palette, PaletteId};
use gtk::{cairo, gdk, prelude::*};
use std::cell::RefCell;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::rc::Rc;

struct LampViewState {
    id: String,
    lcfg: LampConfig,
    frame: Option<LampFrame>,
    palette: Palette,
    style: LampStyle,
    position: BarPosition,
    bar_height: i32,
    show_value: bool,
    has_visible_label: bool,
    overflow_max_chars: Option<i32>,
}

struct ActionSlot {
    id: String,
    btn: gtk::Button,
    icon_name: Rc<RefCell<String>>,
    icon_area: gtk::DrawingArea,
    label: gtk::Label,
    cmd: Rc<RefCell<String>>,
    palette: Rc<RefCell<Palette>>,
    is_red: Rc<std::cell::Cell<bool>>,
}

#[derive(Clone)]
pub struct LampWidget {
    container: gtk::Box,
    btn: gtk::Button,
    inner_overlay: gtk::Overlay,
    backdrop: gtk::DrawingArea,
    canvas: gtk::DrawingArea,
    art: gtk::DrawingArea,
    label: gtk::Label,
    chrome: gtk::DrawingArea,
    actions_revealer: gtk::Revealer,
    actions_box: gtk::Box,
    action_slots: Rc<RefCell<Vec<ActionSlot>>>,
    anchor_for: Rc<dyn Fn(&gtk::Widget) -> Anchor>,
    state: Rc<RefCell<LampViewState>>,
    cached_art: Rc<RefCell<Option<(PathBuf, cairo::ImageSurface)>>>,
    peek: PeekHandle,
    anim: AnimClock,
}

impl LampWidget {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: String,
        lcfg: LampConfig,
        frame: Option<LampFrame>,
        palette: Palette,
        style: LampStyle,
        position: BarPosition,
        bar_height: i32,
        show_value: bool,
        anim: AnimClock,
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

        let backdrop = gtk::DrawingArea::new();
        backdrop.set_can_target(false);
        // Align::Fill without hexpand/vexpand so Overlay's main child never
        // propagates expand upward into pills and side boxes.
        backdrop.set_halign(gtk::Align::Fill);
        backdrop.set_valign(gtk::Align::Fill);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        row.add_css_class("gantry-lamp-row");
        row.set_halign(gtk::Align::Center);
        row.set_valign(gtk::Align::Center);

        let canvas = gtk::DrawingArea::new();
        canvas.set_valign(gtk::Align::Center);
        canvas.set_visible(false);

        let art_px = (bar_height - 10).clamp(20, 30);
        let art = gtk::DrawingArea::new();
        art.set_content_width(art_px);
        art.set_content_height(art_px);
        art.set_valign(gtk::Align::Center);
        art.add_css_class("gantry-art");
        art.set_visible(false);

        let label = gtk::Label::new(None);
        label.set_valign(gtk::Align::Center);
        label.set_single_line_mode(true);
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_use_markup(false);

        row.append(&canvas);
        row.append(&art);
        row.append(&label);

        inner_overlay.set_child(Some(&backdrop));
        inner_overlay.add_overlay(&row);
        inner_overlay.set_measure_overlay(&row, true);
        inner_overlay.set_clip_overlay(&row, false);
        btn.set_child(Some(&inner_overlay));

        let chrome = gtk::DrawingArea::new();
        chrome.set_can_target(false);
        chrome.set_halign(gtk::Align::Fill);
        chrome.set_valign(gtk::Align::Fill);

        overlay.set_child(Some(&btn));
        overlay.add_overlay(&chrome);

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
        actions_revealer.set_child(Some(&actions_box));

        container.append(&overlay);
        container.append(&actions_revealer);

        let peek = attach_hover_peek(&btn, id.clone(), lcfg.clone(), frame.clone());
        let state = Rc::new(RefCell::new(LampViewState {
            id,
            lcfg,
            frame,
            palette,
            style,
            position,
            bar_height,
            show_value,
            has_visible_label: false,
            overflow_max_chars: None,
        }));

        let cached_art: Rc<RefCell<Option<(PathBuf, cairo::ImageSurface)>>> =
            Rc::new(RefCell::new(None));
        let lw = Self {
            container,
            btn,
            inner_overlay,
            backdrop,
            canvas,
            art,
            label,
            chrome,
            actions_revealer,
            actions_box,
            action_slots: Rc::new(RefCell::new(vec![])),
            anchor_for,
            state,
            cached_art,
            peek,
            anim,
        };

        {
            let anim_pos = lw.anim.clone();
            let st_pos = Rc::clone(&lw.state);
            let row_ref = row.clone().upcast::<gtk::Widget>();
            lw.inner_overlay
                .connect_get_child_position(move |ov, child| {
                    if child != &row_ref {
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
        lw.backdrop.set_draw_func(move |_, cr, w, h| {
            let st = st_bg.borrow();
            draw_backdrop(cr, w as f64, h as f64, &st, &anim_bg);
        });

        let st_canvas = Rc::clone(&lw.state);
        let anim_canvas = lw.anim.clone();
        lw.canvas.set_draw_func(move |_, cr, w, h| {
            let st = st_canvas.borrow();
            draw_instrument(cr, w as f64, h as f64, &st, &anim_canvas);
        });

        let st_art = Rc::clone(&lw.state);
        let cache_art = Rc::clone(&lw.cached_art);
        let anim_art = lw.anim.clone();
        lw.art.set_draw_func(move |_, cr, w, h| {
            let (pal, playing) = {
                let st = st_art.borrow();
                let is_playing =
                    st.id == "tannoy" && st.frame.as_ref().is_some_and(|f| f.has_class("playing"));
                (st.palette.clone(), is_playing)
            };
            let cache = cache_art.borrow();
            if let Some((_, surf)) = cache.as_ref() {
                draw_cover_art(
                    cr,
                    w as f64,
                    h as f64,
                    surf,
                    &pal,
                    playing,
                    anim_art.pulse_phase(),
                );
            }
        });

        let st_chrome = Rc::clone(&lw.state);
        let anim_chrome = lw.anim.clone();
        lw.chrome.set_draw_func(move |_, cr, w, h| {
            let st = st_chrome.borrow();
            draw_chrome_overlay(cr, w as f64, h as f64, &st, &anim_chrome);
        });

        lw.anim.register_target(&lw.backdrop);
        lw.anim.register_target(&lw.canvas);
        lw.anim.register_target(&lw.art);
        lw.anim.register_target(&lw.chrome);
        lw.anim.register_alloc_target(&lw.inner_overlay);
        lw.sync_visuals();
        lw
    }

    pub fn widget(&self) -> gtk::Widget {
        self.container.clone().upcast()
    }

    pub fn button(&self) -> &gtk::Button {
        &self.btn
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        frame: Option<LampFrame>,
        palette: &Palette,
        style: LampStyle,
        position: BarPosition,
        bar_height: i32,
        show_value: bool,
    ) {
        self.peek.update(frame.clone());
        {
            let mut st = self.state.borrow_mut();
            st.frame = frame;
            st.palette = palette.clone();
            st.style = style;
            st.position = position;
            st.bar_height = bar_height;
            st.show_value = show_value;
        }
        self.sync_visuals();
    }

    pub fn set_overflow_max_chars(&self, max_chars: Option<i32>) {
        self.state.borrow_mut().overflow_max_chars = max_chars;
        self.apply_max_chars();
    }

    fn apply_max_chars(&self) {
        let (cfg_max, ov_max) = {
            let st = self.state.borrow();
            (st.lcfg.max_length.map(|m| m as i32), st.overflow_max_chars)
        };
        let eff = match (cfg_max, ov_max) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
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

    pub fn re_register_anim(&self) {
        self.anim.register_target(&self.backdrop);
        self.anim.register_target(&self.canvas);
        self.anim.register_target(&self.art);
        self.anim.register_target(&self.chrome);
        self.anim.register_alloc_target(&self.inner_overlay);
    }

    fn sync_visuals(&self) {
        let (id, lcfg, frame, style, show_value) = {
            let st = self.state.borrow();
            (
                st.id.clone(),
                st.lcfg.clone(),
                st.frame.clone(),
                st.style,
                st.show_value,
            )
        };

        // Reset tone classes cleanly.
        for cls in [
            "tone-dim",
            "tone-frost",
            "tone-blue",
            "tone-green",
            "tone-yellow",
            "tone-orange",
            "tone-red",
            "tone-purple",
            "tone-inverted",
        ] {
            self.btn.remove_css_class(cls);
        }
        let tone = frame.as_ref().map_or(LampTone::Dim, |f| f.tone_for(&id));
        let highlight = lamp_highlight_tone(&id, frame.as_ref());
        let is_inverted = highlight == Some(LampTone::Red);

        // Cover art handling (Tannoy): fixed-size rounded Cairo surface, never intrinsic GtkPicture size.
        let art_px = (self.state.borrow().bar_height - 10).clamp(20, 30);
        self.art.set_content_width(art_px);
        self.art.set_content_height(art_px);
        let icon_path = frame
            .as_ref()
            .and_then(|f| f.split_icon_and_text().0)
            .filter(|p| p.exists());
        if let Some(path) = icon_path
            && style != LampStyle::Fresnel
        {
            if self.load_art_surface_cached(&path) {
                self.art.set_visible(true);
                self.art.queue_draw();
            } else {
                self.art.set_visible(false);
            }
        } else {
            *self.cached_art.borrow_mut() = None;
            self.art.set_visible(false);
        }
        let has_art = self.art.is_visible();

        // Determine micro-instrument canvas width + visible label per style.
        let canvas_h = (self.state.borrow().bar_height - 8).clamp(24, 32);
        let canvas_w = match style {
            LampStyle::Fresnel => 20,
            LampStyle::Waybar => 0,
            LampStyle::Instruments => instrument_width(&id, frame.as_ref()),
        };

        if canvas_w > 0 {
            self.canvas.set_content_width(canvas_w);
            self.canvas.set_content_height(canvas_h);
            self.canvas.set_visible(true);
        } else {
            self.canvas.set_visible(false);
        }

        let label_spec = match style {
            LampStyle::Fresnel => show_value
                .then(|| frame.as_ref().and_then(LampFrame::inferred_count_badge))
                .flatten()
                .map(|b| (b, false)),
            LampStyle::Waybar => Some(classic_label_for(&id, &lcfg, frame.as_ref(), show_value)),
            LampStyle::Instruments => {
                instrument_label(&id, &lcfg, frame.as_ref(), canvas_w > 0, show_value)
            }
        };

        let mut has_alnum_label = false;
        let mut is_icon_only = false;
        let mut has_visible_label = false;
        match label_spec {
            Some((txt, allow_markup)) if !txt.is_empty() => {
                let plain = LampFrame::strip_pango(&txt);
                let trimmed = plain.trim();
                has_alnum_label = trimmed.chars().any(char::is_alphanumeric);
                is_icon_only = !has_alnum_label && trimmed.chars().count() <= 2;
                if allow_markup && !is_inverted && gtk::pango::parse_markup(&txt, '\0').is_ok() {
                    self.label.set_markup(&txt);
                } else {
                    self.label.set_use_markup(false);
                    self.label.set_text(&plain);
                }
                self.label.set_visible(true);
                has_visible_label = true;
                self.apply_max_chars();
            }
            _ => {
                self.label.set_visible(false);
            }
        }
        self.state.borrow_mut().has_visible_label = has_visible_label;
        if is_icon_only {
            self.label.add_css_class("gantry-icon");
        } else {
            self.label.remove_css_class("gantry-icon");
        }
        let is_icon_slot = !has_art && !has_alnum_label && (!has_visible_label || is_icon_only);
        if is_icon_slot {
            self.btn.add_css_class("gantry-lamp-icon");
        } else {
            self.btn.remove_css_class("gantry-lamp-icon");
        }
        // Keep active numeric/device text readable instead of dim #616e88.
        let keep_fg = tone == LampTone::Dim
            && has_alnum_label
            && matches!(
                id.as_str(),
                "points"
                    | "coupler"
                    | "broker"
                    | "roundhouse"
                    | "waybill"
                    | "lineside"
                    | "telegraph"
                    | "tablet"
            );
        if is_inverted {
            self.btn.add_css_class("tone-inverted");
        } else if !keep_fg && frame.is_some() {
            self.btn.add_css_class(tone.css_class());
        } else if frame.is_none() && id == "power" {
            self.btn.add_css_class("tone-dim");
        }

        self.backdrop.queue_draw();
        self.canvas.queue_draw();
        self.art.queue_draw();
        self.chrome.queue_draw();
        self.sync_actions(frame.as_ref().map(|f| f.actions.as_slice()).unwrap_or(&[]));
    }

    fn sync_actions(&self, actions: &[LampAction]) {
        let palette = self.state.borrow().palette.clone();
        let has_actions = !actions.is_empty();
        if has_actions {
            self.container.add_css_class("gantry-lamp-capsule");
        } else {
            self.container.remove_css_class("gantry-lamp-capsule");
        }
        self.actions_revealer.set_visible(has_actions);
        self.actions_revealer.set_reveal_child(has_actions);
        if !has_actions {
            return;
        }

        let same_ids = {
            let slots = self.action_slots.borrow();
            slots.len() == actions.len() && slots.iter().zip(actions).all(|(s, a)| s.id == a.id)
        };
        if same_ids {
            let slots = self.action_slots.borrow();
            for (slot, act) in slots.iter().zip(actions) {
                let red = act.tone.as_deref() == Some("red");
                slot.is_red.set(red);
                if red {
                    slot.btn.add_css_class("tone-red");
                } else {
                    slot.btn.remove_css_class("tone-red");
                }
                *slot.icon_name.borrow_mut() = act.icon.clone();
                *slot.cmd.borrow_mut() = act.cmd.clone();
                *slot.palette.borrow_mut() = palette.clone();
                slot.btn.set_tooltip_text(act.tooltip.as_deref());
                match act.label.as_deref().filter(|s| !s.is_empty()) {
                    Some(txt) => {
                        slot.label.set_text(txt);
                        slot.label.set_visible(true);
                    }
                    None => {
                        slot.label.set_text("");
                        slot.label.set_visible(false);
                    }
                }
                slot.icon_area.queue_draw();
            }
            return;
        }

        while let Some(child) = self.actions_box.first_child() {
            self.actions_box.remove(&child);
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

            let icon_name = Rc::new(RefCell::new(act.icon.clone()));
            let pal_rc = Rc::new(RefCell::new(palette.clone()));
            let is_red = Rc::new(std::cell::Cell::new(red));
            let icon_area = gtk::DrawingArea::new();
            icon_area.set_content_width(12);
            icon_area.set_content_height(12);
            icon_area.set_hexpand(false);
            icon_area.set_vexpand(false);
            icon_area.set_valign(gtk::Align::Center);
            {
                let ic = Rc::clone(&icon_name);
                let pal = Rc::clone(&pal_rc);
                let red_flag = Rc::clone(&is_red);
                icon_area.set_draw_func(move |_, cr, w, h| {
                    draw_action_icon(
                        cr,
                        w as f64,
                        h as f64,
                        &ic.borrow(),
                        &pal.borrow(),
                        red_flag.get(),
                    );
                });
            }

            let lbl = gtk::Label::new(None);
            lbl.set_single_line_mode(true);
            lbl.set_hexpand(false);
            lbl.set_vexpand(false);
            lbl.set_valign(gtk::Align::Center);
            match act.label.as_deref().filter(|s| !s.is_empty()) {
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
                let btn_ref = btn.clone();
                btn.connect_clicked(move |_| {
                    let cmd = cmd_click.borrow().clone();
                    let anchor = anchor_for(btn_ref.upcast_ref());
                    if let Err(e) = run_action(&cmd, Some(&anchor), "gantry") {
                        eprintln!("gantry-bar: inline action failed: {e}");
                    }
                });
            }

            self.actions_box.append(&btn);
            new_slots.push(ActionSlot {
                id: act.id.clone(),
                btn,
                icon_name,
                icon_area,
                label: lbl,
                cmd: cmd_rc,
                palette: pal_rc,
                is_red,
            });
        }
        *self.action_slots.borrow_mut() = new_slots;
    }

    fn load_art_surface_cached(&self, path: &Path) -> bool {
        {
            let cache = self.cached_art.borrow();
            if let Some((cached_path, _)) = cache.as_ref()
                && cached_path == path
            {
                return true;
            }
        }
        let Some(tex) = gdk::Texture::from_filename(path).ok() else {
            return false;
        };
        let w = tex.width();
        let h = tex.height();
        // Ignore 1xN placeholder images (e.g. tannoy blank.png).
        if w <= 2 || h <= 2 {
            *self.cached_art.borrow_mut() = None;
            return false;
        }
        let Ok(stride) = cairo::Format::ARgb32.stride_for_width(w as u32) else {
            return false;
        };
        let stride_u = stride as usize;
        let mut buf = vec![0u8; stride_u * (h as usize)];
        tex.download(&mut buf, stride_u);
        let Ok(surf) =
            cairo::ImageSurface::create_for_data(buf, cairo::Format::ARgb32, w, h, stride)
        else {
            return false;
        };
        *self.cached_art.borrow_mut() = Some((path.to_path_buf(), surf));
        true
    }
}

fn draw_cover_art(
    cr: &cairo::Context,
    w: f64,
    h: f64,
    surf: &cairo::ImageSurface,
    pal: &Palette,
    playing: bool,
    phase: f64,
) {
    let sw = surf.width() as f64;
    let sh = surf.height() as f64;
    if sw <= 0.0 || sh <= 0.0 || w <= 2.0 || h <= 2.0 {
        return;
    }
    let scale = (w / sw).max(h / sh);
    let tx = (w - sw * scale) * 0.5;
    let ty = (h - sh * scale) * 0.5;

    let _ = cr.save();
    rounded_rect(cr, 0.5, 0.5, w - 1.0, h - 1.0, 5.0);
    cr.clip();
    cr.translate(tx, ty);
    cr.scale(scale, scale);
    let _ = cr.set_source_surface(surf, 0.0, 0.0);
    let _ = cr.paint();
    let _ = cr.restore();

    rounded_rect(cr, 0.5, 0.5, w - 1.0, h - 1.0, 5.0);
    set_hex(cr, &pal.pill_border, 0.65);
    cr.set_line_width(0.8);
    let _ = cr.stroke();

    // Fixed-width micro-EQ overlay badge on the bottom-right corner while playing.
    if playing && w >= 18.0 && h >= 18.0 {
        let bw = 11.0;
        let bh = 11.0;
        let bx = w - bw - 1.5;
        let by = h - bh - 1.5;
        rounded_rect(cr, bx, by, bw, bh, 2.0);
        cr.set_source_rgba(21.0 / 255.0, 23.0 / 255.0, 26.0 / 255.0, 0.84);
        let _ = cr.fill();
        for i in 0..3 {
            let lv = 0.28 + 0.72 * ((phase * 1.8 + i as f64 * 1.25).sin() * 0.5 + 0.5);
            let bar_h = (lv * 8.0).max(2.0);
            let rx = bx + 1.8 + i as f64 * 2.8;
            rounded_rect(cr, rx, by + bh - 1.5 - bar_h, 1.8, bar_h, 0.8);
            set_hex(cr, &pal.yellow, 0.96);
            let _ = cr.fill();
        }
    }
}

/// Returns the Option A highlight tone for `id`, or `None` when the lamp is calm.
/// Tannoy playback is normal media activity, not an alert.
pub fn lamp_highlight_tone(id: &str, frame: Option<&LampFrame>) -> Option<LampTone> {
    let f = frame?;
    let tone = f.tone_for(id);
    if id == "tannoy" && tone != LampTone::Red {
        return None;
    }
    match tone {
        LampTone::Yellow | LampTone::Orange | LampTone::Red => Some(tone),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheenMode {
    None,
    Active,
    Waiting,
}

/// Classifies the diagonal sheen cadence for `id`: continuous for live work
/// and active alarms, calm periodic glint for waiting/attention highlights.
pub fn lamp_sheen_mode(id: &str, frame: Option<&LampFrame>) -> SheenMode {
    if lamp_highlight_tone(id, frame).is_none() {
        return SheenMode::None;
    }
    let Some(f) = frame else {
        return SheenMode::None;
    };
    let active = match id {
        "switchyard" => f.has_class("building") || f.has_class("queued"),
        "logbook" => f.has_class("recording") || f.has_class("dictating"),
        "broker" => f.asking || f.has_class("asking") || f.has_class("open"),
        "tannoy" => false,
        _ => f.has_class("alarm") || f.has_class("critical"),
    };
    if active {
        SheenMode::Active
    } else {
        SheenMode::Waiting
    }
}

pub fn lamp_needs_pulse(id: &str, frame: &LampFrame) -> bool {
    lamp_sheen_mode(id, Some(frame)) != SheenMode::None
        || (id == "tannoy" && frame.has_class("playing"))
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
        _ => 0,
    }
}

fn is_numeric_badge(tok: &str) -> bool {
    let digits = tok
        .strip_suffix('%')
        .or_else(|| tok.strip_suffix('?'))
        .unwrap_or(tok);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

fn classic_label(id: &str, lcfg: &LampConfig, frame: Option<&LampFrame>) -> (String, bool) {
    let Some(f) = frame else {
        return (lcfg.icon.clone().unwrap_or_else(|| id.to_owned()), false);
    };
    let (_, body) = f.split_icon_and_text();
    if body.is_empty() {
        return (lcfg.icon.clone().unwrap_or_else(|| id.to_owned()), false);
    }
    if id == "timetable" && body.contains('<') {
        return (body, true);
    }
    let plain = LampFrame::strip_pango(&body);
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
        let toks: Vec<&str> = txt.split_whitespace().collect();
        if toks.len() == 2
            && !toks[0].chars().any(char::is_alphanumeric)
            && is_numeric_badge(toks[1])
        {
            return (toks[0].to_owned(), false);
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
    let (_, body) = f.split_icon_and_text();
    let plain = LampFrame::strip_pango(&body);
    let tokens: Vec<&str> = plain.split_whitespace().collect();
    let fallback_glyph = if muted { "\u{f6a9}" } else { "\u{f028}" };
    let (glyph, rest) = match tokens.first() {
        Some(first) if !first.chars().any(char::is_alphanumeric) && *first != "…" => {
            (*first, &tokens[1..])
        }
        _ => (fallback_glyph, tokens.as_slice()),
    };
    let alnum: Vec<&str> = rest
        .iter()
        .copied()
        .filter(|tok| tok.chars().any(char::is_alphanumeric))
        .collect();
    if alnum.is_empty() {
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
    if muted {
        let trimmed = if alnum.len() > 1
            && alnum
                .last()
                .is_some_and(|t| t.eq_ignore_ascii_case("muted"))
        {
            &alnum[..alnum.len() - 1]
        } else {
            alnum.as_slice()
        };
        return Some((
            format!("{glyph} {}", clamp_text(&trimmed.join(" "), Some(16))),
            false,
        ));
    }
    let inferred_pct = f.inferred_points_vol().map(|v| (v * 100.0).round() as i32);
    let trailing_vol = alnum.last().and_then(|tok| {
        let (num_s, has_pct) = match tok.strip_suffix('%') {
            Some(n) => (n, true),
            None => (*tok, false),
        };
        if num_s.is_empty() || !num_s.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let n = num_s.parse::<i32>().ok()?;
        if has_pct {
            Some(n)
        } else {
            inferred_pct.filter(|&p| (p - n).abs() <= 1).map(|_| n)
        }
    });
    let (device_tokens, vol_pct) = match (trailing_vol, alnum.len() > 1) {
        (Some(pct), true) => (&alnum[..alnum.len() - 1], Some(pct)),
        _ => (alnum.as_slice(), None),
    };
    let device_name = device_tokens.join(" ");
    if !show_value {
        return Some((
            format!("{glyph} {}", clamp_text(&device_name, Some(16))),
            false,
        ));
    }
    if let Some(pct) = vol_pct {
        return Some((
            format!("{glyph} {} {pct}%", clamp_text(&device_name, Some(16))),
            false,
        ));
    }
    if lcfg.show_value == Some(true)
        && !f.has_class("offline")
        && !f.has_class("amber")
        && let Some(pct) = inferred_pct
    {
        return Some((
            format!("{glyph} {} {pct}%", clamp_text(&device_name, Some(16))),
            false,
        ));
    }
    Some((
        format!("{glyph} {}", clamp_text(&device_name, Some(16))),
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
        "roundhouse" | "broker" | "tender" | "switchyard" => show_value
            .then(|| f.inferred_count_badge())
            .flatten()
            .map(|b| (b, false)),
        "logbook" => {
            if f.has_class("recording")
                && let Some(ts) = f.format_elapsed()
            {
                return Some((ts, false));
            }
            show_value
                .then(|| f.inferred_count_badge())
                .flatten()
                .map(|b| (b, false))
        }
        "points" => points_label(lcfg, frame, show_value),
        "coupler" => show_value
            .then(|| {
                f.inferred_coupler_bat()
                    .map(|b| format!("{}%", (b * 100.0).round() as i32))
            })
            .flatten()
            .map(|s| (s, false)),
        "timetable" => {
            let (_, body) = f.split_icon_and_text();
            if body.contains('<') {
                Some((body, true))
            } else {
                Some((clamp_text(&body, lcfg.max_length), false))
            }
        }
        _ => Some(classic_label_for(id, lcfg, frame, show_value)),
    }
}

fn clamp_text(s: &str, max: Option<usize>) -> String {
    match max {
        Some(m) if m > 1 && s.chars().count() > m => {
            let mut out: String = s.chars().take(m - 1).collect();
            out.push('…');
            out
        }
        _ => s.to_owned(),
    }
}

fn tone_hex(tone: LampTone, pal: &Palette) -> &str {
    match tone {
        LampTone::Dim => pal.dim.as_str(),
        LampTone::Frost => pal.frost.as_str(),
        LampTone::Blue => pal.blue.as_str(),
        LampTone::Green => pal.green.as_str(),
        LampTone::Yellow => pal.yellow.as_str(),
        LampTone::Orange => pal.orange.as_str(),
        LampTone::Red => pal.red.as_str(),
        LampTone::Purple => pal.purple.as_str(),
    }
}

fn draw_backdrop(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let Some((fill, tone, ripple_progress)) = anim
        .curtain_snapshot(&st.id)
        .or_else(|| lamp_highlight_tone(&st.id, st.frame.as_ref()).map(|t| (1.0, t, None)))
    else {
        return;
    };
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let pal = &st.palette;
    let _ = cr.save();
    rounded_rect(cr, 0.0, 0.0, w, h, 7.0);
    cr.clip();

    let ch = (h * fill).clamp(0.0, h);
    let cy0 = match st.position {
        BarPosition::Bottom => h - ch,
        BarPosition::Top => 0.0,
    };

    if ch > 0.2 {
        if tone == LampTone::Red {
            set_hex(cr, &pal.red, 0.95);
            cr.rectangle(0.0, cy0, w, ch);
            let _ = cr.fill();
        } else {
            let _ = cr.save();
            cr.rectangle(0.0, cy0, w, ch);
            cr.clip();
            let (r, g, b) = parse_rgb(tone_hex(tone, pal));
            let grad = cairo::RadialGradient::new(
                w * 0.5,
                h * 0.5,
                0.0,
                w * 0.5,
                h * 0.5,
                w.max(h) * 0.65,
            );
            grad.add_color_stop_rgba(0.0, r, g, b, 0.36);
            grad.add_color_stop_rgba(1.0, r, g, b, 0.17);
            let _ = cr.set_source(&grad);
            let _ = cr.paint();
            let _ = cr.restore();
        }
    }

    // Crisp 115 deg diagonal sheen: continuous during active work, calm periodic
    // glint during waiting/attention alerts.
    let sheen_mode = lamp_sheen_mode(&st.id, st.frame.as_ref());
    if fill >= 0.95 && sheen_mode != SheenMode::None {
        let sweep_t = match sheen_mode {
            SheenMode::Active => {
                let period = if tone == LampTone::Red { 1.40 } else { 1.85 };
                Some((anim.motion_secs() / period).fract())
            }
            SheenMode::Waiting => {
                let cycle = (anim.motion_secs() / 3.40).fract();
                (cycle < 0.53).then_some(cycle / 0.53)
            }
            SheenMode::None => None,
        };
        if let Some(t) = sweep_t {
            let sx = -w * 0.35 + t * (w * 1.70);
            let bw = (w * 0.26).clamp(8.0, 28.0);
            let (nx, ny) = (0.906, 0.423);
            let (r, g, b, peak) = match (tone == LampTone::Red, sheen_mode) {
                (true, SheenMode::Active) => (1.0, 0.910, 0.922, 0.38),
                (true, SheenMode::Waiting) => (1.0, 0.910, 0.922, 0.32),
                (false, SheenMode::Active) => (1.0, 0.973, 0.878, 0.34),
                (false, SheenMode::Waiting) => (1.0, 0.973, 0.878, 0.28),
                (_, SheenMode::None) => (1.0, 0.973, 0.878, 0.0),
            };
            let sheen = cairo::LinearGradient::new(
                sx - bw * nx,
                h * 0.5 - bw * ny,
                sx + bw * nx,
                h * 0.5 + bw * ny,
            );
            sheen.add_color_stop_rgba(0.0, r, g, b, 0.0);
            sheen.add_color_stop_rgba(0.38, r, g, b, peak);
            sheen.add_color_stop_rgba(0.56, r, g, b, peak * 0.25);
            sheen.add_color_stop_rgba(1.0, r, g, b, 0.0);
            let _ = cr.set_source(&sheen);
            let _ = cr.paint();
        }
    }

    // Crisp Option 4 radial ripple: pure 1.8 px ease-out ring, clamped for wide pills.
    if let Some(p) = ripple_progress {
        let e = ease_out_cubic(p);
        let max_r = (w.max(h) * 0.56).clamp(17.5, h * 0.95);
        let r = 2.5 + e * (max_r - 2.5);
        let alpha = (1.0 - p) * 0.95;
        let (rc, ra) = if tone == LampTone::Red {
            (
                if pal.id == PaletteId::Paper {
                    pal.ink.as_str()
                } else {
                    pal.bright.as_str()
                },
                alpha * 0.90,
            )
        } else {
            (tone_hex(tone, pal), alpha)
        };
        cr.arc(w * 0.5, h * 0.5, r, 0.0, 2.0 * PI);
        set_hex(cr, rc, ra);
        cr.set_line_width(1.8);
        let _ = cr.stroke();
    }

    let _ = cr.restore();
}

fn draw_instrument(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let pal = &st.palette;
    let tone = st
        .frame
        .as_ref()
        .map_or(LampTone::Dim, |f| f.tone_for(&st.id));
    let inverted = lamp_highlight_tone(&st.id, st.frame.as_ref()) == Some(LampTone::Red);
    let color = tone_hex(tone, pal);
    let cy = h * 0.5;
    let phase = anim.pulse_phase();
    let flip = anim.flip_offset(&st.id).clamp(-12.0, 12.0);
    let (raw_y, pop_scale) = anim.pop_transform(&st.id);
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
            set_hex(cr, color, 0.22);
            let _ = cr.fill();
        }
        cr.arc(cx, cy, 5.4, 0.0, 2.0 * PI);
        set_hex(cr, if inverted { &pal.ink } else { &pal.well_bg }, 0.9);
        let _ = cr.fill_preserve();
        set_hex(cr, if inverted { &pal.ink } else { &pal.dim }, 0.65);
        cr.set_line_width(1.1);
        let _ = cr.stroke();
        cr.arc(cx, cy, 3.6, 0.0, 2.0 * PI);
        set_hex(cr, color, if active { 1.0 } else { 0.45 });
        let _ = cr.fill();
        return;
    }

    cr.set_line_cap(cairo::LineCap::Round);
    match st.id.as_str() {
        "roundhouse" => {
            let rings = st
                .frame
                .as_ref()
                .and_then(LampFrame::inferred_roundhouse_rings)
                .unwrap_or([0.14, 0.30, 0.22]);
            let cx = w * 0.5;
            let arc_cy = cy + 1.3;
            let calm_colors = [
                (pal.fg.as_str(), 0.65),
                (pal.frost.as_str(), 0.85),
                (pal.blue.as_str(), 0.75),
            ];
            for (idx, (&ratio, &(base_c, base_a))) in
                rings.iter().zip(calm_colors.iter()).enumerate()
            {
                let r = 9.6 - idx as f64 * 3.0;
                cr.arc(cx, arc_cy, r, PI * 0.75, PI * 2.25);
                if inverted {
                    set_hex(cr, &pal.ink, 0.26);
                } else {
                    set_hex(cr, &pal.dim, 0.30);
                }
                cr.set_line_width(2.0);
                let _ = cr.stroke();
                let span = (PI * 1.5) * ratio.clamp(0.05, 1.0);
                let (rc, ra) = if inverted {
                    (pal.ink.as_str(), 0.94)
                } else if tone == LampTone::Red || ratio >= 0.90 {
                    (pal.red.as_str(), 0.95)
                } else if tone == LampTone::Orange || ratio >= 0.80 {
                    (pal.orange.as_str(), 0.95)
                } else if tone == LampTone::Yellow || ratio >= 0.75 {
                    (pal.yellow.as_str(), 0.95)
                } else {
                    (base_c, base_a)
                };
                cr.arc(cx, arc_cy, r, PI * 0.75, PI * 0.75 + span);
                set_hex(cr, rc, ra);
                cr.set_line_width(2.0);
                let _ = cr.stroke();
            }
        }
        "switchyard" => {
            let active_aspect = st
                .frame
                .as_ref()
                .and_then(|f| f.aspect.as_deref())
                .unwrap_or(match tone {
                    LampTone::Red => "red",
                    LampTone::Yellow | LampTone::Orange => "amber",
                    _ => "green",
                });
            let hw = 13.0;
            let hh = 22.0;
            let hx = (w - hw) * 0.5;
            let hy = cy - hh * 0.5;
            rounded_rect(cr, hx, hy, hw, hh, 5.5);
            if inverted {
                set_hex(cr, &pal.ink, 0.92);
                let _ = cr.fill_preserve();
                set_hex(cr, &pal.ink, 0.98);
            } else {
                set_hex(cr, &pal.well_bg, 0.95);
                let _ = cr.fill_preserve();
                set_hex(cr, &pal.dim, 0.65);
            }
            cr.set_line_width(1.1);
            let _ = cr.stroke();
            let lx = w * 0.5;
            for (idx, (name, col)) in [
                ("red", &pal.red),
                ("amber", &pal.yellow),
                ("green", &pal.green),
            ]
            .into_iter()
            .enumerate()
            {
                let ly = hy + 4.4 + idx as f64 * 6.6;
                let lit = active_aspect == name;
                if lit && !inverted && name != "green" {
                    cr.arc(lx, ly, 4.6, 0.0, 2.0 * PI);
                    set_hex(cr, col, 0.26);
                    let _ = cr.fill();
                }
                cr.arc(lx, ly, if lit { 2.7 } else { 1.7 }, 0.0, 2.0 * PI);
                let alpha = if lit {
                    if name == "green" && tone == LampTone::Green {
                        0.78
                    } else {
                        1.0
                    }
                } else {
                    0.18
                };
                set_hex(cr, col, alpha);
                let _ = cr.fill();
            }
        }
        "broker" => {
            let cx = w * 0.5;
            let fill = st
                .frame
                .as_ref()
                .and_then(|f| {
                    f.grants
                        .first()
                        .copied()
                        .or(f.ring)
                        .or_else(|| f.percentage.map(|p| p / 100.0))
                })
                .unwrap_or(0.0);
            cr.arc(cx, cy, 9.0, 0.0, 2.0 * PI);
            set_hex(
                cr,
                if inverted { &pal.ink } else { &pal.dim },
                if inverted { 0.26 } else { 0.32 },
            );
            cr.set_line_width(2.2);
            let _ = cr.stroke();
            if fill > 0.01 {
                cr.arc(
                    cx,
                    cy,
                    9.0,
                    -PI / 2.0,
                    -PI / 2.0 + 2.0 * PI * fill.clamp(0.0, 1.0),
                );
                set_hex(
                    cr,
                    if inverted { &pal.ink } else { &pal.frost },
                    if inverted { 0.94 } else { 0.95 },
                );
                cr.set_line_width(2.2);
                let _ = cr.stroke();
            }
            let asking = st
                .frame
                .as_ref()
                .is_some_and(|f| f.asking || f.has_class("asking"));
            cr.arc(cx, cy, 3.0, 0.0, 2.0 * PI);
            set_hex(
                cr,
                if inverted {
                    &pal.ink
                } else if asking {
                    &pal.yellow
                } else if tone == LampTone::Dim {
                    &pal.fg
                } else {
                    color
                },
                if inverted {
                    0.94
                } else if asking {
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
            if logbook_active(st.frame.as_ref()) {
                let rec = st
                    .frame
                    .as_ref()
                    .is_some_and(|f| f.has_class("recording") || f.has_class("dictating"));
                let bar_w = 2.8;
                let step = 4.5;
                let x0 = (w - 20.8) * 0.5;
                for i in 0..5 {
                    let lv = st
                        .frame
                        .as_ref()
                        .and_then(|f| f.levels.get(i).copied())
                        .unwrap_or_else(|| {
                            if rec {
                                0.35 + 0.55 * ((phase + i as f64 * 0.9).sin() * 0.5 + 0.5)
                            } else {
                                0.28 + 0.25 * (i % 2) as f64
                            }
                        });
                    let bh = (lv.clamp(0.18, 1.0) * 20.0).max(4.0);
                    rounded_rect(cr, x0 + i as f64 * step, cy - bh * 0.5, bar_w, bh, 1.3);
                    let col = if inverted {
                        &pal.ink
                    } else if rec {
                        &pal.red
                    } else {
                        &pal.frost
                    };
                    set_hex(cr, col, 0.95);
                    let _ = cr.fill();
                }
            } else {
                // Crisp centered idle microphone glyph inside fixed 22 px slot.
                let cx = w * 0.5;
                set_hex(cr, &pal.dim, 0.85);
                cr.set_line_width(1.6);
                rounded_rect(cr, cx - 3.2, cy - 8.0, 6.4, 9.8, 3.2);
                let _ = cr.stroke();
                cr.new_sub_path();
                cr.arc(cx, cy - 0.8, 6.0, 0.0, PI);
                let _ = cr.stroke();
                cr.move_to(cx, cy + 5.2);
                cr.line_to(cx, cy + 8.2);
                let _ = cr.stroke();
                cr.move_to(cx - 3.2, cy + 8.2);
                cr.line_to(cx + 3.2, cy + 8.2);
                let _ = cr.stroke();
            }
        }
        "tender" => {
            let tanks = st
                .frame
                .as_ref()
                .map(LampFrame::inferred_tender_tanks)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| {
                    vec![
                        gantry_core::protocol::Tank {
                            label: "AG".into(),
                            fill: 0.8,
                            status: None,
                        },
                        gantry_core::protocol::Tank {
                            label: "EL".into(),
                            fill: 0.2,
                            status: None,
                        },
                        gantry_core::protocol::Tank {
                            label: "SU".into(),
                            fill: 0.85,
                            status: None,
                        },
                        gantry_core::protocol::Tank {
                            label: "ME".into(),
                            fill: 0.15,
                            status: None,
                        },
                    ]
                });
            let tank_w = 4.0;
            let step = 5.6;
            let x0 = (w - 20.8) * 0.5;
            let tank_h = 19.0;
            let y0 = cy - 9.5;
            for (i, tank) in tanks.iter().take(4).enumerate() {
                let bx = x0 + i as f64 * step;
                rounded_rect(cr, bx, y0, tank_w, tank_h, 1.4);
                if inverted {
                    set_hex(cr, &pal.ink, 0.26);
                } else {
                    set_hex(cr, &pal.dim, 0.28);
                }
                let _ = cr.fill();
                let fh = (tank_h * tank.fill.clamp(0.08, 1.0)).max(3.0);
                let (c, a) = if inverted {
                    (&pal.ink, 0.94)
                } else if tank.fill < 0.08 {
                    (&pal.red, 0.95)
                } else if tank.fill < 0.25 {
                    (&pal.yellow, 0.95)
                } else {
                    (&pal.fg, 0.62)
                };
                rounded_rect(cr, bx, y0 + tank_h - fh, tank_w, fh, 1.4);
                set_hex(cr, c, a);
                let _ = cr.fill();
            }
        }
        "points" => {
            let vol = st
                .frame
                .as_ref()
                .and_then(LampFrame::inferred_points_vol)
                .unwrap_or(0.5)
                .clamp(0.0, 1.0);
            let muted = st
                .frame
                .as_ref()
                .is_some_and(|f| f.has_class("muted") || f.has_class("warn"));
            let track_x = 1.0;
            let track_w = (w - 2.0).max(8.0);
            rounded_rect(cr, track_x, cy - 2.5, track_w, 5.0, 2.5);
            if inverted {
                set_hex(cr, &pal.ink, 0.26);
            } else {
                set_hex(cr, &pal.dim, 0.30);
            }
            let _ = cr.fill();
            let fw = (track_w * vol).max(3.0);
            rounded_rect(cr, track_x, cy - 2.5, fw, 5.0, 2.5);
            set_hex(
                cr,
                if inverted {
                    &pal.ink
                } else if muted {
                    &pal.yellow
                } else {
                    &pal.frost
                },
                if inverted { 0.85 } else { 0.92 },
            );
            let _ = cr.fill();
            let knob_r = 3.5;
            let knob_x = (track_x + fw).clamp(track_x + knob_r, w - 1.0 - knob_r);
            cr.arc(knob_x, cy, knob_r, 0.0, 2.0 * PI);
            set_hex(
                cr,
                if inverted {
                    &pal.ink
                } else if muted {
                    &pal.yellow
                } else {
                    &pal.bright
                },
                1.0,
            );
            let _ = cr.fill();
        }
        "coupler" => {
            let bat = st
                .frame
                .as_ref()
                .and_then(LampFrame::inferred_coupler_bat)
                .unwrap_or(0.8);
            let lights_on = st
                .frame
                .as_ref()
                .is_some_and(LampFrame::inferred_coupler_lights_on);
            let outline = if inverted { &pal.ink } else { &pal.dim };
            rounded_rect(cr, 1.2, cy - 5.5, 16.8, 11.0, 2.3);
            set_hex(cr, outline, if inverted { 0.94 } else { 0.78 });
            cr.set_line_width(1.4);
            let _ = cr.stroke();
            rounded_rect(cr, 19.0, cy - 2.5, 2.0, 5.0, 0.8);
            set_hex(cr, outline, if inverted { 0.94 } else { 0.78 });
            let _ = cr.fill();
            let (bc, ba) = if inverted {
                (&pal.ink, 0.94)
            } else if bat < 0.15 {
                (&pal.red, 0.95)
            } else if bat < 0.30 {
                (&pal.yellow, 0.95)
            } else {
                (&pal.fg, 0.72)
            };
            let bw = (12.8 * bat.clamp(0.08, 1.0)).max(2.4);
            rounded_rect(cr, 3.2, cy - 3.5, bw, 7.0, 1.2);
            set_hex(cr, bc, ba);
            let _ = cr.fill();
            if lights_on {
                cr.arc(18.6, cy - 5.8, 3.1, 0.0, 2.0 * PI);
                set_hex(cr, if inverted { &pal.red } else { &pal.well_bg }, 0.95);
                let _ = cr.fill();
                cr.arc(18.6, cy - 5.8, 2.1, 0.0, 2.0 * PI);
                set_hex(cr, if inverted { &pal.ink } else { &pal.yellow }, 0.98);
                let _ = cr.fill();
            }
        }
        _ => {}
    }
}

fn draw_chrome_overlay(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, _anim: &AnimClock) {
    let pal = &st.palette;

    // Continuous Tannoy progress underline matching playing/paused tone.
    if st.id == "tannoy"
        && let Some(p) = st.frame.as_ref().and_then(LampFrame::inferred_progress)
    {
        let playing = st.frame.as_ref().is_some_and(|f| f.has_class("playing"));
        let bw = (w - 12.0).max(4.0);
        let y = h - 3.0;
        rounded_rect(cr, 6.0, y, bw, 2.2, 1.1);
        set_hex(cr, &pal.dim, 0.35);
        let _ = cr.fill();
        rounded_rect(cr, 6.0, y, (bw * p).max(2.0), 2.2, 1.1);
        set_hex(
            cr,
            if playing { &pal.yellow } else { &pal.dim },
            if playing { 0.95 } else { 0.75 },
        );
        let _ = cr.fill();
    }

    // Micro Timetable day-strip ribbon underline.
    if st.id == "timetable"
        && let Some(strip) = st.frame.as_ref().and_then(|f| f.strip.as_ref())
    {
        let bw = (w - 10.0).max(8.0);
        let y = h - 2.0;
        rounded_rect(cr, 5.0, y, bw, 1.8, 0.9);
        set_hex(cr, &pal.dim, 0.25);
        let _ = cr.fill();
        for [a, b] in &strip.events {
            let x0 = 5.0 + a.clamp(0.0, 1.0) * bw;
            let x1 = 5.0 + b.clamp(0.0, 1.0) * bw;
            rounded_rect(cr, x0, y, (x1 - x0).max(2.0), 1.8, 0.9);
            set_hex(cr, &pal.purple, 0.85);
            let _ = cr.fill();
        }
        if let Some([a, b]) = strip.next {
            let x0 = 5.0 + a.clamp(0.0, 1.0) * bw;
            let x1 = 5.0 + b.clamp(0.0, 1.0) * bw;
            rounded_rect(cr, x0, y, (x1 - x0).max(2.0), 1.8, 0.9);
            set_hex(cr, &pal.yellow, 0.95);
            let _ = cr.fill();
        }
        let nx = 5.0 + strip.now.clamp(0.0, 1.0) * bw;
        cr.arc(nx, y + 0.9, 1.8, 0.0, 2.0 * PI);
        set_hex(cr, &pal.bright, 1.0);
        let _ = cr.fill();
    }

    // Micro Logbook mark-tick strip along the bottom edge while recording.
    if st.id == "logbook"
        && let Some(f) = st.frame.as_ref()
        && f.has_class("recording")
        && !f.marks.is_empty()
    {
        let bw = (w - 10.0).max(6.0);
        let y = h - 4.8;
        rounded_rect(cr, 5.0, y, bw, 2.0, 1.0);
        set_hex(cr, &pal.ink, 0.28);
        let _ = cr.fill();
        for &m in &f.marks {
            let tx = 5.0 + m.clamp(0.0, 1.0) * bw;
            rounded_rect(cr, (tx - 1.2).max(5.0), y - 0.3, 2.4, 2.6, 1.0);
            set_hex(cr, &pal.yellow, 0.96);
            let _ = cr.fill();
        }
    }
}

fn draw_action_icon(
    cr: &cairo::Context,
    w: f64,
    h: f64,
    icon: &str,
    pal: &Palette,
    red_tone: bool,
) {
    let col = if red_tone { &pal.red } else { &pal.fg };
    set_hex(cr, col, 0.95);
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

fn parse_rgb(s: &str) -> (f64, f64, f64) {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix('#')
        && hex.len() == 6
    {
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(200) as f64 / 255.0;
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(200) as f64 / 255.0;
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(200) as f64 / 255.0;
        return (r, g, b);
    }
    if let Some(inner) = t.strip_prefix("rgba(").and_then(|x| x.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() == 4 {
            let r = parts[0].trim().parse::<f64>().unwrap_or(129.0) / 255.0;
            let g = parts[1].trim().parse::<f64>().unwrap_or(161.0) / 255.0;
            let b = parts[2].trim().parse::<f64>().unwrap_or(193.0) / 255.0;
            return (r, g, b);
        }
    }
    (0.53, 0.75, 0.82)
}

fn set_hex(cr: &cairo::Context, s: &str, alpha_mul: f64) {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix('#')
        && hex.len() == 6
    {
        let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(200) as f64 / 255.0;
        let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(200) as f64 / 255.0;
        let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(200) as f64 / 255.0;
        cr.set_source_rgba(r, g, b, alpha_mul);
        return;
    }
    if let Some(inner) = t.strip_prefix("rgba(").and_then(|x| x.strip_suffix(')')) {
        let parts: Vec<&str> = inner.split(',').collect();
        if parts.len() == 4 {
            let r = parts[0].trim().parse::<f64>().unwrap_or(129.0) / 255.0;
            let g = parts[1].trim().parse::<f64>().unwrap_or(161.0) / 255.0;
            let b = parts[2].trim().parse::<f64>().unwrap_or(193.0) / 255.0;
            let a = parts[3].trim().parse::<f64>().unwrap_or(0.5);
            cr.set_source_rgba(r, g, b, a * alpha_mul);
            return;
        }
    }
    cr.set_source_rgba(0.53, 0.75, 0.82, alpha_mul);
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

        for id in ["broker", "roundhouse", "tender", "switchyard"] {
            let f = frame("● 2", "frost");
            assert_eq!(
                instrument_label(id, &cfg, Some(&f), true, true),
                Some(("2".into(), false))
            );
            assert_eq!(instrument_label(id, &cfg, Some(&f), true, false), None);
        }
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

        // Non-badge labels stay untouched when show_value is false.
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

        // Waybar classic style also hides 2-token icon+badge labels when show_value is false.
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
}
