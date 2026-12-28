//! Lightweight `gtk::Widget` subclass that renders directly into GTK4's `Snapshot`
//! scene graph using native GSK nodes (avoiding `DrawingArea`'s `GskCairoNode`
//! CPU rasterization and texture upload overhead on Vulkan/GL/Cairo).

use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use std::cell::{Cell, RefCell};

type SnapshotCb = Box<dyn Fn(&GskView, &gtk::Snapshot, f32, f32)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct GskView {
        pub content_w: Cell<i32>,
        pub content_h: Cell<i32>,
        pub snapshot_fn: RefCell<Option<SnapshotCb>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GskView {
        const NAME: &'static str = "GantryGskView";
        type Type = super::GskView;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for GskView {}

    impl WidgetImpl for GskView {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let size = match orientation {
                gtk::Orientation::Horizontal => self.content_w.get(),
                gtk::Orientation::Vertical => self.content_h.get(),
                _ => 0,
            }
            .max(0);
            (size, size, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let w = obj.width() as f32;
            let h = obj.height() as f32;
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            if let Some(f) = self.snapshot_fn.borrow().as_ref() {
                f(&obj, snapshot, w, h);
            }
        }
    }
}

glib::wrapper! {
    pub struct GskView(ObjectSubclass<imp::GskView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Default for GskView {
    fn default() -> Self {
        Self::new()
    }
}

impl GskView {
    pub fn new() -> Self {
        glib::Object::new()
    }

    pub fn set_content_width(&self, w: i32) {
        let imp = self.imp();
        if imp.content_w.get() != w {
            imp.content_w.set(w);
            self.queue_resize();
        }
    }

    pub fn set_content_height(&self, h: i32) {
        let imp = self.imp();
        if imp.content_h.get() != h {
            imp.content_h.set(h);
            self.queue_resize();
        }
    }

    pub fn content_width(&self) -> i32 {
        self.imp().content_w.get()
    }

    #[allow(dead_code)]
    pub fn content_height(&self) -> i32 {
        self.imp().content_h.get()
    }

    pub fn set_snapshot_func(&self, f: impl Fn(&Self, &gtk::Snapshot, f32, f32) + 'static) {
        *self.imp().snapshot_fn.borrow_mut() = Some(Box::new(f));
        self.queue_draw();
    }
}
