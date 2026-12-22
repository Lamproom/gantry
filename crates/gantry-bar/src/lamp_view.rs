//! Reusable micro-instrument lamp widget supporting 3 full-bar styles:
//! `instruments` (native Cairo gauges/meters), `waybar` (classic glyph + text),
//! and `fresnel` (compact glowing railway signal lenses).
//!
//! Updates **in-place** without destroying GTK widgets on every frame, keeps
//! cover art textures cached by path, validates Pango markup before applying it,
//! and overlays Fresnel urgency bloom + continuous progress underlines.

use crate::anim::AnimClock;
use crate::peek::{PeekHandle, attach_hover_peek};
use gantry_core::config::{LampConfig, LampStyle};
use gantry_core::protocol::{LampFrame, LampTone};
use gantry_core::theme::Palette;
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
    bar_height: i32,
    show_value: bool,
    overflow_max_chars: Option<i32>,
}

#[derive(Clone)]
pub struct LampWidget {
    overlay: gtk::Overlay,
    btn: gtk::Button,
    canvas: gtk::DrawingArea,
    art: gtk::DrawingArea,
    label: gtk::Label,
    chrome: gtk::DrawingArea,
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
        bar_height: i32,
        show_value: bool,
        anim: AnimClock,
    ) -> Self {
        let overlay = gtk::Overlay::new();
        overlay.set_valign(gtk::Align::Center);

        let btn = gtk::Button::new();
        btn.add_css_class("gantry-mod");
        btn.set_valign(gtk::Align::Center);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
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
        btn.set_child(Some(&row));

        let chrome = gtk::DrawingArea::new();
        chrome.set_can_target(false);
        chrome.set_hexpand(true);
        chrome.set_vexpand(true);

        overlay.set_child(Some(&btn));
        overlay.add_overlay(&chrome);

        let peek = attach_hover_peek(&btn, id.clone(), lcfg.clone(), frame.clone());
        let state = Rc::new(RefCell::new(LampViewState {
            id,
            lcfg,
            frame,
            palette,
            style,
            bar_height,
            show_value,
            overflow_max_chars: None,
        }));

        let cached_art: Rc<RefCell<Option<(PathBuf, cairo::ImageSurface)>>> =
            Rc::new(RefCell::new(None));
        let lw = Self {
            overlay,
            btn,
            canvas,
            art,
            label,
            chrome,
            state,
            cached_art,
            peek,
            anim,
        };

        let st_canvas = Rc::clone(&lw.state);
        let anim_canvas = lw.anim.clone();
        lw.canvas.set_draw_func(move |_, cr, w, h| {
            let st = st_canvas.borrow();
            draw_instrument(cr, w as f64, h as f64, &st, &anim_canvas);
        });

        let st_art = Rc::clone(&lw.state);
        let cache_art = Rc::clone(&lw.cached_art);
        lw.art.set_draw_func(move |_, cr, w, h| {
            let pal = st_art.borrow().palette.clone();
            let cache = cache_art.borrow();
            if let Some((_, surf)) = cache.as_ref() {
                draw_cover_art(cr, w as f64, h as f64, surf, &pal);
            }
        });

        let st_chrome = Rc::clone(&lw.state);
        let anim_chrome = lw.anim.clone();
        lw.chrome.set_draw_func(move |_, cr, w, h| {
            let st = st_chrome.borrow();
            draw_chrome_overlay(cr, w as f64, h as f64, &st, &anim_chrome);
        });

        lw.anim.register_target(&lw.canvas);
        lw.anim.register_target(&lw.chrome);
        lw.sync_visuals();
        lw
    }

    pub fn widget(&self) -> gtk::Widget {
        self.overlay.clone().upcast()
    }

    pub fn button(&self) -> &gtk::Button {
        &self.btn
    }

    pub fn update(
        &self,
        frame: Option<LampFrame>,
        palette: &Palette,
        style: LampStyle,
        bar_height: i32,
        show_value: bool,
    ) {
        self.peek.update(frame.clone());
        {
            let mut st = self.state.borrow_mut();
            st.frame = frame;
            st.palette = palette.clone();
            st.style = style;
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
        self.anim.register_target(&self.canvas);
        self.anim.register_target(&self.chrome);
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
        ] {
            self.btn.remove_css_class(cls);
        }
        let tone = frame.as_ref().map_or(LampTone::Dim, |f| f.tone_for(&id));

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
        match label_spec {
            Some((txt, allow_markup)) if !txt.is_empty() => {
                let plain = LampFrame::strip_pango(&txt);
                let trimmed = plain.trim();
                has_alnum_label = trimmed.chars().any(char::is_alphanumeric);
                is_icon_only = !has_alnum_label && trimmed.chars().count() <= 2;
                if allow_markup && gtk::pango::parse_markup(&txt, '\0').is_ok() {
                    self.label.set_markup(&txt);
                } else {
                    self.label.set_use_markup(false);
                    self.label.set_text(&plain);
                }
                self.label.set_visible(true);
                self.apply_max_chars();
            }
            _ => {
                self.label.set_visible(false);
            }
        }
        if is_icon_only {
            self.label.add_css_class("gantry-icon");
        } else {
            self.label.remove_css_class("gantry-icon");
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
        if !keep_fg && frame.is_some() {
            self.btn.add_css_class(tone.css_class());
        } else if frame.is_none() && id == "power" {
            self.btn.add_css_class("tone-dim");
        }

        self.canvas.queue_draw();
        self.chrome.queue_draw();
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

fn draw_cover_art(cr: &cairo::Context, w: f64, h: f64, surf: &cairo::ImageSurface, pal: &Palette) {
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
}

pub fn lamp_needs_pulse(id: &str, frame: &LampFrame) -> bool {
    match id {
        "switchyard" => frame.has_class("building") || frame.has_class("queued"),
        "logbook" => frame.has_class("recording") || frame.has_class("dictating"),
        "broker" => frame.asking || frame.has_class("asking"),
        "tannoy" => frame.has_class("playing"),
        _ => frame.has_class("alarm") || frame.has_class("critical"),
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

fn instrument_width(id: &str, frame: Option<&LampFrame>) -> i32 {
    match id {
        "roundhouse" => 30,
        "switchyard" => {
            if frame.is_some_and(|f| f.has_class("building") || !f.steps.is_empty()) {
                38
            } else {
                20
            }
        }
        "broker" => 24,
        "logbook" if logbook_active(frame) => 28,
        "logbook" => 0,
        "tender" => 30,
        "points" => 34,
        "coupler" => {
            if frame.is_some_and(LampFrame::inferred_coupler_lights_on) {
                38
            } else {
                28
            }
        }
        "tannoy" if frame.is_some_and(|f| f.has_class("playing")) => 20,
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
        return Some((
            format!("{glyph} {}", clamp_text(&alnum.join(" "), Some(16))),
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
            if logbook_active(Some(f)) {
                show_value
                    .then(|| f.inferred_count_badge())
                    .flatten()
                    .map(|b| (b, false))
            } else {
                Some(("\u{f130}".into(), false))
            }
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

fn draw_instrument(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let pal = &st.palette;
    let tone = st
        .frame
        .as_ref()
        .map_or(LampTone::Dim, |f| f.tone_for(&st.id));
    let color = tone_hex(tone, pal);
    let cy = h * 0.5;
    let phase = anim.pulse_phase();
    let flip = anim.flip_offset(&st.id).clamp(-12.0, 12.0);
    let nudge = anim.nudge_offset(&st.id);
    if flip.abs() > 0.05 || nudge.abs() > 0.05 {
        cr.translate(flip, nudge);
    }

    if st.style == LampStyle::Fresnel {
        let cx = w * 0.5;
        let active = tone != LampTone::Dim;
        if active {
            cr.arc(cx, cy, 8.0, 0.0, 2.0 * PI);
            set_hex(cr, color, 0.22);
            let _ = cr.fill();
        }
        cr.arc(cx, cy, 5.4, 0.0, 2.0 * PI);
        set_hex(cr, &pal.well_bg, 0.9);
        let _ = cr.fill_preserve();
        set_hex(cr, &pal.dim, 0.65);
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
            let calm_colors = [
                (pal.fg.as_str(), 0.65),
                (pal.frost.as_str(), 0.85),
                (pal.blue.as_str(), 0.75),
            ];
            for (idx, (&ratio, &(base_c, base_a))) in
                rings.iter().zip(calm_colors.iter()).enumerate()
            {
                let r = 11.2 - idx as f64 * 3.35;
                cr.arc(cx, cy, r, -PI * 0.75, PI * 0.75);
                set_hex(cr, &pal.dim, 0.30);
                cr.set_line_width(2.2);
                let _ = cr.stroke();
                let span = (PI * 1.5) * ratio.clamp(0.05, 1.0);
                let (rc, ra) = if tone == LampTone::Red || ratio >= 0.90 {
                    (pal.red.as_str(), 0.95)
                } else if tone == LampTone::Orange || ratio >= 0.80 {
                    (pal.orange.as_str(), 0.95)
                } else if tone == LampTone::Yellow || ratio >= 0.75 {
                    (pal.yellow.as_str(), 0.95)
                } else {
                    (base_c, base_a)
                };
                cr.arc(cx, cy, r, -PI * 0.75, -PI * 0.75 + span);
                set_hex(cr, rc, ra);
                cr.set_line_width(2.2);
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
            let building = st
                .frame
                .as_ref()
                .is_some_and(|f| f.has_class("building") || !f.steps.is_empty());
            let hx = if building { 3.0 } else { (w - 14.0) * 0.5 };
            let hy = cy - 12.0;
            rounded_rect(cr, hx, hy, 14.0, 24.0, 6.0);
            set_hex(cr, &pal.well_bg, 0.95);
            let _ = cr.fill_preserve();
            set_hex(cr, &pal.dim, 0.65);
            cr.set_line_width(1.1);
            let _ = cr.stroke();
            for (idx, (name, col)) in [
                ("red", &pal.red),
                ("amber", &pal.yellow),
                ("green", &pal.green),
            ]
            .into_iter()
            .enumerate()
            {
                let ly = hy + 4.8 + idx as f64 * 7.2;
                let lit = active_aspect == name;
                cr.arc(hx + 7.0, ly, if lit { 3.0 } else { 1.9 }, 0.0, 2.0 * PI);
                let alpha = if lit {
                    if name == "green" && !building {
                        0.70
                    } else {
                        0.74 + 0.26 * (phase.sin() * 0.5 + 0.5)
                    }
                } else {
                    0.18
                };
                set_hex(cr, col, alpha);
                let _ = cr.fill();
            }
            if building && let Some(f) = &st.frame {
                let bars: &[f64] = if f.steps.is_empty() {
                    &[0.8, 0.55, 0.35]
                } else {
                    &f.steps
                };
                for (i, v) in bars.iter().take(4).enumerate() {
                    let bh = (16.0 * v.clamp(0.18, 1.0)).max(3.0);
                    rounded_rect(cr, 20.5 + i as f64 * 4.4, cy + 8.0 - bh, 3.2, bh, 1.2);
                    set_hex(cr, &pal.yellow, 0.92);
                    let _ = cr.fill();
                }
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
            cr.arc(cx, cy, 9.5, 0.0, 2.0 * PI);
            set_hex(cr, &pal.dim, 0.32);
            cr.set_line_width(2.4);
            let _ = cr.stroke();
            if fill > 0.01 {
                cr.arc(
                    cx,
                    cy,
                    9.5,
                    -PI / 2.0,
                    -PI / 2.0 + 2.0 * PI * fill.clamp(0.0, 1.0),
                );
                set_hex(cr, &pal.frost, 0.95);
                cr.set_line_width(2.4);
                let _ = cr.stroke();
            }
            let asking = st
                .frame
                .as_ref()
                .is_some_and(|f| f.asking || f.has_class("asking"));
            cr.arc(cx, cy, 3.2, 0.0, 2.0 * PI);
            set_hex(
                cr,
                if asking {
                    &pal.yellow
                } else if tone == LampTone::Dim {
                    &pal.fg
                } else {
                    color
                },
                if asking {
                    0.55 + 0.45 * (phase.sin() * 0.5 + 0.5)
                } else if tone == LampTone::Dim {
                    0.65
                } else {
                    0.92
                },
            );
            let _ = cr.fill();
        }
        "logbook" => {
            let rec = st
                .frame
                .as_ref()
                .is_some_and(|f| f.has_class("recording") || f.has_class("dictating"));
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
                let bh = (lv.clamp(0.18, 1.0) * 22.0).max(4.0);
                rounded_rect(cr, 1.8 + i as f64 * 5.2, cy - bh * 0.5, 3.4, bh, 1.4);
                set_hex(cr, if rec { &pal.red } else { &pal.frost }, 0.95);
                let _ = cr.fill();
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
            for (i, tank) in tanks.iter().take(4).enumerate() {
                let bx = 2.4 + i as f64 * 6.8;
                rounded_rect(cr, bx, cy - 10.0, 4.8, 20.0, 1.5);
                set_hex(cr, &pal.dim, 0.28);
                let _ = cr.fill();
                let fh = (20.0 * tank.fill.clamp(0.08, 1.0)).max(3.0);
                let (c, a) = if tank.fill < 0.08 {
                    (&pal.red, 0.95)
                } else if tank.fill < 0.25 {
                    (&pal.yellow, 0.95)
                } else {
                    (&pal.fg, 0.62)
                };
                rounded_rect(cr, bx, cy + 10.0 - fh, 4.8, fh, 1.5);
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
            let track_x = 2.0;
            let track_w = (w - 4.0).max(8.0);
            rounded_rect(cr, track_x, cy - 2.6, track_w, 5.2, 2.6);
            set_hex(cr, &pal.dim, 0.30);
            let _ = cr.fill();
            let fw = (track_w * vol).max(3.0);
            rounded_rect(cr, track_x, cy - 2.6, fw, 5.2, 2.6);
            set_hex(cr, if muted { &pal.yellow } else { &pal.frost }, 0.92);
            let _ = cr.fill();
            let knob_r = 3.6;
            let knob_x = (track_x + fw).clamp(track_x + knob_r, w - 2.0 - knob_r);
            cr.arc(knob_x, cy, knob_r, 0.0, 2.0 * PI);
            set_hex(cr, if muted { &pal.yellow } else { &pal.bright }, 1.0);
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
            rounded_rect(cr, 2.0, cy - 6.0, 21.0, 12.0, 2.5);
            set_hex(cr, &pal.dim, 0.78);
            cr.set_line_width(1.4);
            let _ = cr.stroke();
            rounded_rect(cr, 23.6, cy - 2.75, 2.2, 5.5, 0.8);
            set_hex(cr, &pal.dim, 0.78);
            let _ = cr.fill();
            let (bc, ba) = if bat < 0.15 {
                (&pal.red, 0.95)
            } else if bat < 0.30 {
                (&pal.yellow, 0.95)
            } else {
                (&pal.fg, 0.72)
            };
            let bw = (17.0 * bat.clamp(0.08, 1.0)).max(2.5);
            rounded_rect(cr, 4.0, cy - 4.0, bw, 8.0, 1.4);
            set_hex(cr, bc, ba);
            let _ = cr.fill();
            if lights_on {
                cr.arc(32.5, cy, 3.2, 0.0, 2.0 * PI);
                set_hex(cr, &pal.yellow, 0.95);
                let _ = cr.fill();
            }
        }
        "tannoy" => {
            for i in 0..3 {
                let lv = 0.25 + 0.7 * ((phase * 1.6 + i as f64 * 1.2).sin() * 0.5 + 0.5);
                let bh = (lv * 18.0).max(3.5);
                rounded_rect(cr, 2.0 + i as f64 * 5.6, cy + 9.0 - bh, 3.6, bh, 1.3);
                set_hex(cr, &pal.yellow, 0.95);
                let _ = cr.fill();
            }
        }
        _ => {}
    }
}

fn draw_chrome_overlay(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let pal = &st.palette;
    let tone = st
        .frame
        .as_ref()
        .map_or(LampTone::Dim, |f| f.tone_for(&st.id));
    let bloom = anim.bloom_alpha(&st.id);
    if bloom > 0.01 {
        rounded_rect(cr, 1.0, 2.0, (w - 2.0).max(2.0), (h - 4.0).max(2.0), 7.0);
        set_hex(cr, tone_hex(tone, pal), bloom * 0.55);
        cr.set_line_width(1.6);
        let _ = cr.stroke();
    }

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
            Some(("\u{f075f} Desk muted".into(), false))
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
            instrument_label("logbook", &cfg, Some(&idle), false, false),
            Some(("\u{f130}".into(), false))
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
}
