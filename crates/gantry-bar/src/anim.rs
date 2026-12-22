//! GTK4 frame-clock animation driver backed by `gantry_core::spring`.
//!
//! Runs at display refresh rate only while a spring, Fresnel bloom or active
//! pulse is moving; automatically breaks out of `add_tick_callback` to reach
//! 0 Hz idle CPU once settled.

use gantry_core::spring::{SpringSpec, SpringState};
use gtk::glib;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Decay rate for Fresnel bloom rings (full decay in ~650 ms).
const BLOOM_DECAY_PER_SEC: f64 = 1.0 / 0.65;

/// Shared animated state for one monitor surface.
pub struct AnimInner {
    pub ws_focus_x: SpringState,
    pub ws_focus_w: SpringState,
    pub ws_initialized: bool,
    pub nudge: HashMap<String, SpringState>,
    pub bloom: HashMap<String, f64>,
    pub flip_x: HashMap<String, SpringState>,
    pub pulse_phase: f64,
    pub has_active_pulse: bool,
    last_frame_us: Option<i64>,
    tick_id: Option<gtk::TickCallbackId>,
    draw_targets: Vec<gtk::Widget>,
    host: Option<gtk::Widget>,
}

impl Default for AnimInner {
    fn default() -> Self {
        Self {
            ws_focus_x: SpringState::at(0.0),
            ws_focus_w: SpringState::at(0.0),
            ws_initialized: false,
            nudge: HashMap::new(),
            bloom: HashMap::new(),
            flip_x: HashMap::new(),
            pulse_phase: 0.0,
            has_active_pulse: false,
            last_frame_us: None,
            tick_id: None,
            draw_targets: Vec::new(),
            host: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct AnimClock {
    inner: Rc<RefCell<AnimInner>>,
    armed: Rc<Cell<bool>>,
}

#[allow(dead_code)]
impl AnimClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches this clock to the surface's root container widget so it can
    /// arm/disarm GTK's frame clock cleanly.
    pub fn attach(&self, host: &impl IsA<gtk::Widget>) {
        self.inner.borrow_mut().host = Some(host.clone().upcast());
    }

    /// Registers a widget to receive `queue_draw()` while animations tick.
    pub fn register_target(&self, widget: &impl IsA<gtk::Widget>) {
        let w: gtk::Widget = widget.clone().upcast();
        let mut inner = self.inner.borrow_mut();
        if !inner.draw_targets.iter().any(|existing| existing == &w) {
            inner.draw_targets.push(w);
        }
    }

    /// Drops stale draw targets (called when rebuilding a surface layout).
    pub fn clear_targets(&self) {
        self.inner.borrow_mut().draw_targets.clear();
    }

    /// Updates the sliding workspace focus indicator target.
    pub fn set_ws_focus(&self, x: f64, width: f64) {
        let needs_poke = {
            let mut inner = self.inner.borrow_mut();
            if !inner.ws_initialized {
                inner.ws_focus_x = SpringState::at(x);
                inner.ws_focus_w = SpringState::at(width);
                inner.ws_initialized = true;
                false
            } else {
                let changed = (inner.ws_focus_x.target - x).abs() > 0.5
                    || (inner.ws_focus_w.target - width).abs() > 0.5;
                inner.ws_focus_x.target = x;
                inner.ws_focus_w.target = width;
                changed
            }
        };
        if needs_poke {
            self.poke();
        }
    }

    pub fn ws_focus(&self) -> (f64, f64, bool) {
        let inner = self.inner.borrow();
        (
            inner.ws_focus_x.value,
            inner.ws_focus_w.value,
            inner.ws_initialized,
        )
    }

    /// Triggers an urgent vertical nudge kick and Fresnel bloom ring on `id`.
    pub fn trigger_nudge(&self, id: &str) {
        {
            let mut inner = self.inner.borrow_mut();
            let s = inner
                .nudge
                .entry(id.to_owned())
                .or_insert_with(|| SpringState::at(0.0));
            s.target = 0.0;
            s.value = -3.0;
            s.impulse(-85.0);
            inner.bloom.insert(id.to_owned(), 1.0);
        }
        self.poke();
    }

    /// Seeds a horizontal FLIP offset for `id` so pills glide into place.
    pub fn trigger_flip(&self, id: &str, delta_x: f64) {
        if delta_x.abs() < 1.0 || delta_x.abs() > 900.0 {
            return;
        }
        {
            let mut inner = self.inner.borrow_mut();
            let s = inner
                .flip_x
                .entry(id.to_owned())
                .or_insert_with(|| SpringState::at(0.0));
            s.seed_flip(delta_x);
        }
        self.poke();
    }

    pub fn set_active_pulse(&self, active: bool) {
        let changed = {
            let mut inner = self.inner.borrow_mut();
            let prev = inner.has_active_pulse;
            inner.has_active_pulse = active;
            prev != active
        };
        if changed && active {
            self.poke();
        }
    }

    pub fn nudge_offset(&self, id: &str) -> f64 {
        self.inner
            .borrow()
            .nudge
            .get(id)
            .map_or(0.0, |s| s.value.clamp(-6.0, 6.0))
    }

    pub fn bloom_alpha(&self, id: &str) -> f64 {
        self.inner
            .borrow()
            .bloom
            .get(id)
            .copied()
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    pub fn flip_offset(&self, id: &str) -> f64 {
        self.inner.borrow().flip_x.get(id).map_or(0.0, |s| s.value)
    }

    pub fn pulse_phase(&self) -> f64 {
        self.inner.borrow().pulse_phase
    }

    /// Arms the GTK4 frame-clock callback if it is not already running.
    pub fn poke(&self) {
        if self.armed.get() {
            return;
        }
        let host = self.inner.borrow().host.clone();
        let Some(host) = host else { return };
        self.armed.set(true);
        self.inner.borrow_mut().last_frame_us = None;

        let inner_ref = Rc::clone(&self.inner);
        let armed_ref = Rc::clone(&self.armed);
        let id = host.add_tick_callback(move |_, frame_clock| {
            let now_us = frame_clock.frame_time();
            let still_active = step_inner(&inner_ref, now_us);
            if !still_active {
                armed_ref.set(false);
                let mut inner = inner_ref.borrow_mut();
                inner.tick_id = None;
                inner.last_frame_us = None;
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
        self.inner.borrow_mut().tick_id = Some(id);
    }

    /// Explicitly removes any active tick callback on surface teardown.
    pub fn detach(&self) {
        let mut inner = self.inner.borrow_mut();
        if let Some(id) = inner.tick_id.take() {
            id.remove();
        }
        inner.draw_targets.clear();
        inner.host = None;
        self.armed.set(false);
    }
}

fn step_inner(inner_rc: &Rc<RefCell<AnimInner>>, now_us: i64) -> bool {
    let mut inner = inner_rc.borrow_mut();
    let dt = match inner.last_frame_us {
        Some(prev) => ((now_us - prev).max(0) as f64 / 1_000_000.0).clamp(0.0, 0.05),
        None => 1.0 / 60.0,
    };
    inner.last_frame_us = Some(now_us);

    let mut active = false;

    if inner.ws_initialized {
        if !inner.ws_focus_x.step(SpringSpec::PANEL, dt) {
            active = true;
        }
        if !inner.ws_focus_w.step(SpringSpec::PANEL, dt) {
            active = true;
        }
    }

    inner.nudge.retain(|_, s| {
        let settled = s.step(SpringSpec::NUDGE, dt);
        if !settled {
            active = true;
        }
        !settled
    });

    inner.flip_x.retain(|_, s| {
        let settled = s.step(SpringSpec::ROW, dt);
        if !settled {
            active = true;
        }
        !settled
    });

    inner.bloom.retain(|_, b| {
        *b = (*b - BLOOM_DECAY_PER_SEC * dt).max(0.0);
        if *b > 0.005 {
            active = true;
            true
        } else {
            false
        }
    });

    if inner.has_active_pulse {
        inner.pulse_phase = (inner.pulse_phase + dt * 2.4) % std::f64::consts::TAU;
        active = true;
    }

    for target in &inner.draw_targets {
        target.queue_draw();
    }

    active
}
