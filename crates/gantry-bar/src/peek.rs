//! Structured GTK4 hover-peek popovers replacing static GTK3 tooltip text.
//!
//! Opens after a 260 ms pointer hover delay without stealing keyboard focus,
//! displays a lamp header + tone dot, safe Pango body, inline mini progress
//! bars for metric readings, and a footer row of action keybind chips.

use gantry_core::config::LampConfig;
use gantry_core::protocol::{LampFrame, LampTone};
use gtk::{glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

const HOVER_OPEN_DELAY_MS: u64 = 260;

#[derive(Clone)]
struct PeekData {
    id: String,
    lcfg: LampConfig,
    frame: Option<LampFrame>,
}

#[derive(Clone)]
pub struct PeekHandle {
    update: Rc<dyn Fn(Option<LampFrame>)>,
    dispose: Rc<dyn Fn()>,
}

impl PeekHandle {
    pub fn update(&self, frame: Option<LampFrame>) {
        (self.update)(frame);
    }

    pub fn dispose(&self) {
        (self.dispose)();
    }
}

/// Attaches a live non-focus-stealing hover-peek popover to `btn`.
/// Returns a [`PeekHandle`] used to refresh live frames and unparent the popover on teardown.
pub fn attach_hover_peek(
    btn: &gtk::Button,
    id: String,
    lcfg: LampConfig,
    initial_frame: Option<LampFrame>,
) -> PeekHandle {
    // Disable default GTK plain tooltip once hover-peek takes over.
    btn.set_has_tooltip(false);

    let data = Rc::new(RefCell::new(PeekData {
        id,
        lcfg,
        frame: initial_frame,
    }));

    let popover = gtk::Popover::new();
    popover.set_parent(btn);
    popover.set_autohide(false);
    popover.set_can_focus(false);
    popover.set_has_arrow(true);
    popover.add_css_class("gantry-popover");
    popover.add_css_class("gantry-peek");

    let timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let hovered = Rc::new(Cell::new(false));

    let motion = gtk::EventControllerMotion::new();
    {
        let pop = popover.clone();
        let data_ref = Rc::clone(&data);
        let timer_ref = Rc::clone(&timer);
        let hovered_ref = Rc::clone(&hovered);
        motion.connect_enter(move |_, _, _| {
            hovered_ref.set(true);
            if let Some(id) = timer_ref.borrow_mut().take() {
                id.remove();
            }
            let pop_open = pop.clone();
            let d = Rc::clone(&data_ref);
            let h = Rc::clone(&hovered_ref);
            let t = Rc::clone(&timer_ref);
            let src = glib::timeout_add_local_once(
                Duration::from_millis(HOVER_OPEN_DELAY_MS),
                move || {
                    t.borrow_mut().take();
                    if h.get() {
                        rebuild_peek_contents(&pop_open, &d.borrow());
                        pop_open.popup();
                    }
                },
            );
            *timer_ref.borrow_mut() = Some(src);
        });
    }
    {
        let pop = popover.clone();
        let timer_ref = Rc::clone(&timer);
        let hovered_ref = Rc::clone(&hovered);
        motion.connect_leave(move |_| {
            hovered_ref.set(false);
            if let Some(id) = timer_ref.borrow_mut().take() {
                id.remove();
            }
            pop.popdown();
        });
    }
    btn.add_controller(motion);

    // Dismiss immediately on any click so drawers open cleanly without overlap.
    {
        let pop = popover.clone();
        let timer_ref = Rc::clone(&timer);
        let hovered_ref = Rc::clone(&hovered);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        click.connect_pressed(move |_, _, _, _| {
            hovered_ref.set(false);
            if let Some(id) = timer_ref.borrow_mut().take() {
                id.remove();
            }
            pop.popdown();
        });
        btn.add_controller(click);
    }

    let pop_dispose = popover.clone();
    let timer_dispose = Rc::clone(&timer);
    let hovered_dispose = Rc::clone(&hovered);
    let dispose: Rc<dyn Fn()> = Rc::new(move || {
        hovered_dispose.set(false);
        if let Some(id) = timer_dispose.borrow_mut().take() {
            id.remove();
        }
        if pop_dispose.parent().is_some() {
            pop_dispose.popdown();
            pop_dispose.unparent();
        }
    });
    let dispose_destroy = Rc::clone(&dispose);
    btn.connect_destroy(move |_| {
        dispose_destroy();
    });

    let pop_upd = popover.clone();
    let data_upd = Rc::clone(&data);
    let update: Rc<dyn Fn(Option<LampFrame>)> = Rc::new(move |frame| {
        data_upd.borrow_mut().frame = frame;
        if pop_upd.is_visible() {
            rebuild_peek_contents(&pop_upd, &data_upd.borrow());
        }
    });

    PeekHandle { update, dispose }
}

fn rebuild_peek_contents(pop: &gtk::Popover, data: &PeekData) {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    root.set_width_request(240);

    // Header: lamp title + semantic status dot.
    let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let tone = data
        .frame
        .as_ref()
        .map_or(LampTone::Dim, |f| f.tone_for(&data.id));
    let dot = gtk::Label::new(Some("●"));
    dot.add_css_class(tone.css_class());
    let title = gtk::Label::new(Some(&capitalize(&data.id)));
    title.add_css_class("gantry-peek-title");
    title.set_halign(gtk::Align::Start);
    title.set_hexpand(true);
    head.append(&dot);
    head.append(&title);
    if let Some(f) = &data.frame
        && !f.alt.is_empty()
    {
        let alt = gtk::Label::new(Some(&f.alt));
        alt.add_css_class("tone-dim");
        head.append(&alt);
    }
    root.append(&head);

    // Tooltip body (validated Pango markup or stripped plain fallback).
    let body_text = data
        .frame
        .as_ref()
        .map(|f| f.tooltip.as_str())
        .filter(|s| !s.is_empty())
        .or(data.lcfg.tooltip.as_deref());
    if let Some(txt) = body_text {
        let lbl = gtk::Label::new(None);
        lbl.set_halign(gtk::Align::Start);
        lbl.set_xalign(0.0);
        lbl.set_wrap(true);
        lbl.set_max_width_chars(44);
        lbl.add_css_class("gantry-peek-body");
        if gtk::pango::parse_markup(txt, '\0').is_ok() {
            lbl.set_markup(txt);
        } else {
            lbl.set_text(&LampFrame::strip_pango(txt));
        }
        root.append(&lbl);
    }

    // Inline progress bars for structured metrics.
    if let Some(f) = &data.frame {
        let mut metrics: Vec<(String, f64)> = Vec::new();
        if let Some([cpu, mem, gpu]) = f.inferred_roundhouse_rings()
            && data.id == "roundhouse"
        {
            metrics.push(("CPU".into(), cpu));
            metrics.push(("MEM".into(), mem));
            metrics.push(("GPU".into(), gpu));
        } else if data.id == "tender" {
            for t in f.inferred_tender_tanks().into_iter().take(4) {
                metrics.push((t.label, t.fill));
            }
        } else if let Some(p) = f.inferred_progress() {
            metrics.push(("Progress".into(), p));
        }
        if !metrics.is_empty() {
            let grid = gtk::Box::new(gtk::Orientation::Vertical, 3);
            for (name, val) in metrics {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                let mlbl = gtk::Label::new(Some(&name));
                mlbl.add_css_class("tone-dim");
                mlbl.set_width_chars(4);
                mlbl.set_xalign(0.0);
                let bar = gtk::ProgressBar::new();
                bar.set_fraction(val.clamp(0.0, 1.0));
                bar.set_hexpand(true);
                bar.set_valign(gtk::Align::Center);
                bar.add_css_class("gantry-peek-bar");
                let pct = gtk::Label::new(Some(&format!("{}%", (val * 100.0).round() as i32)));
                pct.add_css_class("tone-dim");
                pct.set_width_chars(4);
                pct.set_xalign(1.0);
                row.append(&mlbl);
                row.append(&bar);
                row.append(&pct);
                grid.append(&row);
            }
            root.append(&grid);
        }
    }

    // Footer keybind legend generated from LampConfig.
    let mut hints = Vec::new();
    if data.lcfg.on_click.is_some() {
        hints.push("L open");
    }
    if data.lcfg.on_click_right.is_some() {
        hints.push("R alt");
    }
    if data.lcfg.on_click_middle.is_some() {
        hints.push("M action");
    }
    if data.lcfg.on_scroll_up.is_some() || data.lcfg.on_scroll_down.is_some() {
        hints.push("Scroll step");
    }
    if !hints.is_empty() {
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let foot = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        foot.add_css_class("gantry-peek-keys");
        for h in hints {
            let chip = gtk::Label::new(Some(h));
            chip.add_css_class("gantry-key-chip");
            foot.append(&chip);
        }
        root.append(&foot);
    }

    pop.set_child(Some(&root));
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}
