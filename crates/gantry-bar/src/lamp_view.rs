//! Reusable micro-instrument lamp widget supporting 3 full-bar styles:
//! `instruments` (native Cairo gauges/meters), `waybar` (classic glyph + text),
//! and `fresnel` (compact glowing railway signal lenses).
//!
//! Updates **in-place** without destroying GTK widgets on every frame, keeps
//! cover art textures cached by path, validates Pango markup before applying it,
//! and overlays Fresnel urgency bloom + continuous progress underlines.

use crate::anim::AnimClock;
use crate::peek::attach_hover_peek;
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
    peek_updater: Rc<dyn Fn(Option<LampFrame>)>,
    anim: AnimClock,
}

impl LampWidget {
    pub fn new(
        id: String,
        lcfg: LampConfig,
        frame: Option<LampFrame>,
        palette: Palette,
        style: LampStyle,
        bar_height: i32,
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

        let peek_updater = attach_hover_peek(&btn, id.clone(), lcfg.clone(), frame.clone());
        let state = Rc::new(RefCell::new(LampViewState {
            id,
            lcfg,
            frame,
            palette,
            style,
            bar_height,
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
            peek_updater,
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
    ) {
        (self.peek_updater)(frame.clone());
        {
            let mut st = self.state.borrow_mut();
            st.frame = frame;
            st.palette = palette.clone();
            st.style = style;
            st.bar_height = bar_height;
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

    pub fn re_register_anim(&self) {
        self.anim.register_target(&self.canvas);
        self.anim.register_target(&self.chrome);
    }

    fn sync_visuals(&self) {
        let (id, lcfg, frame, style) = {
            let st = self.state.borrow();
            (st.id.clone(), st.lcfg.clone(), st.frame.clone(), st.style)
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
        if let Some(f) = &frame {
            self.btn.add_css_class(f.tone().css_class());
            if !f.tooltip.is_empty() {
                self.btn
                    .set_tooltip_text(Some(&LampFrame::strip_pango(&f.tooltip)));
            }
        } else if let Some(tt) = &lcfg.tooltip {
            self.btn.set_tooltip_text(Some(tt));
        } else {
            self.btn.set_tooltip_text(Some(&id));
        }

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
            self.art.set_visible(false);
        }

        // Determine micro-instrument canvas width + visible label per style.
        let canvas_w = match style {
            LampStyle::Fresnel => 14,
            LampStyle::Waybar => 0,
            LampStyle::Instruments => instrument_width(&id, frame.as_ref()),
        };

        if canvas_w > 0 {
            self.canvas.set_content_width(canvas_w);
            self.canvas.set_content_height(22);
            self.canvas.set_visible(true);
        } else {
            self.canvas.set_visible(false);
        }

        let label_spec = match style {
            LampStyle::Fresnel => frame
                .as_ref()
                .and_then(LampFrame::inferred_count_badge)
                .map(|b| (b, false)),
            LampStyle::Waybar => Some(classic_label(&id, &lcfg, frame.as_ref())),
            LampStyle::Instruments => instrument_label(&id, &lcfg, frame.as_ref(), canvas_w > 0),
        };

        match label_spec {
            Some((txt, allow_markup)) if !txt.is_empty() => {
                if allow_markup && gtk::pango::parse_markup(&txt, '\0').is_ok() {
                    self.label.set_markup(&txt);
                } else {
                    self.label.set_use_markup(false);
                    self.label.set_text(&LampFrame::strip_pango(&txt));
                }
                self.label.set_visible(true);
                self.apply_max_chars();
            }
            _ => {
                self.label.set_visible(false);
            }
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
        if w <= 0 || h <= 0 {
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
    set_hex(cr, pal.pill_border, 0.65);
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

fn instrument_width(id: &str, frame: Option<&LampFrame>) -> i32 {
    match id {
        "roundhouse" => 24,
        "switchyard" => {
            if frame.is_some_and(|f| f.has_class("building") || !f.steps.is_empty()) {
                34
            } else {
                24
            }
        }
        "broker" => 20,
        "logbook" => 22,
        "tender" => 24,
        "points" => 28,
        "coupler" => 26,
        "tannoy" if frame.is_some_and(|f| f.has_class("playing")) => 16,
        _ => 0,
    }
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

fn instrument_label(
    id: &str,
    lcfg: &LampConfig,
    frame: Option<&LampFrame>,
    has_canvas: bool,
) -> Option<(String, bool)> {
    let Some(f) = frame else {
        return (!has_canvas).then(|| (lcfg.icon.clone().unwrap_or_else(|| id.to_owned()), false));
    };
    match id {
        "roundhouse" | "broker" | "logbook" | "tender" => {
            let badge = f.inferred_count_badge();
            badge.map(|b| (b, false))
        }
        "switchyard" => f.inferred_count_badge().map(|b| (b, false)),
        "points" => {
            let (_, body) = f.split_icon_and_text();
            let plain = LampFrame::strip_pango(&body);
            // Keep short output name / volume from points bar.
            let compact = plain
                .split_whitespace()
                .filter(|tok| tok.chars().any(char::is_alphanumeric))
                .collect::<Vec<_>>()
                .join(" ");
            (!compact.is_empty()).then_some((clamp_text(&compact, Some(16)), false))
        }
        "coupler" => {
            let bat = f
                .inferred_coupler_bat()
                .map(|b| format!("{}%", (b * 100.0).round() as i32));
            bat.map(|s| (s, false))
        }
        "timetable" => {
            let (_, body) = f.split_icon_and_text();
            if body.contains('<') {
                Some((body, true))
            } else {
                Some((clamp_text(&body, lcfg.max_length), false))
            }
        }
        _ => Some(classic_label(id, lcfg, frame)),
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

fn tone_hex(tone: LampTone, pal: &Palette) -> &'static str {
    match tone {
        LampTone::Dim => pal.dim,
        LampTone::Frost => pal.frost,
        LampTone::Blue => pal.blue,
        LampTone::Green => pal.green,
        LampTone::Yellow => pal.yellow,
        LampTone::Orange => pal.orange,
        LampTone::Red => pal.red,
        LampTone::Purple => pal.purple,
    }
}

fn draw_instrument(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let pal = &st.palette;
    let tone = st.frame.as_ref().map_or(LampTone::Dim, LampFrame::tone);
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
            cr.arc(cx, cy, 6.2, 0.0, 2.0 * PI);
            set_hex(cr, color, 0.22);
            let _ = cr.fill();
        }
        cr.arc(cx, cy, 4.1, 0.0, 2.0 * PI);
        set_hex(cr, pal.well_bg, 0.9);
        let _ = cr.fill_preserve();
        set_hex(cr, pal.dim, 0.65);
        cr.set_line_width(0.9);
        let _ = cr.stroke();
        cr.arc(cx, cy, 2.8, 0.0, 2.0 * PI);
        set_hex(cr, color, if active { 1.0 } else { 0.45 });
        let _ = cr.fill();
        return;
    }

    match st.id.as_str() {
        "roundhouse" => {
            let rings = st
                .frame
                .as_ref()
                .and_then(LampFrame::inferred_roundhouse_rings)
                .unwrap_or([0.14, 0.30, 0.22]);
            let cx = 11.0;
            let colors = [pal.green, pal.frost, pal.orange];
            for (idx, (&ratio, &c)) in rings.iter().zip(colors.iter()).enumerate() {
                let r = 8.5 - idx as f64 * 2.5;
                cr.arc(cx, cy, r, -PI * 0.75, PI * 0.75);
                set_hex(cr, pal.dim, 0.28);
                cr.set_line_width(1.6);
                let _ = cr.stroke();
                let span = (PI * 1.5) * ratio.clamp(0.05, 1.0);
                cr.arc(cx, cy, r, -PI * 0.75, -PI * 0.75 + span);
                set_hex(cr, if tone == LampTone::Red { pal.red } else { c }, 0.95);
                cr.set_line_width(1.6);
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
            let hx = 3.0;
            let hy = cy - 8.5;
            rounded_rect(cr, hx, hy, 10.0, 17.0, 4.5);
            set_hex(cr, pal.well_bg, 0.95);
            let _ = cr.fill_preserve();
            set_hex(cr, pal.dim, 0.65);
            cr.set_line_width(0.8);
            let _ = cr.stroke();
            for (idx, (name, col)) in [
                ("red", pal.red),
                ("amber", pal.yellow),
                ("green", pal.green),
            ]
            .into_iter()
            .enumerate()
            {
                let ly = hy + 3.6 + idx as f64 * 4.9;
                let lit = active_aspect == name;
                cr.arc(hx + 5.0, ly, if lit { 2.0 } else { 1.4 }, 0.0, 2.0 * PI);
                set_hex(
                    cr,
                    col,
                    if lit {
                        0.72 + 0.28 * (phase.sin() * 0.5 + 0.5)
                    } else {
                        0.18
                    },
                );
                let _ = cr.fill();
            }
            if let Some(f) = &st.frame {
                let building = f.has_class("building") || !f.steps.is_empty();
                if building {
                    let bars: &[f64] = if f.steps.is_empty() {
                        &[0.8, 0.55, 0.35]
                    } else {
                        &f.steps
                    };
                    for (i, v) in bars.iter().take(4).enumerate() {
                        let bh = (12.0 * v.clamp(0.18, 1.0)).max(2.0);
                        rounded_rect(cr, 16.5 + i as f64 * 4.0, cy + 6.0 - bh, 2.6, bh, 1.0);
                        set_hex(cr, pal.yellow, 0.9);
                        let _ = cr.fill();
                    }
                } else {
                    // Subtle H/R place status pips.
                    cr.arc(18.0, cy - 3.0, 1.6, 0.0, 2.0 * PI);
                    set_hex(cr, pal.green, 0.75);
                    let _ = cr.fill();
                    cr.arc(18.0, cy + 3.0, 1.6, 0.0, 2.0 * PI);
                    set_hex(cr, pal.frost, 0.75);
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
            cr.arc(cx, cy, 7.0, 0.0, 2.0 * PI);
            set_hex(cr, pal.dim, 0.32);
            cr.set_line_width(2.0);
            let _ = cr.stroke();
            if fill > 0.01 {
                cr.arc(
                    cx,
                    cy,
                    7.0,
                    -PI / 2.0,
                    -PI / 2.0 + 2.0 * PI * fill.clamp(0.0, 1.0),
                );
                set_hex(cr, pal.frost, 0.95);
                cr.set_line_width(2.2);
                let _ = cr.stroke();
            }
            let asking = st
                .frame
                .as_ref()
                .is_some_and(|f| f.asking || f.has_class("asking"));
            cr.arc(cx, cy, 2.4, 0.0, 2.0 * PI);
            set_hex(
                cr,
                if asking { pal.yellow } else { color },
                if asking {
                    0.55 + 0.45 * (phase.sin() * 0.5 + 0.5)
                } else {
                    0.85
                },
            );
            let _ = cr.fill();
        }
        "logbook" => {
            let rec = st
                .frame
                .as_ref()
                .is_some_and(|f| f.has_class("recording") || f.has_class("dictating"));
            let mic = st
                .frame
                .as_ref()
                .is_some_and(|f| f.has_class("mic") || f.has_class("running"));
            for i in 0..5 {
                let lv = st
                    .frame
                    .as_ref()
                    .and_then(|f| f.levels.get(i).copied())
                    .unwrap_or_else(|| {
                        if rec {
                            0.35 + 0.55 * ((phase + i as f64 * 0.9).sin() * 0.5 + 0.5)
                        } else if mic {
                            0.25 + 0.25 * (i % 2) as f64
                        } else {
                            0.18
                        }
                    });
                let bh = (lv.clamp(0.14, 1.0) * 14.0).max(2.0);
                rounded_rect(cr, 2.5 + i as f64 * 3.8, cy - bh * 0.5, 2.3, bh, 1.0);
                set_hex(
                    cr,
                    if rec {
                        pal.red
                    } else if mic {
                        pal.frost
                    } else {
                        pal.dim
                    },
                    if rec || mic { 0.95 } else { 0.55 },
                );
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
                let bx = 2.0 + i as f64 * 5.0;
                rounded_rect(cr, bx, cy - 6.5, 3.6, 13.0, 1.2);
                set_hex(cr, pal.dim, 0.24);
                let _ = cr.fill();
                let fh = (13.0 * tank.fill.clamp(0.08, 1.0)).max(2.0);
                let c = if tank.fill < 0.08 {
                    pal.red
                } else if tank.fill < 0.25 {
                    pal.yellow
                } else {
                    pal.green
                };
                rounded_rect(cr, bx, cy + 6.5 - fh, 3.6, fh, 1.2);
                set_hex(cr, c, 0.92);
                let _ = cr.fill();
            }
        }
        "points" => {
            let vol = st
                .frame
                .as_ref()
                .and_then(LampFrame::inferred_points_vol)
                .unwrap_or(0.5);
            let muted = st
                .frame
                .as_ref()
                .is_some_and(|f| f.has_class("muted") || f.has_class("warn"));
            rounded_rect(cr, 2.0, cy - 2.2, w - 4.0, 4.4, 2.2);
            set_hex(cr, pal.dim, 0.28);
            let _ = cr.fill();
            let fw = ((w - 4.0) * vol.clamp(0.0, 1.0)).max(2.5);
            rounded_rect(cr, 2.0, cy - 2.2, fw, 4.4, 2.2);
            set_hex(cr, if muted { pal.yellow } else { pal.frost }, 0.92);
            let _ = cr.fill();
            cr.arc(2.0 + fw, cy, 3.2, 0.0, 2.0 * PI);
            set_hex(cr, if muted { pal.yellow } else { pal.bright }, 1.0);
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
            rounded_rect(cr, 2.0, cy - 4.5, 16.0, 9.0, 2.0);
            set_hex(cr, pal.dim, 0.72);
            cr.set_line_width(1.0);
            let _ = cr.stroke();
            cr.rectangle(18.5, cy - 2.0, 1.6, 4.0);
            set_hex(cr, pal.dim, 0.72);
            let _ = cr.fill();
            let bc = if bat < 0.15 {
                pal.red
            } else if bat < 0.30 {
                pal.yellow
            } else {
                pal.green
            };
            let bw = (13.0 * bat.clamp(0.08, 1.0)).max(2.0);
            rounded_rect(cr, 3.5, cy - 3.0, bw, 6.0, 1.0);
            set_hex(cr, bc, 0.92);
            let _ = cr.fill();
            if lights_on {
                cr.arc(22.8, cy, 2.4, 0.0, 2.0 * PI);
                set_hex(cr, pal.yellow, 0.95);
                let _ = cr.fill();
            }
        }
        "tannoy" => {
            for i in 0..3 {
                let lv = 0.25 + 0.7 * ((phase * 1.6 + i as f64 * 1.2).sin() * 0.5 + 0.5);
                let bh = (lv * 13.0).max(2.0);
                rounded_rect(cr, 2.0 + i as f64 * 4.2, cy + 6.5 - bh, 2.6, bh, 1.0);
                set_hex(cr, pal.frost, 0.92);
                let _ = cr.fill();
            }
        }
        _ => {}
    }
}

fn draw_chrome_overlay(cr: &cairo::Context, w: f64, h: f64, st: &LampViewState, anim: &AnimClock) {
    let pal = &st.palette;
    let tone = st.frame.as_ref().map_or(LampTone::Dim, LampFrame::tone);
    let bloom = anim.bloom_alpha(&st.id);
    if bloom > 0.01 {
        rounded_rect(cr, 1.0, 2.0, (w - 2.0).max(2.0), (h - 4.0).max(2.0), 7.0);
        set_hex(cr, tone_hex(tone, pal), bloom * 0.55);
        cr.set_line_width(1.6);
        let _ = cr.stroke();
    }

    // Continuous Tannoy progress underline (replaces 100-class CSS sheet).
    if st.id == "tannoy"
        && let Some(p) = st.frame.as_ref().and_then(LampFrame::inferred_progress)
    {
        let bw = (w - 10.0).max(4.0);
        let y = h - 2.0;
        rounded_rect(cr, 5.0, y, bw, 1.8, 0.9);
        set_hex(cr, pal.dim, 0.35);
        let _ = cr.fill();
        rounded_rect(cr, 5.0, y, (bw * p).max(2.0), 1.8, 0.9);
        set_hex(cr, pal.frost, 0.95);
        let _ = cr.fill();
    }

    // Micro Timetable day-strip ribbon underline.
    if st.id == "timetable"
        && let Some(strip) = st.frame.as_ref().and_then(|f| f.strip.as_ref())
    {
        let bw = (w - 10.0).max(8.0);
        let y = h - 2.0;
        rounded_rect(cr, 5.0, y, bw, 1.8, 0.9);
        set_hex(cr, pal.dim, 0.25);
        let _ = cr.fill();
        for [a, b] in &strip.events {
            let x0 = 5.0 + a.clamp(0.0, 1.0) * bw;
            let x1 = 5.0 + b.clamp(0.0, 1.0) * bw;
            rounded_rect(cr, x0, y, (x1 - x0).max(2.0), 1.8, 0.9);
            set_hex(cr, pal.purple, 0.85);
            let _ = cr.fill();
        }
        if let Some([a, b]) = strip.next {
            let x0 = 5.0 + a.clamp(0.0, 1.0) * bw;
            let x1 = 5.0 + b.clamp(0.0, 1.0) * bw;
            rounded_rect(cr, x0, y, (x1 - x0).max(2.0), 1.8, 0.9);
            set_hex(cr, pal.yellow, 0.95);
            let _ = cr.fill();
        }
        let nx = 5.0 + strip.now.clamp(0.0, 1.0) * bw;
        cr.arc(nx, y + 0.9, 1.8, 0.0, 2.0 * PI);
        set_hex(cr, pal.bright, 1.0);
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
