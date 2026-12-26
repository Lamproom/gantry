//! GTK4 frame-clock animation driver backed by `gantry_core::spring`.
//!
//! Runs at display refresh rate only while a spring, liquid curtain, radial
//! ripple or pop is moving; throttles continuous ambient effects (sheen,
//! tannoy EQ, logbook waveform) to ~26 fps; disarms the tick callback during
//! `SheenMode::Waiting`'s static pause via a tracked one-shot resume timer.

use crate::lamp_view::SheenMode;
use gantry_core::protocol::LampTone;
use gantry_core::spring::{SpringSpec, SpringState, ease_out_cubic};
use gtk::glib;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

/// Rising liquid curtain duration (~340 ms).
const CURTAIN_RISE_PER_SEC: f64 = 1.0 / 0.34;
/// Draining liquid curtain duration (~220 ms).
const CURTAIN_DRAIN_PER_SEC: f64 = 1.0 / 0.22;
/// Crisp radial ripple duration (exact Option 4 timing, 640 ms).
const RIPPLE_DURATION_SECS: f64 = 0.64;
/// Option A spring pop duration (520 ms).
const POP_DURATION_SECS: f64 = 0.52;
/// Throttle continuous ambient effects (sheen, tannoy EQ, live audio) to ~27-30 fps.
const AMBIENT_INTERVAL_US: i64 = 32_000;
/// Waiting sheen full cycle and active sweep portion (~1.8 s sweep, ~1.6 s static pause).
const WAITING_PERIOD_SECS: f64 = 3.40;
const WAITING_SWEEP_SECS: f64 = WAITING_PERIOD_SECS * 0.53;
const WAITING_PAUSE_SECS: f64 = WAITING_PERIOD_SECS - WAITING_SWEEP_SECS;

fn smoothstep(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Returns `(dy_px, scale)` for the Option A arrival pop (`0.0..=1.0`).
/// Positive `dy_px` pushes toward the anchored edge (down on a bottom bar).
pub fn pop_curve(progress: f64) -> (f64, f64) {
    let p = progress.clamp(0.0, 1.0);
    if p < 0.45 {
        let u = ease_out_cubic(p / 0.45);
        (4.0 + (-3.2 - 4.0) * u, 0.90 + (1.12 - 0.90) * u)
    } else if p < 0.75 {
        let u = smoothstep((p - 0.45) / 0.30);
        (-3.2 + (0.9 + 3.2) * u, 1.12 + (0.98 - 1.12) * u)
    } else {
        let u = smoothstep((p - 0.75) / 0.25);
        (0.9 * (1.0 - u), 0.98 + (1.0 - 0.98) * u)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CurtainState {
    pub fill: f64,
    pub target: f64,
    pub tone: LampTone,
    pub ripple_age: Option<f64>,
    pub pop_age: Option<f64>,
}

/// Per-lamp continuous ambient effect flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LampAmbient {
    pub sheen: SheenMode,
    pub art_playing: bool,
    pub live_audio: bool,
}

impl LampAmbient {
    fn is_idle(self) -> bool {
        self.sheen == SheenMode::None && !self.art_playing && !self.live_audio
    }
}

#[derive(Default)]
struct LampTargets {
    backdrop: Option<glib::WeakRef<gtk::Widget>>,
    canvas: Option<glib::WeakRef<gtk::Widget>>,
    art: Option<glib::WeakRef<gtk::Widget>>,
    alloc: Option<glib::WeakRef<gtk::Widget>>,
}

#[derive(Default, Debug)]
struct FramePlan {
    active: bool,
    ws_draw: bool,
    backdrop_draw: Vec<String>,
    backdrop_hide: Vec<String>,
    canvas_draw: Vec<String>,
    art_draw: Vec<String>,
    alloc_ids: Vec<String>,
    schedule_waiting_resume_ms: Option<u64>,
}

/// Shared animated state for one monitor surface.
pub struct AnimInner {
    pub ws_focus_x: SpringState,
    pub ws_focus_w: SpringState,
    pub ws_initialized: bool,
    pub curtains: HashMap<String, CurtainState>,
    pub flip_x: HashMap<String, SpringState>,
    pub ambient: HashMap<String, LampAmbient>,
    pub pulse_phase: f64,
    pub motion_secs: f64,
    pub waiting_secs: f64,
    pub waiting_paused: bool,
    last_frame_us: Option<i64>,
    last_ambient_us: Option<i64>,
    tick_id: Option<gtk::TickCallbackId>,
    resume_timer: Option<glib::SourceId>,
    ws_target: Option<glib::WeakRef<gtk::Widget>>,
    lamp_targets: HashMap<String, LampTargets>,
    host: Option<glib::WeakRef<gtk::Widget>>,
}

impl Default for AnimInner {
    fn default() -> Self {
        Self {
            ws_focus_x: SpringState::at(0.0),
            ws_focus_w: SpringState::at(0.0),
            ws_initialized: false,
            curtains: HashMap::new(),
            flip_x: HashMap::new(),
            ambient: HashMap::new(),
            pulse_phase: 0.0,
            motion_secs: 0.0,
            waiting_secs: 0.0,
            waiting_paused: false,
            last_frame_us: None,
            last_ambient_us: None,
            tick_id: None,
            resume_timer: None,
            ws_target: None,
            lamp_targets: HashMap::new(),
            host: None,
        }
    }
}

impl AnimInner {
    /// Advances fast springs every frame and ambient effects only when `ambient_dt` is `Some`.
    fn advance_plan(&mut self, dt: f64, ambient_dt: Option<f64>) -> FramePlan {
        let mut plan = FramePlan::default();

        if self.ws_initialized {
            let prev_x = self.ws_focus_x.value;
            let prev_w = self.ws_focus_w.value;
            let sx = self.ws_focus_x.step(SpringSpec::PANEL, dt);
            let sw = self.ws_focus_w.step(SpringSpec::PANEL, dt);
            if !sx || !sw {
                plan.active = true;
                plan.ws_draw = true;
            } else if (prev_x - self.ws_focus_x.value).abs() > 1e-4
                || (prev_w - self.ws_focus_w.value).abs() > 1e-4
            {
                plan.ws_draw = true;
            }
        }

        let mut flip_done = Vec::new();
        for (id, s) in &mut self.flip_x {
            let settled = s.step(SpringSpec::ROW, dt);
            plan.canvas_draw.push(id.clone());
            if settled {
                flip_done.push(id.clone());
            } else {
                plan.active = true;
            }
        }
        for id in flip_done {
            self.flip_x.remove(&id);
        }

        let mut drained_ids = Vec::new();
        for (id, c) in &mut self.curtains {
            let mut backdrop_touched = false;
            if c.fill < c.target {
                c.fill = (c.fill + CURTAIN_RISE_PER_SEC * dt).min(c.target);
                backdrop_touched = true;
                plan.active = true;
            } else if c.fill > c.target {
                c.fill = (c.fill - CURTAIN_DRAIN_PER_SEC * dt).max(c.target);
                backdrop_touched = true;
                plan.active = true;
            }
            if let Some(age) = &mut c.ripple_age {
                backdrop_touched = true;
                *age += dt;
                if *age >= RIPPLE_DURATION_SECS {
                    c.ripple_age = None;
                } else {
                    plan.active = true;
                }
            }
            if let Some(age) = &mut c.pop_age {
                plan.canvas_draw.push(id.clone());
                plan.alloc_ids.push(id.clone());
                *age += dt;
                if *age >= POP_DURATION_SECS {
                    c.pop_age = None;
                } else {
                    plan.active = true;
                }
            }
            let keep =
                c.target > 0.0 || c.fill > 0.001 || c.ripple_age.is_some() || c.pop_age.is_some();
            if !keep {
                drained_ids.push(id.clone());
                plan.backdrop_hide.push(id.clone());
            } else if backdrop_touched {
                plan.backdrop_draw.push(id.clone());
            }
        }
        for id in drained_ids {
            self.curtains.remove(&id);
        }

        let has_active_sheen = self.ambient.values().any(|a| a.sheen == SheenMode::Active);
        let has_waiting_sheen = self.ambient.values().any(|a| a.sheen == SheenMode::Waiting);
        let has_art = self.ambient.values().any(|a| a.art_playing);
        let has_live_audio = self.ambient.values().any(|a| a.live_audio);
        let has_continuous = has_active_sheen || has_art || has_live_audio;

        if has_continuous || (has_waiting_sheen && !self.waiting_paused) {
            if let Some(adt) = ambient_dt {
                if has_art || has_live_audio {
                    self.pulse_phase = (self.pulse_phase + adt * 2.4) % std::f64::consts::TAU;
                }
                if has_active_sheen {
                    self.motion_secs += adt;
                }
                let waiting_sweeping = has_waiting_sheen && !self.waiting_paused;
                for (id, amb) in &self.ambient {
                    if amb.art_playing {
                        plan.art_draw.push(id.clone());
                    }
                    if amb.live_audio {
                        plan.canvas_draw.push(id.clone());
                    }
                    if amb.sheen == SheenMode::Active
                        || (waiting_sweeping && amb.sheen == SheenMode::Waiting)
                    {
                        plan.backdrop_draw.push(id.clone());
                    }
                }
                if waiting_sweeping {
                    self.waiting_secs += adt;
                    if self.waiting_secs >= WAITING_SWEEP_SECS {
                        self.waiting_secs = WAITING_SWEEP_SECS;
                        self.waiting_paused = true;
                        plan.schedule_waiting_resume_ms =
                            Some((WAITING_PAUSE_SECS * 1000.0).round().max(50.0) as u64);
                    }
                }
            }
            if has_continuous || (has_waiting_sheen && !self.waiting_paused) {
                plan.active = true;
            }
        } else if !has_active_sheen && !plan.active {
            self.motion_secs = 0.0;
        }

        plan
    }

    #[cfg(test)]
    fn advance(&mut self, dt: f64) -> (bool, bool) {
        let plan = self.advance_plan(dt, Some(dt));
        (plan.active, !plan.alloc_ids.is_empty())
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
        self.inner.borrow_mut().host = Some(host.upcast_ref::<gtk::Widget>().downgrade());
    }

    /// Registers the workspace canvas updated only when focus springs move.
    pub fn register_ws_target(&self, widget: &impl IsA<gtk::Widget>) {
        self.inner.borrow_mut().ws_target = Some(widget.upcast_ref::<gtk::Widget>().downgrade());
    }

    /// Registers per-lamp role targets so ticks only invalidate affected sub-layers.
    pub fn register_lamp_targets(
        &self,
        id: &str,
        backdrop: &impl IsA<gtk::Widget>,
        canvas: &impl IsA<gtk::Widget>,
        art: &impl IsA<gtk::Widget>,
        alloc: &impl IsA<gtk::Widget>,
    ) {
        let mut inner = self.inner.borrow_mut();
        inner.lamp_targets.insert(
            id.to_owned(),
            LampTargets {
                backdrop: Some(backdrop.upcast_ref::<gtk::Widget>().downgrade()),
                canvas: Some(canvas.upcast_ref::<gtk::Widget>().downgrade()),
                art: Some(art.upcast_ref::<gtk::Widget>().downgrade()),
                alloc: Some(alloc.upcast_ref::<gtk::Widget>().downgrade()),
            },
        );
    }

    /// Drops stale draw and allocation targets (called when rebuilding a surface layout).
    pub fn clear_targets(&self) {
        let mut inner = self.inner.borrow_mut();
        inner.ws_target = None;
        inner.lamp_targets.clear();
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
        let (needs_poke, show_bg, hide_bg) = {
            let mut inner = self.inner.borrow_mut();
            let (poke, show, hide) = match next {
                Some(tone) if animate_arrival => {
                    inner.curtains.insert(
                        id.to_owned(),
                        CurtainState {
                            fill: 0.0,
                            target: 1.0,
                            tone,
                            ripple_age: Some(0.0),
                            pop_age: Some(0.0),
                        },
                    );
                    (true, true, false)
                }
                Some(tone) => {
                    if let Some(entry) = inner.curtains.get_mut(id) {
                        entry.tone = tone;
                        entry.target = 1.0;
                        (entry.fill < 0.999, true, false)
                    } else {
                        inner.curtains.insert(
                            id.to_owned(),
                            CurtainState {
                                fill: 1.0,
                                target: 1.0,
                                tone,
                                ripple_age: None,
                                pop_age: None,
                            },
                        );
                        (false, true, false)
                    }
                }
                None => {
                    if let Some(entry) = inner.curtains.get_mut(id) {
                        entry.target = 0.0;
                        entry.ripple_age = None;
                        entry.pop_age = None;
                        if entry.fill > 0.001 {
                            (true, false, false)
                        } else {
                            inner.curtains.remove(id);
                            (false, false, true)
                        }
                    } else {
                        (false, false, true)
                    }
                }
            };
            let bg_show = show
                .then(|| {
                    inner
                        .lamp_targets
                        .get(id)
                        .and_then(|t| t.backdrop.as_ref())
                        .and_then(glib::WeakRef::upgrade)
                })
                .flatten();
            let bg_hide = hide
                .then(|| {
                    inner
                        .lamp_targets
                        .get(id)
                        .and_then(|t| t.backdrop.as_ref())
                        .and_then(glib::WeakRef::upgrade)
                })
                .flatten();
            (poke, bg_show, bg_hide)
        };
        if let Some(bg) = show_bg {
            if !bg.is_visible() {
                bg.set_visible(true);
            }
            bg.queue_draw();
        }
        if let Some(bg) = hide_bg
            && bg.is_visible()
        {
            bg.set_visible(false);
        }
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
                pop_age: None,
            });
    }

    /// Returns true while a curtain or ripple is active for `id`.
    pub fn has_visible_curtain(&self, id: &str) -> bool {
        self.inner
            .borrow()
            .curtains
            .get(id)
            .is_some_and(|c| c.fill > 0.001 || c.ripple_age.is_some())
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

    /// Updates continuous ambient flags for a single lamp and manages waiting-sheen pause timers.
    pub fn set_lamp_ambient(&self, id: &str, amb: LampAmbient) {
        let needs_poke = {
            let mut inner = self.inner.borrow_mut();
            let prev = inner.ambient.get(id).copied().unwrap_or_default();
            if prev == amb {
                return;
            }
            let had_waiting = inner
                .ambient
                .values()
                .any(|a| a.sheen == SheenMode::Waiting);
            if amb.is_idle() {
                inner.ambient.remove(id);
            } else {
                inner.ambient.insert(id.to_owned(), amb);
            }
            let has_waiting = inner
                .ambient
                .values()
                .any(|a| a.sheen == SheenMode::Waiting);
            if !has_waiting {
                if let Some(src) = inner.resume_timer.take() {
                    src.remove();
                }
                inner.waiting_paused = false;
                inner.waiting_secs = 0.0;
            } else if !had_waiting {
                if let Some(src) = inner.resume_timer.take() {
                    src.remove();
                }
                inner.waiting_paused = false;
                inner.waiting_secs = 0.0;
                inner.last_ambient_us = None;
            }
            let has_continuous =
                amb.sheen == SheenMode::Active || amb.art_playing || amb.live_audio;
            if has_continuous {
                inner.last_ambient_us = None;
                true
            } else {
                amb.sheen == SheenMode::Waiting && !inner.waiting_paused
            }
        };
        if needs_poke {
            self.poke();
        }
    }

    /// Clears ambient registrations for all lamps (called on surface rebuild).
    pub fn clear_ambient(&self) {
        let mut inner = self.inner.borrow_mut();
        if let Some(src) = inner.resume_timer.take() {
            src.remove();
        }
        inner.ambient.clear();
        inner.waiting_paused = false;
        inner.waiting_secs = 0.0;
        inner.last_ambient_us = None;
    }

    pub fn pop_transform(&self, id: &str) -> (f64, f64) {
        self.inner
            .borrow()
            .curtains
            .get(id)
            .and_then(|c| c.pop_age)
            .map_or((0.0, 1.0), |age| pop_curve(age / POP_DURATION_SECS))
    }

    pub fn flip_offset(&self, id: &str) -> f64 {
        self.inner.borrow().flip_x.get(id).map_or(0.0, |s| s.value)
    }

    pub fn pulse_phase(&self) -> f64 {
        self.inner.borrow().pulse_phase
    }

    /// Returns normalized diagonal sheen progress (`0.0..=1.0`), or `None` during a static pause.
    pub fn sheen_sweep_t(&self, mode: SheenMode, is_red: bool) -> Option<f64> {
        let inner = self.inner.borrow();
        match mode {
            SheenMode::Active => {
                let period = if is_red { 1.40 } else { 1.85 };
                Some((inner.motion_secs / period).fract())
            }
            SheenMode::Waiting => (!inner.waiting_paused
                && inner.waiting_secs < WAITING_SWEEP_SECS)
                .then_some((inner.waiting_secs / WAITING_SWEEP_SECS).clamp(0.0, 1.0)),
            SheenMode::None => None,
        }
    }

    /// Arms the GTK4 frame-clock callback if it is not already running.
    pub fn poke(&self) {
        poke_inner(&self.inner, &self.armed);
    }

    /// Explicitly removes any active tick callback and resume timer on surface teardown.
    pub fn detach(&self) {
        let mut inner = self.inner.borrow_mut();
        if let Some(id) = inner.tick_id.take() {
            id.remove();
        }
        if let Some(src) = inner.resume_timer.take() {
            src.remove();
        }
        inner.ws_target = None;
        inner.lamp_targets.clear();
        inner.ambient.clear();
        inner.waiting_paused = false;
        inner.waiting_secs = 0.0;
        inner.last_frame_us = None;
        inner.last_ambient_us = None;
        inner.host = None;
        self.armed.set(false);
    }
}

fn poke_inner(inner_rc: &Rc<RefCell<AnimInner>>, armed_rc: &Rc<Cell<bool>>) {
    if armed_rc.get() {
        return;
    }
    let host = inner_rc
        .borrow()
        .host
        .as_ref()
        .and_then(glib::WeakRef::upgrade);
    let Some(host) = host else { return };
    armed_rc.set(true);
    inner_rc.borrow_mut().last_frame_us = None;

    let inner_ref = Rc::clone(inner_rc);
    let armed_ref = Rc::clone(armed_rc);
    let id = host.add_tick_callback(move |_, frame_clock| {
        let now_us = frame_clock.frame_time();
        let still_active = step_inner(&inner_ref, &armed_ref, now_us);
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
    inner_rc.borrow_mut().tick_id = Some(id);
}

fn step_inner(inner_rc: &Rc<RefCell<AnimInner>>, armed_rc: &Rc<Cell<bool>>, now_us: i64) -> bool {
    let (active, ws_draw, bg_draws, bg_hides, canvas_draws, art_draws, allocs) = {
        let mut inner = inner_rc.borrow_mut();
        let dt = match inner.last_frame_us {
            Some(prev) => ((now_us - prev).max(0) as f64 / 1_000_000.0).clamp(0.0, 0.05),
            None => 1.0 / 60.0,
        };
        inner.last_frame_us = Some(now_us);

        let ambient_dt = match inner.last_ambient_us {
            Some(prev) if now_us - prev >= AMBIENT_INTERVAL_US => {
                let adt = ((now_us - prev).max(0) as f64 / 1_000_000.0).clamp(0.0, 0.1);
                inner.last_ambient_us = Some(now_us);
                Some(adt)
            }
            Some(_) => None,
            None => {
                inner.last_ambient_us = Some(now_us);
                Some(dt)
            }
        };

        let plan = inner.advance_plan(dt, ambient_dt);

        if let Some(delay_ms) = plan.schedule_waiting_resume_ms {
            if let Some(old) = inner.resume_timer.take() {
                old.remove();
            }
            let inner_weak = Rc::downgrade(inner_rc);
            let armed_weak = Rc::downgrade(armed_rc);
            let src = glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
                let (Some(inner_rc), Some(armed_rc)) = (inner_weak.upgrade(), armed_weak.upgrade())
                else {
                    return;
                };
                let should_poke = {
                    let mut inner = inner_rc.borrow_mut();
                    inner.resume_timer = None;
                    if inner
                        .ambient
                        .values()
                        .any(|a| a.sheen == SheenMode::Waiting)
                    {
                        inner.waiting_secs = 0.0;
                        inner.waiting_paused = false;
                        inner.last_ambient_us = None;
                        true
                    } else {
                        false
                    }
                };
                if should_poke {
                    poke_inner(&inner_rc, &armed_rc);
                }
            });
            inner.resume_timer = Some(src);
        }

        let ws_draw = plan
            .ws_draw
            .then(|| inner.ws_target.as_ref().and_then(glib::WeakRef::upgrade))
            .flatten();
        let bg_draws: Vec<gtk::Widget> = plan
            .backdrop_draw
            .iter()
            .filter_map(|id| {
                inner
                    .lamp_targets
                    .get(id)
                    .and_then(|t| t.backdrop.as_ref())
                    .and_then(glib::WeakRef::upgrade)
            })
            .collect();
        let bg_hides: Vec<gtk::Widget> = plan
            .backdrop_hide
            .iter()
            .filter_map(|id| {
                inner
                    .lamp_targets
                    .get(id)
                    .and_then(|t| t.backdrop.as_ref())
                    .and_then(glib::WeakRef::upgrade)
            })
            .collect();
        let canvas_draws: Vec<gtk::Widget> = plan
            .canvas_draw
            .iter()
            .filter_map(|id| {
                inner
                    .lamp_targets
                    .get(id)
                    .and_then(|t| t.canvas.as_ref())
                    .and_then(glib::WeakRef::upgrade)
            })
            .collect();
        let art_draws: Vec<gtk::Widget> = plan
            .art_draw
            .iter()
            .filter_map(|id| {
                inner
                    .lamp_targets
                    .get(id)
                    .and_then(|t| t.art.as_ref())
                    .and_then(glib::WeakRef::upgrade)
            })
            .collect();
        let allocs: Vec<gtk::Widget> = plan
            .alloc_ids
            .iter()
            .filter_map(|id| {
                inner
                    .lamp_targets
                    .get(id)
                    .and_then(|t| t.alloc.as_ref())
                    .and_then(glib::WeakRef::upgrade)
            })
            .collect();
        (
            plan.active,
            ws_draw,
            bg_draws,
            bg_hides,
            canvas_draws,
            art_draws,
            allocs,
        )
    };

    if let Some(ws) = ws_draw {
        ws.queue_draw();
    }
    for bg in bg_draws {
        if !bg.is_visible() {
            bg.set_visible(true);
        }
        bg.queue_draw();
    }
    for bg in bg_hides {
        if bg.is_visible() {
            bg.set_visible(false);
        }
    }
    for c in canvas_draws {
        c.queue_draw();
    }
    for a in art_draws {
        a.queue_draw();
    }
    for al in allocs {
        al.queue_allocate();
    }

    active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pop_curve_matches_option_a_keypoints() {
        let (y0, s0) = pop_curve(0.0);
        assert!((y0 - 4.0).abs() < 1e-6);
        assert!((s0 - 0.90).abs() < 1e-6);

        let (y45, s45) = pop_curve(0.45);
        assert!((y45 - -3.2).abs() < 1e-6);
        assert!((s45 - 1.12).abs() < 1e-6);

        let (y75, s75) = pop_curve(0.75);
        assert!((y75 - 0.9).abs() < 1e-6);
        assert!((s75 - 0.98).abs() < 1e-6);

        let (y1, s1) = pop_curve(1.0);
        assert!((y1 - 0.0).abs() < 1e-6);
        assert!((s1 - 1.0).abs() < 1e-6);
    }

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
                pop_age: Some(0.0),
            },
        );

        let mut settled = false;
        let dt = 1.0 / 60.0;
        let mut pop_frames = 0usize;
        let mut last_pop_moving = false;
        for step in 0..120 {
            let (active, pop_moving) = inner.advance(dt);
            if pop_moving {
                pop_frames += 1;
            }
            if step == 25 {
                let c = inner.curtains["waybill"];
                assert_eq!(c.fill, 1.0);
                assert!(c.ripple_age.is_some());
                assert!(c.pop_age.is_some());
            }
            if !active {
                last_pop_moving = pop_moving;
                settled = true;
                break;
            }
        }
        assert!(pop_frames > 25);
        assert!(!last_pop_moving);
        assert!(settled);
        let c = inner.curtains["waybill"];
        assert_eq!(c.fill, 1.0);
        assert_eq!(c.ripple_age, None);
        assert_eq!(c.pop_age, None);
        assert_eq!(c.tone, LampTone::Yellow);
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
                pop_age: None,
            },
        );

        let (mid_active, mid_pop) = inner.advance(0.10);
        assert!(mid_active);
        assert!(!mid_pop);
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

    #[test]
    fn partitioned_targets_and_waiting_sheen_pause_disarm_clock() {
        let mut inner = AnimInner::default();
        inner.ambient.insert(
            "waybill".into(),
            LampAmbient {
                sheen: SheenMode::Waiting,
                art_playing: false,
                live_audio: false,
            },
        );

        let mut paused_at = None;
        for i in 0..60 {
            let plan = inner.advance_plan(0.04, Some(0.04));
            assert!(!plan.ws_draw);
            assert!(plan.art_draw.is_empty());
            assert!(plan.canvas_draw.is_empty());
            assert_eq!(plan.backdrop_draw, vec!["waybill".to_owned()]);
            if let Some(ms) = plan.schedule_waiting_resume_ms {
                assert!(!plan.active);
                assert!((1500..=1700).contains(&ms));
                paused_at = Some(i);
                break;
            }
        }
        assert!(paused_at.is_some());
        assert!(inner.waiting_paused);
    }
}
