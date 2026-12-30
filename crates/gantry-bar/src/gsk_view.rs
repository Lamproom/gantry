//! Lightweight `gtk::Widget` subclass that renders directly into GTK4's `Snapshot`
//! scene graph using native GSK nodes (avoiding `DrawingArea`'s `GskCairoNode`
//! CPU rasterization and texture upload overhead on Vulkan/GL/Cairo).

use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{cairo, gdk, glib, graphene, gsk};
use std::cell::{Cell, RefCell};

type SnapshotCb = Box<dyn Fn(&GskView, &gtk::Snapshot, f32, f32)>;

pub fn rounded_rect_gsk(x: f32, y: f32, w: f32, h: f32, r: f32) -> gsk::RoundedRect {
    gsk::RoundedRect::from_rect(graphene::Rect::new(x, y, w, h), r)
}

/// The widget's scale when it is a whole number. On a fractional one a texture
/// would blur, so callers draw their nodes as they are.
pub fn integer_scale(widget: &impl IsA<gtk::Widget>) -> Option<i32> {
    let scale = widget.native()?.surface()?.scale();
    (scale >= 1.0 && scale.fract() == 0.0).then_some(scale as i32)
}

/// Runs `draw` once into a texture of `size` logical pixels.
pub fn rasterize(
    size: (i32, i32),
    scale: i32,
    draw: impl FnOnce(&cairo::Context),
) -> Option<gdk::MemoryTexture> {
    let pw = (size.0 * scale).max(1);
    let ph = (size.1 * scale).max(1);
    let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, pw, ph).ok()?;
    surf.set_device_scale(scale as f64, scale as f64);
    {
        let cr = cairo::Context::new(&surf).ok()?;
        draw(&cr);
    }
    surf.flush();
    let stride = surf.stride() as usize;
    let bytes = glib::Bytes::from_owned(surf.take_data().ok()?);
    // Cairo's ARgb32 is a native-endian word.
    let format = if cfg!(target_endian = "little") {
        gdk::MemoryFormat::B8g8r8a8Premultiplied
    } else {
        gdk::MemoryFormat::A8r8g8b8Premultiplied
    };
    Some(gdk::MemoryTexture::new(pw, ph, format, &bytes, stride))
}

/// Appends `node` as a texture. The Cairo renderer replays every path of a node each
/// time something overlapping it animates; a texture is a plain copy.
fn append_rasterized(snap: &gtk::Snapshot, node: &gsk::RenderNode, scale: i32) {
    let b = node.bounds();
    let (x, y) = (b.x().floor(), b.y().floor());
    let w = (b.x() + b.width()).ceil() - x;
    let h = (b.y() + b.height()).ceil() - y;
    let tex = rasterize((w as i32, h as i32), scale, |cr| {
        cr.translate(-x as f64, -y as f64);
        node.draw(cr);
    });
    match tex {
        Some(tex) => snap.append_texture(&tex, &graphene::Rect::new(x, y, w, h)),
        None => snap.append_node(node),
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct GskView {
        pub content_w: Cell<i32>,
        pub content_h: Cell<i32>,
        pub raster: Cell<bool>,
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
            let cb = self.snapshot_fn.borrow();
            let Some(f) = cb.as_ref() else { return };
            if self.raster.get()
                && let Some(scale) = integer_scale(&*obj)
            {
                let sub = gtk::Snapshot::new();
                f(&obj, &sub, w, h);
                if let Some(node) = sub.to_node() {
                    append_rasterized(snapshot, &node, scale);
                }
            } else {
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

    /// A view whose content is drawn once per change, for what holds still while
    /// something behind or beside it moves.
    pub fn new_static() -> Self {
        let view = Self::new();
        view.imp().raster.set(true);
        view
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
