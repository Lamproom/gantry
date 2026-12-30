//! Structured GTK4 hover-peek popovers replacing static GTK3 tooltip text.
//!
//! Creates `GtkPopover` and its widget tree **lazily** on first hover (260 ms delay),
//! holds `Arc<LampFrame>` without cloning on hidden updates, and mutates labels and
//! progress bars **in place** when ticking while visible.

use gantry_core::config::LampConfig;
use gantry_core::protocol::{LampFrame, LampTone};
use gtk::{glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

const HOVER_OPEN_DELAY_MS: u64 = 260;
const MAX_METRIC_ROWS: usize = 4;

struct PeekData {
    id: Rc<str>,
    lcfg: Arc<LampConfig>,
    frame: Option<Arc<LampFrame>>,
}

struct MetricRow {
    row: gtk::Box,
    name: gtk::Label,
    bar: gtk::ProgressBar,
    pct: gtk::Label,
    last_name: String,
    last_pct: i32,
    visible: bool,
}

struct PeekWidgets {
    pop: gtk::Popover,
    dot: gtk::Label,
    last_tone: &'static str,
    alt: gtk::Label,
    last_alt: String,
    alt_vis: bool,
    body: gtk::Label,
    last_body: String,
    body_markup: bool,
    body_vis: bool,
    metrics_grid: gtk::Box,
    metrics_vis: bool,
    rows: Vec<MetricRow>,
}

impl PeekWidgets {
    fn new(parent: &gtk::Button, data: &PeekData) -> Self {
        let pop = gtk::Popover::new();
        pop.set_parent(parent);
        pop.set_autohide(false);
        pop.set_can_focus(false);
        pop.set_has_arrow(true);
        pop.add_css_class("gantry-popover");
        pop.add_css_class("gantry-peek");

        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.set_width_request(240);

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let dot = gtk::Label::new(Some("●"));
        let last_tone = LampTone::Dim.css_class();
        dot.add_css_class(last_tone);
        let title = gtk::Label::new(Some(&capitalize(&data.id)));
        title.add_css_class("gantry-peek-title");
        title.set_halign(gtk::Align::Start);
        title.set_hexpand(true);
        let alt = gtk::Label::new(None);
        alt.add_css_class("tone-dim");
        alt.set_visible(false);
        head.append(&dot);
        head.append(&title);
        head.append(&alt);
        root.append(&head);

        let body = gtk::Label::new(None);
        body.set_halign(gtk::Align::Start);
        body.set_xalign(0.0);
        body.set_wrap(true);
        body.set_max_width_chars(44);
        body.add_css_class("gantry-peek-body");
        body.set_visible(false);
        root.append(&body);

        let metrics_grid = gtk::Box::new(gtk::Orientation::Vertical, 3);
        metrics_grid.set_visible(false);
        let mut rows = Vec::with_capacity(MAX_METRIC_ROWS);
        for _ in 0..MAX_METRIC_ROWS {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row.set_visible(false);
            let name = gtk::Label::new(None);
            name.add_css_class("tone-dim");
            name.set_width_chars(4);
            name.set_xalign(0.0);
            let bar = gtk::ProgressBar::new();
            bar.set_hexpand(true);
            bar.set_valign(gtk::Align::Center);
            bar.add_css_class("gantry-peek-bar");
            let pct = gtk::Label::new(None);
            pct.add_css_class("tone-dim");
            pct.set_width_chars(4);
            pct.set_xalign(1.0);
            row.append(&name);
            row.append(&bar);
            row.append(&pct);
            metrics_grid.append(&row);
            rows.push(MetricRow {
                row,
                name,
                bar,
                pct,
                last_name: String::new(),
                last_pct: -1,
                visible: false,
            });
        }
        root.append(&metrics_grid);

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
        Self {
            pop,
            dot,
            last_tone,
            alt,
            last_alt: String::new(),
            alt_vis: false,
            body,
            last_body: String::new(),
            body_markup: false,
            body_vis: false,
            metrics_grid,
            metrics_vis: false,
            rows,
        }
    }

    fn sync(&mut self, data: &PeekData) {
        let tone_cls = data
            .frame
            .as_ref()
            .map_or(LampTone::Dim, |f| f.tone_for(&data.id))
            .css_class();
        if self.last_tone != tone_cls {
            self.dot.remove_css_class(self.last_tone);
            self.dot.add_css_class(tone_cls);
            self.last_tone = tone_cls;
        }

        let alt_text = data
            .frame
            .as_ref()
            .map(|f| f.alt.as_str())
            .filter(|s| !s.is_empty());
        match alt_text {
            Some(t) => {
                if self.last_alt != t {
                    self.alt.set_text(t);
                    self.last_alt.clear();
                    self.last_alt.push_str(t);
                }
                if !self.alt_vis {
                    self.alt.set_visible(true);
                    self.alt_vis = true;
                }
            }
            None if self.alt_vis => {
                self.alt.set_visible(false);
                self.alt_vis = false;
            }
            None => {}
        }

        let body_text = data
            .frame
            .as_ref()
            .map(|f| f.tooltip.as_str())
            .filter(|s| !s.is_empty())
            .or(data.lcfg.tooltip.as_deref());
        match body_text {
            Some(txt) => {
                if self.last_body != txt {
                    if let Ok((attrs, plain, _)) = gtk::pango::parse_markup(txt, '\0') {
                        self.body.set_text(&plain);
                        self.body.set_attributes(Some(&attrs));
                        self.body_markup = true;
                    } else {
                        if self.body_markup {
                            self.body.set_attributes(None);
                            self.body_markup = false;
                        }
                        let stripped = LampFrame::strip_pango_cow(txt);
                        self.body.set_text(&stripped);
                    }
                    self.last_body.clear();
                    self.last_body.push_str(txt);
                }
                if !self.body_vis {
                    self.body.set_visible(true);
                    self.body_vis = true;
                }
            }
            None if self.body_vis => {
                self.body.set_visible(false);
                self.body_vis = false;
            }
            None => {}
        }

        let mut metrics: [Option<(&str, f64)>; MAX_METRIC_ROWS] = [None; MAX_METRIC_ROWS];
        let mut count = 0usize;
        let tender_tanks;
        if let Some(f) = &data.frame {
            if data.id.as_ref() == "roundhouse"
                && let Some([cpu, mem, gpu]) = f.inferred_roundhouse_rings()
            {
                for (name, v) in [("CPU", cpu), ("MEM", mem), ("GPU", gpu)] {
                    if v >= 0.0 {
                        metrics[count] = Some((name, v));
                        count += 1;
                    }
                }
            } else if data.id.as_ref() == "tender" {
                tender_tanks = f.inferred_tender_tanks_cow();
                for (i, t) in tender_tanks.iter().take(MAX_METRIC_ROWS).enumerate() {
                    metrics[i] = Some((t.label.as_str(), t.fill));
                    count = i + 1;
                }
            } else if let Some(p) = f.inferred_progress() {
                metrics[0] = Some(("Progress", p));
                count = 1;
            }
        }
        let any_metrics = count > 0;
        if self.metrics_vis != any_metrics {
            self.metrics_grid.set_visible(any_metrics);
            self.metrics_vis = any_metrics;
        }
        for (idx, row) in self.rows.iter_mut().enumerate() {
            if let Some((name, val)) = metrics[idx] {
                let clamped = val.clamp(0.0, 1.0);
                let pct_i = (clamped * 100.0).round() as i32;
                if row.last_name != name {
                    row.name.set_text(name);
                    row.last_name.clear();
                    row.last_name.push_str(name);
                }
                row.bar.set_fraction(clamped);
                if row.last_pct != pct_i {
                    row.pct.set_text(&format!("{pct_i}%"));
                    row.last_pct = pct_i;
                }
                if !row.visible {
                    row.row.set_visible(true);
                    row.visible = true;
                }
            } else if row.visible {
                row.row.set_visible(false);
                row.visible = false;
            }
        }
    }
}

#[derive(Clone)]
pub struct PeekHandle {
    update: Rc<dyn Fn(Option<Arc<LampFrame>>)>,
    popdown: Rc<dyn Fn()>,
    dispose: Rc<dyn Fn()>,
}

impl PeekHandle {
    pub fn update(&self, frame: Option<Arc<LampFrame>>) {
        (self.update)(frame);
    }

    pub fn popdown(&self) {
        (self.popdown)();
    }

    pub fn dispose(&self) {
        (self.dispose)();
    }
}

/// Attaches a lazy, live, non-focus-stealing hover-peek popover to `btn`.
pub fn attach_hover_peek(
    btn: &gtk::Button,
    id: Rc<str>,
    lcfg: Arc<LampConfig>,
    initial_frame: Option<Arc<LampFrame>>,
) -> PeekHandle {
    btn.set_has_tooltip(false);

    let data = Rc::new(RefCell::new(PeekData {
        id,
        lcfg,
        frame: initial_frame,
    }));
    let widgets: Rc<RefCell<Option<PeekWidgets>>> = Rc::new(RefCell::new(None));
    let timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
    let hovered = Rc::new(Cell::new(false));

    let motion = gtk::EventControllerMotion::new();
    {
        let btn_weak = btn.downgrade();
        let w_ref = Rc::clone(&widgets);
        let data_ref = Rc::clone(&data);
        let timer_ref = Rc::clone(&timer);
        let hovered_ref = Rc::clone(&hovered);
        motion.connect_enter(move |_, _, _| {
            hovered_ref.set(true);
            if let Some(id) = timer_ref.borrow_mut().take() {
                id.remove();
            }
            let bw = btn_weak.clone();
            let wr = Rc::clone(&w_ref);
            let d = Rc::clone(&data_ref);
            let h = Rc::clone(&hovered_ref);
            let t = Rc::clone(&timer_ref);
            let src = glib::timeout_add_local_once(
                Duration::from_millis(HOVER_OPEN_DELAY_MS),
                move || {
                    t.borrow_mut().take();
                    if !h.get() {
                        return;
                    }
                    let Some(btn_obj) = bw.upgrade() else { return };
                    if !btn_obj.is_mapped() {
                        return;
                    }
                    let pop = {
                        let d_borrow = d.borrow();
                        let mut slot = wr.borrow_mut();
                        let pw = slot.get_or_insert_with(|| PeekWidgets::new(&btn_obj, &d_borrow));
                        pw.sync(&d_borrow);
                        pw.pop.clone()
                    };
                    pop.popup();
                },
            );
            *timer_ref.borrow_mut() = Some(src);
        });
    }
    {
        let w_ref = Rc::clone(&widgets);
        let timer_ref = Rc::clone(&timer);
        let hovered_ref = Rc::clone(&hovered);
        motion.connect_leave(move |_| {
            hovered_ref.set(false);
            if let Some(id) = timer_ref.borrow_mut().take() {
                id.remove();
            }
            let pop = w_ref.borrow().as_ref().map(|pw| pw.pop.clone());
            if let Some(p) = pop {
                p.popdown();
            }
        });
    }
    btn.add_controller(motion);

    {
        let w_ref = Rc::clone(&widgets);
        let timer_ref = Rc::clone(&timer);
        let hovered_ref = Rc::clone(&hovered);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        click.connect_pressed(move |_, _, _, _| {
            hovered_ref.set(false);
            if let Some(id) = timer_ref.borrow_mut().take() {
                id.remove();
            }
            let pop = w_ref.borrow().as_ref().map(|pw| pw.pop.clone());
            if let Some(p) = pop {
                p.popdown();
            }
        });
        btn.add_controller(click);
    }

    let w_pop = Rc::clone(&widgets);
    let timer_pop = Rc::clone(&timer);
    let hovered_pop = Rc::clone(&hovered);
    let popdown: Rc<dyn Fn()> = Rc::new(move || {
        hovered_pop.set(false);
        if let Some(id) = timer_pop.borrow_mut().take() {
            id.remove();
        }
        let pop = w_pop.borrow().as_ref().map(|pw| pw.pop.clone());
        if let Some(p) = pop {
            p.popdown();
        }
    });

    let w_disp = Rc::clone(&widgets);
    let timer_disp = Rc::clone(&timer);
    let hovered_disp = Rc::clone(&hovered);
    let dispose: Rc<dyn Fn()> = Rc::new(move || {
        hovered_disp.set(false);
        if let Some(id) = timer_disp.borrow_mut().take() {
            id.remove();
        }
        let pop = w_disp.borrow_mut().take().map(|pw| pw.pop);
        if let Some(p) = pop
            && p.parent().is_some()
        {
            p.popdown();
            p.unparent();
        }
    });
    let dispose_destroy = Rc::clone(&dispose);
    btn.connect_destroy(move |_| {
        dispose_destroy();
    });

    let w_upd = Rc::clone(&widgets);
    let data_upd = Rc::clone(&data);
    let update: Rc<dyn Fn(Option<Arc<LampFrame>>)> = Rc::new(move |frame| {
        data_upd.borrow_mut().frame = frame;
        let visible = w_upd
            .borrow()
            .as_ref()
            .is_some_and(|pw| pw.pop.is_visible());
        if visible {
            let d = data_upd.borrow();
            if let Some(pw) = w_upd.borrow_mut().as_mut() {
                pw.sync(&d);
            }
        }
    });

    PeekHandle {
        update,
        popdown,
        dispose,
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}
