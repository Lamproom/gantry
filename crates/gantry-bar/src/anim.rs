//! GTK4 frame-clock animation driver backed by `gantry_core::spring`.
//!
//! Runs at display refresh rate only while a spring, liquid curtain, radial
//! ripple or active pulse is moving; automatically breaks out of
//! `add_tick_callback` to reach 0 Hz idle CPU once settled.

use gantry_core::protocol::LampTone;
use gantry_core::spring::{SpringSpec, SpringState, ease_out_cubic};
use gtk::glib;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Rising liquid curtain duration (~340 ms).
const CURTAIN_RISE_PER_SEC: f64 = 1.0 / 0.34;
/// Draining liquid curtain duration (~220 ms).
const CURTAIN_DRAIN_PER_SEC: f64 = 1.0 / 0.22;
/// Crisp radial ripple duration (exact Option 4 timing, 640 ms).
const RIPPLE_DURATION_SECS: f64 = 0.64;

#[derive(Debug, Clone, Copy)]
pub struct CurtainState {
    pub fill: f64,
    pub target: f64,
    pub tone: LampTone,
    pub ripple_age: Option<f64>,
}

/// Shared animated state for one monitor surface.
pub struct AnimInner {
    pub ws_focus_x: SpringState,
    pub ws_focus_w: SpringState,
    pub ws_initialized: bool,
    pub nudge: HashMap<String, SpringState>,
    pub curtains: HashMap<String, CurtainState>,
    pub flip_x: HashMap<String, SpringState>,
    pub pulse_phase: f64,
    pub motion_secs: f64,
    pub has_active_pulse: bool,
    last_frame_us: Option<i64>,
    tick_id: Option<gtk::TickCallbackId>,
    draw_targets: Vec<gtk::Widget>,
    alloc_targets: Vec<gtk::Widget>,
    host: Option<gtk::Widget>,
}

impl Default for AnimInner {
    fn default() -> Self {
        Self {
            ws_focus_x: SpringState::at(0.0),
            ws_focus_w: SpringState::at(0.0),
            ws_initialized: false,
            nudge: HashMap::new(),
            curtains: HashMap::new(),
            flip_x: HashMap::new(),
            pulse_phase: 0.0,
            motion_secs: 0.0,
            has_active_pulse: false,
            last_frame_us: None,
            tick_id: None,
            draw_targets: Vec::new(),
            alloc_targets: Vec::new(),
            host: None,
        }
    }
}

impl AnimInner {
    /// Advances all pure animation state by `dt` seconds.
    /// Returns `(still_active, nudge_moving)`.
    fn advance(&mut self, dt: f64) -> (bool, bool) {
        let mut active = false;

        if self.ws_initialized {
            if !self.ws_focus_x.step(SpringSpec::PANEL, dt) {
                active = true;
            }
            if !self.ws_focus_w.step(SpringSpec::PANEL, dt) {
                active = true;
            }
        }

        let nudge_moving = !self.nudge.is_empty();
        self.nudge.retain(|_, s| {
            let settled = s.step(SpringSpec::NUDGE, dt);
            if !settled {
                active = true;
            }
            !settled
        });

        self.flip_x.retain(|_, s| {
            let settled = s.step(SpringSpec::ROW, dt);
            if !settled {
                active = true;
            }
            !settled
        });

        self.curtains.retain(|_, c| {
            if c.fill < c.target {
                c.fill = (c.fill + CURTAIN_RISE_PER_SEC * dt).min(c.target);
                active = true;
            } else if c.fill > c.target {
                c.fill = (c.fill - CURTAIN_DRAIN_PER_SEC * dt).max(c.target);
                active = true;
            }
            if let Some(age) = &mut c.ripple_age {
                *age += dt;
                if *age >= RIPPLE_DURATION_SECS {
                    c.ripple_age = None;
                } else {
                    active = true;
                }
            }
            c.target > 0.0 || c.fill > 0.001 || c.ripple_age.is_some()
        });

        if self.has_active_pulse {
            self.pulse_phase = (self.pulse_phase + dt * 2.4) % std::f64::consts::TAU;
            self.motion_secs += dt;
            active = true;
        } else if !active {
            self.motion_secs = 0.0;
        }

        (active, nudge_moving)
    }

    fn apply_nudge(&mut self, id: &str) {
        let s = self
            .nudge
            .entry(id.to_owned())
            .or_insert_with(|| SpringState::at(0.0));
        s.target = 0.0;
        s.value = 2.0;
        s.velocity = 0.0;
        s.impulse(-95.0);
    }
}

#[derive(Clone, Default)]
pub struct AnimClock {
    inner: Rc<RefCell<AnimInner>>,
    armed: Rc<Cell<bool>>,
}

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

    /// Registers an overlay widget to receive `queue_allocate()` only while
    /// a vertical spring pop is active.
    pub fn register_alloc_target(&self, widget: &impl IsA<gtk::Widget>) {
        let w: gtk::Widget = widget.clone().upcast();
        let mut inner = self.inner.borrow_mut();
        if !inner.alloc_targets.iter().any(|existing| existing == &w) {
            inner.alloc_targets.push(w);
        }
    }

    /// Drops stale draw and allocation targets (called when rebuilding a surface layout).
    pub fn clear_targets(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.draw_targets.clear();
        inner.alloc_targets.clear();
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

    /// Synchronizes the rising liquid curtain and optional arrival burst for `id`.
    pub fn sync_highlight(&self, id: &str, next: Option<LampTone>, animate_arrival: bool) {
        let needs_poke = {
            let mut inner = self.inner.borrow_mut();
            match next {
                Some(tone) if animate_arrival => {
                    inner.curtains.insert(
                        id.to_owned(),
                        CurtainState {
                            fill: 0.0,
                            target: 1.0,
                            tone,
                            ripple_age: Some(0.0),
                        },
                    );
                    inner.apply_nudge(id);
                    true
                }
                Some(tone) => {
                    if let Some(entry) = inner.curtains.get_mut(id) {
                        entry.tone = tone;
                        entry.target = 1.0;
                        entry.fill < 0.999
                    } else {
                        inner.curtains.insert(
                            id.to_owned(),
                            CurtainState {
                                fill: 1.0,
                                target: 1.0,
                                tone,
                                ripple_age: None,
                            },
                        );
                        false
                    }
                }
                None => {
                    if let Some(entry) = inner.curtains.get_mut(id) {
                        if entry.fill > 0.001 {
                            entry.target = 0.0;
                            entry.ripple_age = None;
                            true
                        } else {
                            entry.target = 0.0;
                            entry.ripple_age = None;
                            false
                        }
                    } else {
                        false
                    }
                }
            }
        };
        if needs_poke {
            self.poke();
        }
    }

    /// Seeds a highlight in its fully settled state without starting the frame clock
    /// or clobbering an in-flight transition.
    pub fn set_highlight_settled(&self, id: &str, tone: LampTone) {
        self.inner
            .borrow_mut()
            .curtains
            .entry(id.to_owned())
            .or_insert(CurtainState {
                fill: 1.0,
                target: 1.0,
                tone,
                ripple_age: None,
            });
    }

    /// Returns `(eased_fill, tone, ripple_progress)` for `id` when visible.
    pub fn curtain_snapshot(&self, id: &str) -> Option<(f64, LampTone, Option<f64>)> {
        let inner = self.inner.borrow();
        let c = inner.curtains.get(id)?;
        if c.fill <= 0.001 && c.ripple_age.is_none() {
            return None;
        }
        let ripple = c
            .ripple_age
            .map(|a| (a / RIPPLE_DURATION_SECS).clamp(0.0, 1.0));
        Some((ease_out_cubic(c.fill), c.tone, ripple))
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

    pub fn flip_offset(&self, id: &str) -> f64 {
        self.inner.borrow().flip_x.get(id).map_or(0.0, |s| s.value)
    }

    pub fn pulse_phase(&self) -> f64 {
        self.inner.borrow().pulse_phase
    }

    pub fn motion_secs(&self) -> f64 {
        self.inner.borrow().motion_secs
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
        inner.alloc_targets.clear();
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

    let (active, nudge_moving) = inner.advance(dt);

    for target in &inner.draw_targets {
        target.queue_draw();
    }
    if nudge_moving {
        for target in &inner.alloc_targets {
            target.queue_allocate();
        }
    }

    active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curtain_rises_ripple_clears_and_clock_settles_idle() {
        let mut inner = AnimInner::default();
        inner.curtains.insert(
            "waybill".into(),
            CurtainState {
                fill: 0.0,
                target: 1.0,
                tone: LampTone::Yellow,
                ripple_age: Some(0.0),
            },
        );
        inner.apply_nudge("waybill");

        let mut settled = false;
        let dt = 1.0 / 60.0;
        let mut saw_nudge = false;
        for step in 0..120 {
            let (active, nudge_moving) = inner.advance(dt);
            if nudge_moving {
                saw_nudge = true;
            }
            if step == 25 {
                let c = inner.curtains["waybill"];
                assert_eq!(c.fill, 1.0);
                assert!(c.ripple_age.is_some());
            }
            if !active {
                settled = true;
                break;
            }
        }
        assert!(saw_nudge);
        assert!(settled);
        let c = inner.curtains["waybill"];
        assert_eq!(c.fill, 1.0);
        assert_eq!(c.ripple_age, None);
        assert_eq!(c.tone, LampTone::Yellow);
        assert!(inner.nudge.is_empty());
        assert_eq!(inner.motion_secs, 0.0);
    }

    #[test]
    fn curtain_drains_preserving_tone_then_removes_entry() {
        let mut inner = AnimInner::default();
        inner.curtains.insert(
            "logbook".into(),
            CurtainState {
                fill: 1.0,
                target: 0.0,
                tone: LampTone::Red,
                ripple_age: None,
            },
        );

        let (mid_active, mid_nudge) = inner.advance(0.10);
        assert!(mid_active);
        assert!(!mid_nudge);
        let mid = inner.curtains["logbook"];
        assert_eq!(mid.tone, LampTone::Red);
        assert!(mid.fill > 0.4 && mid.fill < 0.7);

        let mut settled = false;
        for _ in 0..20 {
            let (active, _) = inner.advance(0.02);
            if !active {
                settled = true;
                break;
            }
        }
        assert!(settled);
        assert!(!inner.curtains.contains_key("logbook"));
    }
}
