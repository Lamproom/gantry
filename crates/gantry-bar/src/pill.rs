//! The pill behind each group of modules: a `gtk::Box` that paints its own
//! background and border from one texture.
//!
//! As CSS they were a rounded fill and a rounded border that the Cairo renderer
//! drew again on every animation frame of any lamp in the pill, 35 to 50% of the
//! bar's CPU while something moved.

use crate::gsk_view::{integer_scale, rasterize, rounded_rect_gsk};
use gantry_core::config::{BarForm, Config};
use gantry_core::theme::PaletteRgba;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene};
use std::cell::{Cell, RefCell};

#[derive(Debug, Clone, Copy, PartialEq)]
struct PillPaint {
    fill: gdk::RGBA,
    border: gdk::RGBA,
    radius: f32,
}

thread_local! {
    /// `None`: this form draws no pills (a rail).
    static PAINT: Cell<Option<PillPaint>> = const { Cell::new(None) };
    static PILLS: RefCell<Vec<glib::WeakRef<Pill>>> = const { RefCell::new(Vec::new()) };
}

/// Sets how every pill looks, and redraws them if that changed.
pub fn set_paint(cfg: &Config, pal: &PaletteRgba) {
    let rgba = |c: gantry_core::theme::Rgba| {
        gdk::RGBA::new(c.0 as f32, c.1 as f32, c.2 as f32, c.3 as f32)
    };
    let next = (cfg.form != BarForm::Rail).then(|| PillPaint {
        fill: rgba(pal.pill_bg),
        border: rgba(pal.pill_border),
        radius: cfg.form.pill_radius() as f32,
    });
    if PAINT.replace(next) == next {
        return;
    }
    PILLS.with_borrow_mut(|pills| {
        pills.retain(|p| p.upgrade().inspect(|p| p.queue_draw()).is_some());
    });
}

/// What a cached texture was drawn for.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CacheKey {
    paint: PillPaint,
    size: (i32, i32),
    scale: i32,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Pill {
        pub(super) cache: RefCell<Option<(CacheKey, gdk::MemoryTexture)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Pill {
        const NAME: &'static str = "GantryPill";
        type Type = super::Pill;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for Pill {}

    impl WidgetImpl for Pill {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.obj().paint_background(snapshot);
            self.parent_snapshot(snapshot);
        }
    }

    impl BoxImpl for Pill {}
}

glib::wrapper! {
    pub struct Pill(ObjectSubclass<imp::Pill>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

impl Pill {
    pub fn new(spacing: i32) -> Self {
        let pill: Self = glib::Object::builder().property("spacing", spacing).build();
        pill.add_css_class("gantry-pill");
        PILLS.with_borrow_mut(|pills| {
            pills.retain(|p| p.upgrade().is_some());
            pills.push(pill.downgrade());
        });
        pill
    }

    fn paint_background(&self, snapshot: &gtk::Snapshot) {
        let Some(paint) = PAINT.get() else { return };
        // While editing, CSS draws the pill with a dashed border instead.
        if self
            .root()
            .is_some_and(|r| r.has_css_class("gantry-editing"))
        {
            return;
        }
        // The border box: content coordinates start inside the CSS padding.
        let Some(b) = self.compute_bounds(self) else {
            return;
        };
        let (w, h) = (b.width(), b.height());
        if w < 1.0 || h < 1.0 {
            return;
        }
        let draw = |snap: &gtk::Snapshot| {
            let rect = graphene::Rect::new(0.0, 0.0, w, h);
            let rr = rounded_rect_gsk(0.0, 0.0, w, h, paint.radius.min(w * 0.5).min(h * 0.5));
            snap.push_rounded_clip(&rr);
            snap.append_color(&paint.fill, &rect);
            snap.pop();
            snap.append_border(&rr, &[1.0; 4], &[paint.border; 4]);
        };

        snapshot.save();
        snapshot.translate(&graphene::Point::new(b.x(), b.y()));
        match integer_scale(self) {
            None => draw(snapshot),
            Some(scale) => {
                let key = CacheKey {
                    paint,
                    size: (w.ceil() as i32, h.ceil() as i32),
                    scale,
                };
                let mut cache = self.imp().cache.borrow_mut();
                if cache.as_ref().is_none_or(|(k, _)| *k != key) {
                    let sub = gtk::Snapshot::new();
                    draw(&sub);
                    *cache = sub
                        .to_node()
                        .and_then(|node| rasterize(key.size, scale, |cr| node.draw(cr)))
                        .map(|tex| (key, tex));
                }
                if let Some((_, tex)) = cache.as_ref() {
                    let (tw, th) = key.size;
                    snapshot
                        .append_texture(tex, &graphene::Rect::new(0.0, 0.0, tw as f32, th as f32));
                }
            }
        }
        snapshot.restore();
    }
}
