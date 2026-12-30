//! GTK4 two-mode animation driver backed by `gantry_core::spring`.
//!
//! - Fast (vsync `add_tick_callback`) mode runs ONLY while a spring, liquid
//!   curtain, radial ripple, or pop is actively moving.
//! - Ambient mode (sheen, tannoy EQ badge, live logbook waveform) chains one-shot
//!   vsync-aligned timers off `GdkFrameClock::after-paint` so DPMS-off outputs
//!   produce 0 wakeups/s, active frames lock cleanly to 2 vblanks (~30 Hz at
//!   60 Hz, zero beat drift), and paused/off-screen intervals sleep.

use crate::lamp_view::SheenMode;
use gantry_core::protocol::LampTone;
use gantry_core::spring::{SpringSpec, SpringState, ease_out_cubic};
use gtk::{gdk, glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

/// Rising liquid curtain duration (~340 ms).
const CURTAIN_RISE_PER_SEC: f64 = 1.0 / 0.34;
/// Draining liquid curtain duration (~220 ms).
const CURTAIN_DRAIN_PER_SEC: f64 = 1.0 / 0.22;
/// Crisp radial ripple duration (exact Option 4 timing, 640 ms).
const RIPPLE_DURATION_SECS: f64 = 0.64;
/// Option A spring pop duration (520 ms).
const POP_DURATION_SECS: f64 = 0.52;
/// Throttle continuous ambient effects (sheen, tannoy EQ, live audio) to ~30 fps.
const AMBIENT_INTERVAL_US: i64 = 32_000;
const AMBIENT_PERIOD_US: i64 = 33_333;
const AMBIENT_FALLBACK_MS: u64 = 33;
/// How often to look again at an animated lamp that is out of sight (closed drawer).
const AMBIENT_UNSEEN_MS: u64 = 400;
/// Waiting sheen full cycle and active sweep portion (~1.8 s sweep, ~1.6 s static pause).
const WAITING_PERIOD_SECS: f64 = 3.40;
const WAITING_SWEEP_SECS: f64 = WAITING_PERIOD_SECS * 0.53;
const WAITING_PAUSE_SECS: f64 = WAITING_PERIOD_SECS - WAITING_SWEEP_SECS;
/// Sub-pixel settle thresholds for pixel-space springs (`ws_focus`, `flip_x`).
const PX_POS_EPS: f64 = 0.15;
const PX_VEL_EPS: f64 = 0.5;
/// Diagonal sheen geometry constants matching `lamp_view::draw_backdrop`.
const SHEEN_NX: f64 = 0.906;
const SHEEN_NY: f64 = 0.423;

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

/// Returns true if the slanted sheen band at sweep progress `t` intersects `[0, w]`.
pub fn sheen_band_in_bounds(w: f64, h: f64, t: f64) -> bool {
    if w <= 1.0 || h <= 1.0 {
        return false;
    }
    let sx = -w * 0.35 + t * (w * 1.70);
    let bw = (w * 0.26).clamp(8.0, 28.0);
    let half_x = bw / SHEEN_NX + (h * 0.5) * (SHEEN_NY / SHEEN_NX) + 1.5;
    sx + half_x >= 0.0 && sx - half_x <= w
}

fn sheen_t_for(
    motion_secs: f64,
    waiting_secs: f64,
    waiting_paused: bool,
    mode: SheenMode,
    is_red: bool,
) -> Option<f64> {
    match mode {
        SheenMode::Active => {
            let period = if is_red { 1.40 } else { 1.85 };
            Some((motion_secs / period).fract())
        }
        SheenMode::Waiting => (!waiting_paused && waiting_secs < WAITING_SWEEP_SECS)
            .then_some((waiting_secs / WAITING_SWEEP_SECS).clamp(0.0, 1.0)),
        SheenMode::None => None,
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
}

impl LampAmbient {
    fn is_idle(self) -> bool {
        self.sheen == SheenMode::None && !self.art_playing
    }
}

#[derive(Default)]
struct LampTargets {
    backdrop: Option<glib::WeakRef<gtk::Widget>>,
    canvas: Option<glib::WeakRef<gtk::Widget>>,
    art: Option<glib::WeakRef<gtk::Widget>>,
    alloc: Option<glib::WeakRef<gtk::Widget>>,
    has_visible_label: bool,
    has_canvas: bool,
    last_sheen_visible: bool,
}

/// Reusable scratch widget buffers so animation ticks do zero steady-state allocations.
#[derive(Default)]
struct DrawBatch {
    ws_draw: Option<gtk::Widget>,
    bg_draws: Vec<gtk::Widget>,
    bg_hides: Vec<gtk::Widget>,
    canvas_draws: Vec<gtk::Widget>,
    art_draws: Vec<gtk::Widget>,
    allocs: Vec<gtk::Widget>,
}

impl DrawBatch {
    fn clear(&mut self) {
        self.ws_draw = None;
        self.bg_draws.clear();
        self.bg_hides.clear();
        self.canvas_draws.clear();
        self.art_draws.clear();
        self.allocs.clear();
    }

    fn has_pending_draw(&self) -> bool {
        self.ws_draw.as_ref().is_some_and(gtk::Widget::is_mapped)
            || self
                .bg_draws
                .iter()
                .any(|w| w.is_mapped() || !w.get_visible())
            || self.canvas_draws.iter().any(gtk::Widget::is_mapped)
            || self.art_draws.iter().any(gtk::Widget::is_mapped)
            || self.allocs.iter().any(gtk::Widget::is_mapped)
    }

    fn flush(&mut self) -> bool {
        let mut did_queue = false;
        if let Some(ws) = self.ws_draw.take()
            && ws.is_mapped()
        {
            ws.queue_draw();
            did_queue = true;
        }
        for bg in self.bg_draws.drain(..) {
            if !bg.get_visible() {
                bg.set_visible(true);
            }
            if bg.is_mapped() {
                bg.queue_draw();
                did_queue = true;
            }
        }
        for bg in self.bg_hides.drain(..) {
            if bg.get_visible() {
                bg.set_visible(false);
            }
        }
        for c in self.canvas_draws.drain(..) {
            if c.is_mapped() {
                c.queue_draw();
                did_queue = true;
            }
        }
        for a in self.art_draws.drain(..) {
            if a.is_mapped() {
                a.queue_draw();
                did_queue = true;
            }
        }
        for al in self.allocs.drain(..) {
            if al.is_mapped() {
                al.queue_allocate();
                did_queue = true;
            }
        }
        did_queue
    }
}

struct ClockEntry {
    inner: Weak<RefCell<AnimInner>>,
    armed_fast: Weak<Cell<bool>>,
    batch: Weak<RefCell<DrawBatch>>,
}

type ActiveClock = (
    Rc<RefCell<AnimInner>>,
    Rc<Cell<bool>>,
    Rc<RefCell<DrawBatch>>,
);

struct AmbientCoordinatorInner {
    clocks: Vec<ClockEntry>,
    active_scratch: Vec<ActiveClock>,
    timer: Option<(glib::SourceId, i64)>,
}

/// Shared vsync-locked ambient coordinator across all monitor surfaces.
/// Tracks `pending_ambient_paint` and phase targets per surface so a DPMS-off,
/// covered, or unmapped output never stalls live monitors, and mixed refresh
/// rates stay independently phase-locked while coalescing nearby wakes into
/// one shared timer.
#[derive(Clone)]
pub struct AmbientCoordinator {
    inner: Rc<RefCell<AmbientCoordinatorInner>>,
}

impl Default for AmbientCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

fn should_step_clock(b: &AnimInner, armed_fast: bool, now_us: i64) -> bool {
    !armed_fast
        && b.wants_ambient()
        && !b.pending_ambient_paint
        && (b.next_ambient_due_us == 0 || now_us + 2_000 >= b.next_ambient_due_us)
}

fn compute_earliest_due_us(clocks: &[ClockEntry], now_us: i64) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    for c in clocks {
        let (Some(inner_rc), Some(armed_rc)) = (c.inner.upgrade(), c.armed_fast.upgrade()) else {
            continue;
        };
        if armed_rc.get() {
            continue;
        }
        let Ok(b) = inner_rc.try_borrow() else {
            continue;
        };
        if !b.wants_ambient() || b.pending_ambient_paint {
            continue;
        }
        let due = if b.next_ambient_due_us > 0 {
            b.next_ambient_due_us
        } else {
            now_us + 1_000
        };
        earliest = Some(earliest.map_or(due, |prev| prev.min(due)));
    }
    earliest
}

impl AmbientCoordinator {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(AmbientCoordinatorInner {
                clocks: Vec::new(),
                active_scratch: Vec::new(),
                timer: None,
            })),
        }
    }

    fn register(
        &self,
        inner: &Rc<RefCell<AnimInner>>,
        armed_fast: &Rc<Cell<bool>>,
        batch: &Rc<RefCell<DrawBatch>>,
    ) {
        let mut st = self.inner.borrow_mut();
        st.clocks.retain(|c| c.inner.strong_count() > 0);
        if st
            .clocks
            .iter()
            .any(|c| c.inner.as_ptr() == Rc::as_ptr(inner))
        {
            return;
        }
        st.clocks.push(ClockEntry {
            inner: Rc::downgrade(inner),
            armed_fast: Rc::downgrade(armed_fast),
            batch: Rc::downgrade(batch),
        });
    }

    fn ensure_timer(&self) {
        self.reschedule();
    }

    fn reschedule(&self) {
        let now_us = glib::monotonic_time();
        let next_delay = {
            let mut st = self.inner.borrow_mut();
            st.clocks.retain(|c| c.inner.strong_count() > 0);
            let Some(earliest) = compute_earliest_due_us(&st.clocks, now_us) else {
                if let Some((old, _)) = st.timer.take() {
                    old.remove();
                }
                return;
            };
            let rem_us = (earliest - now_us).max(1_000);
            let target_us = now_us + rem_us;
            if let Some((_, sched_us)) = st.timer.as_ref()
                && (*sched_us - target_us).abs() <= 1_000
            {
                return;
            }
            if let Some((old, _)) = st.timer.take() {
                old.remove();
            }
            let delay_ms = ((rem_us + 500) as u64 / 1000).max(1);
            (delay_ms, now_us + (delay_ms as i64) * 1000)
        };
        let coord_weak = Rc::downgrade(&self.inner);
        let src = glib::timeout_add_local_once(Duration::from_millis(next_delay.0), move || {
            let Some(coord_rc) = coord_weak.upgrade() else {
                return;
            };
            {
                coord_rc.borrow_mut().timer = None;
            }
            step_ambient_batch(&coord_rc);
        });
        self.inner.borrow_mut().timer = Some((src, next_delay.1));
    }

    fn on_after_paint(&self, inner_rc: &Rc<RefCell<AnimInner>>, fc: &gdk::FrameClock) {
        let now_us = glib::monotonic_time();
        let frame_us = fc.frame_time();
        let (refresh_us, _) = fc.refresh_info(frame_us);
        let changed = {
            let mut inner = inner_rc.borrow_mut();
            if !inner.pending_ambient_paint {
                return;
            }
            inner.pending_ambient_paint = false;
            if !inner.wants_ambient() {
                inner.next_ambient_due_us = 0;
                inner.phase_target_us = 0;
                true
            } else {
                let period_us = if refresh_us > 0 {
                    let mult = ((AMBIENT_PERIOD_US + refresh_us / 2) / refresh_us).max(1);
                    mult * refresh_us
                } else {
                    AMBIENT_PERIOD_US
                };
                let next_target = if inner.phase_target_us > 0
                    && (frame_us - inner.phase_target_us).abs() <= period_us
                {
                    inner.phase_target_us + period_us
                } else {
                    frame_us + period_us
                };
                inner.phase_target_us = next_target;
                let rem_us = (next_target - now_us).clamp(period_us / 2, period_us + 8_000);
                inner.next_ambient_due_us = now_us + rem_us;
                true
            }
        };
        if changed {
            self.reschedule();
        }
    }

    fn on_surface_mapped(&self) {
        self.reschedule();
    }

    fn on_surface_unmapped(&self) {
        self.reschedule();
    }

    pub fn stop(&self) {
        let mut st = self.inner.borrow_mut();
        if let Some((src, _)) = st.timer.take() {
            src.remove();
        }
        st.clocks.clear();
        st.active_scratch.clear();
    }
}

fn step_ambient_batch(coord_rc: &Rc<RefCell<AmbientCoordinatorInner>>) {
    let now_us = glib::monotonic_time();
    let mut active_list = {
        let mut st = coord_rc.borrow_mut();
        st.clocks.retain(|c| c.inner.strong_count() > 0);
        let mut scratch = std::mem::take(&mut st.active_scratch);
        scratch.clear();
        for c in &st.clocks {
            if let (Some(i), Some(a), Some(b)) =
                (c.inner.upgrade(), c.armed_fast.upgrade(), c.batch.upgrade())
            {
                scratch.push((i, a, b));
            }
        }
        scratch
    };
    let coord_handle = AmbientCoordinator {
        inner: Rc::clone(coord_rc),
    };
    for (inner_rc, armed_rc, batch_rc) in active_list.drain(..) {
        let eligible = inner_rc
            .try_borrow()
            .is_ok_and(|b| should_step_clock(&b, armed_rc.get(), now_us));
        if !eligible {
            continue;
        }
        let (still_ambient, did_draw, hint_ms) =
            step_ambient_only(&inner_rc, &armed_rc, &batch_rc, &coord_handle, now_us);
        if !did_draw {
            let mut inner = inner_rc.borrow_mut();
            inner.pending_ambient_paint = false;
            if still_ambient {
                let delay_ms = hint_ms.unwrap_or(AMBIENT_FALLBACK_MS).clamp(16, 400);
                inner.next_ambient_due_us = now_us + (delay_ms as i64) * 1000;
            } else {
                inner.next_ambient_due_us = 0;
            }
        }
    }
    coord_rc.borrow_mut().active_scratch = active_list;
    coord_handle.reschedule();
}

/// Shared animated state for one monitor surface.
pub struct AnimInner {
    pub ws_focus_x: SpringState,
    pub ws_focus_w: SpringState,
    pub ws_initialized: bool,
    ws_moving: bool,
    pub curtains: HashMap<String, CurtainState>,
    pub flip_x: HashMap<String, SpringState>,
    pub ambient: HashMap<String, LampAmbient>,
    active_sheen_count: usize,
    waiting_sheen_count: usize,
    art_playing_count: usize,
    pub pulse_phase: f64,
    pub motion_secs: f64,
    pub waiting_secs: f64,
    pub waiting_paused: bool,
    mapped: bool,
    pending_ambient_paint: bool,
    phase_target_us: i64,
    next_ambient_due_us: i64,
    after_paint_sig: Option<(glib::WeakRef<gdk::FrameClock>, glib::SignalHandlerId)>,
    last_frame_us: Option<i64>,
    last_ambient_us: Option<i64>,
    tick_id: Option<gtk::TickCallbackId>,
    resume_timer: Option<glib::SourceId>,
    ws_target: Option<glib::WeakRef<gtk::Widget>>,
    lamp_targets: HashMap<String, LampTargets>,
    host: Option<glib::WeakRef<gtk::Widget>>,
    active_pop_flag: Rc<Cell<usize>>,
    flip_done_scratch: Vec<String>,
    drained_scratch: Vec<String>,
}

impl Default for AnimInner {
    fn default() -> Self {
        Self {
            ws_focus_x: SpringState::at(0.0),
            ws_focus_w: SpringState::at(0.0),
            ws_initialized: false,
            ws_moving: false,
            curtains: HashMap::new(),
            flip_x: HashMap::new(),
            ambient: HashMap::new(),
            active_sheen_count: 0,
            waiting_sheen_count: 0,
            art_playing_count: 0,
            pulse_phase: 0.0,
            motion_secs: 0.0,
            waiting_secs: 0.0,
            waiting_paused: false,
            mapped: true,
            pending_ambient_paint: false,
            phase_target_us: 0,
            next_ambient_due_us: 0,
            after_paint_sig: None,
            last_frame_us: None,
            last_ambient_us: None,
            tick_id: None,
            resume_timer: None,
            ws_target: None,
            lamp_targets: HashMap::new(),
            host: None,
            active_pop_flag: Rc::new(Cell::new(0)),
            flip_done_scratch: Vec::new(),
            drained_scratch: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct StepResult {
    fast_active: bool,
    ambient_active: bool,
    schedule_waiting_resume_ms: Option<u64>,
    next_ambient_hint_ms: Option<u64>,
    pop_moved: bool,
}

impl AnimInner {
    fn apply_ambient_delta(&mut self, prev: LampAmbient, next: LampAmbient) {
        let upd = |cnt: &mut usize, old: bool, new: bool| {
            if !old && new {
                *cnt += 1;
            } else if old && !new {
                *cnt = cnt.saturating_sub(1);
            }
        };
        upd(
            &mut self.active_sheen_count,
            prev.sheen == SheenMode::Active,
            next.sheen == SheenMode::Active,
        );
        upd(
            &mut self.waiting_sheen_count,
            prev.sheen == SheenMode::Waiting,
            next.sheen == SheenMode::Waiting,
        );
        upd(
            &mut self.art_playing_count,
            prev.art_playing,
            next.art_playing,
        );
    }

    fn has_continuous_ambient(&self) -> bool {
        self.active_sheen_count > 0 || self.art_playing_count > 0
    }

    fn wants_ambient(&self) -> bool {
        self.mapped
            && (self.has_continuous_ambient()
                || (self.waiting_sheen_count > 0 && !self.waiting_paused))
    }

    fn has_fast_motion(&self) -> bool {
        self.ws_moving
            || !self.flip_x.is_empty()
            || self.curtains.values().any(|c| {
                (c.fill - c.target).abs() > 1e-4 || c.ripple_age.is_some() || c.pop_age.is_some()
            })
    }

    fn refresh_pop_count(&self) {
        let count = self
            .curtains
            .values()
            .filter(|c| c.pop_age.is_some())
            .count();
        self.active_pop_flag.set(count);
    }

    /// Advances fast springs every frame and ambient effects only when `ambient_dt` is `Some`.
    /// Populates `batch` in place without cloning lamp IDs.
    fn advance_into(
        &mut self,
        dt: f64,
        ambient_dt: Option<f64>,
        advance_fast: bool,
        mut batch: Option<&mut DrawBatch>,
    ) -> StepResult {
        let mut res = StepResult::default();
        if let Some(b) = batch.as_deref_mut() {
            b.clear();
        }

        if advance_fast {
            if self.ws_initialized && self.ws_moving {
                let sx = self
                    .ws_focus_x
                    .step_with(SpringSpec::PANEL, dt, PX_POS_EPS, PX_VEL_EPS);
                let sw = self
                    .ws_focus_w
                    .step_with(SpringSpec::PANEL, dt, PX_POS_EPS, PX_VEL_EPS);
                if let Some(b) = batch.as_deref_mut() {
                    b.ws_draw = self.ws_target.as_ref().and_then(glib::WeakRef::upgrade);
                }
                if !sx || !sw {
                    res.fast_active = true;
                } else {
                    self.ws_moving = false;
                }
            }

            self.flip_done_scratch.clear();
            for (id, s) in &mut self.flip_x {
                let settled = s.step_with(SpringSpec::ROW, dt, PX_POS_EPS, PX_VEL_EPS);
                if let Some(b) = batch.as_deref_mut()
                    && let Some(t) = self.lamp_targets.get(id)
                    && t.has_canvas
                    && let Some(w) = t.canvas.as_ref().and_then(glib::WeakRef::upgrade)
                {
                    b.canvas_draws.push(w);
                }
                if settled {
                    self.flip_done_scratch.push(id.clone());
                } else {
                    res.fast_active = true;
                }
            }
            for id in self.flip_done_scratch.drain(..) {
                self.flip_x.remove(&id);
            }

            self.drained_scratch.clear();
            let mut active_pops = 0usize;
            for (id, c) in &mut self.curtains {
                let mut backdrop_touched = false;
                if c.fill < c.target {
                    c.fill = (c.fill + CURTAIN_RISE_PER_SEC * dt).min(c.target);
                    backdrop_touched = true;
                    res.fast_active = true;
                } else if c.fill > c.target {
                    c.fill = (c.fill - CURTAIN_DRAIN_PER_SEC * dt).max(c.target);
                    backdrop_touched = true;
                    res.fast_active = true;
                }
                if let Some(age) = &mut c.ripple_age {
                    backdrop_touched = true;
                    *age += dt;
                    if *age >= RIPPLE_DURATION_SECS {
                        c.ripple_age = None;
                    } else {
                        res.fast_active = true;
                    }
                }
                if let Some(age) = &mut c.pop_age {
                    res.pop_moved = true;
                    if let Some(b) = batch.as_deref_mut()
                        && let Some(t) = self.lamp_targets.get(id)
                    {
                        if t.has_visible_label {
                            if let Some(w) = t.alloc.as_ref().and_then(glib::WeakRef::upgrade) {
                                b.allocs.push(w);
                            }
                        } else if t.has_canvas
                            && let Some(w) = t.canvas.as_ref().and_then(glib::WeakRef::upgrade)
                        {
                            b.canvas_draws.push(w);
                        }
                    }
                    *age += dt;
                    if *age >= POP_DURATION_SECS {
                        c.pop_age = None;
                    } else {
                        res.fast_active = true;
                        active_pops += 1;
                    }
                }
                let keep = c.target > 0.0
                    || c.fill > 0.001
                    || c.ripple_age.is_some()
                    || c.pop_age.is_some();
                if !keep {
                    self.drained_scratch.push(id.clone());
                    if let Some(b) = batch.as_deref_mut()
                        && let Some(w) = self
                            .lamp_targets
                            .get(id)
                            .and_then(|t| t.backdrop.as_ref())
                            .and_then(glib::WeakRef::upgrade)
                    {
                        b.bg_hides.push(w);
                    }
                } else if backdrop_touched
                    && let Some(b) = batch.as_deref_mut()
                    && let Some(w) = self
                        .lamp_targets
                        .get(id)
                        .and_then(|t| t.backdrop.as_ref())
                        .and_then(glib::WeakRef::upgrade)
                {
                    b.bg_draws.push(w);
                }
            }
            self.active_pop_flag.set(active_pops);
            for id in self.drained_scratch.drain(..) {
                self.curtains.remove(&id);
            }
        }

        let has_active_sheen = self.active_sheen_count > 0;
        let has_waiting_sheen = self.waiting_sheen_count > 0;
        let has_continuous = self.has_continuous_ambient();

        if has_continuous || (has_waiting_sheen && !self.waiting_paused) {
            if let Some(adt) = ambient_dt {
                if self.art_playing_count > 0 {
                    self.pulse_phase = (self.pulse_phase + adt * 2.4) % std::f64::consts::TAU;
                }
                if has_active_sheen {
                    self.motion_secs += adt;
                }
                let waiting_sweeping = has_waiting_sheen && !self.waiting_paused;
                let mut waiting_just_finished = false;
                if waiting_sweeping {
                    self.waiting_secs += adt;
                    if self.waiting_secs >= WAITING_SWEEP_SECS {
                        self.waiting_secs = WAITING_SWEEP_SECS;
                        waiting_just_finished = true;
                    }
                }
                let motion_secs = self.motion_secs;
                let waiting_secs = self.waiting_secs;
                let waiting_paused = self.waiting_paused;
                if let Some(b) = batch {
                    let mut offscreen_hint_ms: Option<u64> = None;
                    let mut drew_any = false;
                    for (id, amb) in &self.ambient {
                        let Some(target) = self.lamp_targets.get_mut(id) else {
                            continue;
                        };
                        let mut unseen = || {
                            offscreen_hint_ms = Some(
                                offscreen_hint_ms
                                    .map_or(AMBIENT_UNSEEN_MS, |p| p.min(AMBIENT_UNSEEN_MS)),
                            );
                        };
                        if amb.art_playing
                            && let Some(w) = target.art.as_ref().and_then(glib::WeakRef::upgrade)
                        {
                            if w.is_mapped() {
                                drew_any = true;
                                b.art_draws.push(w);
                            } else {
                                unseen();
                            }
                        }
                        let sheen_active = amb.sheen == SheenMode::Active
                            || (waiting_sweeping && amb.sheen == SheenMode::Waiting);
                        if sheen_active
                            && let Some(w) =
                                target.backdrop.as_ref().and_then(glib::WeakRef::upgrade)
                        {
                            // Shown, but inside a closed drawer or hidden pill.
                            if w.get_visible() && !w.is_mapped() {
                                target.last_sheen_visible = true;
                                unseen();
                                continue;
                            }
                            let curtain = self.curtains.get(id);
                            let static_curtain =
                                curtain.is_some_and(|c| c.fill >= 0.999 && c.ripple_age.is_none());
                            if static_curtain
                                && let Some(c) = curtain
                                && let Some(t) = sheen_t_for(
                                    motion_secs,
                                    waiting_secs,
                                    waiting_paused,
                                    amb.sheen,
                                    c.tone == LampTone::Red,
                                )
                            {
                                let ww = w.width() as f64;
                                let hh = w.height() as f64;
                                if ww > 1.0 && hh > 1.0 {
                                    let in_bounds = sheen_band_in_bounds(ww, hh, t);
                                    if in_bounds || target.last_sheen_visible {
                                        drew_any = true;
                                        b.bg_draws.push(w);
                                    } else if amb.sheen == SheenMode::Active
                                        || (waiting_sweeping && amb.sheen == SheenMode::Waiting)
                                    {
                                        let period = if amb.sheen == SheenMode::Waiting {
                                            WAITING_SWEEP_SECS
                                        } else if c.tone == LampTone::Red {
                                            1.40
                                        } else {
                                            1.85
                                        };
                                        let bw = (ww * 0.26).clamp(8.0, 28.0);
                                        let half_x = bw / SHEEN_NX
                                            + (hh * 0.5) * (SHEEN_NY / SHEEN_NX)
                                            + 1.5;
                                        let t_enter =
                                            ((0.35 * ww - half_x) / (1.70 * ww)).clamp(0.0, 1.0);
                                        let frac = if t < t_enter {
                                            t_enter - t
                                        } else if amb.sheen == SheenMode::Waiting {
                                            (1.0 - t).max(0.0)
                                        } else {
                                            1.0 - t + t_enter
                                        };
                                        let ms = ((frac * period * 1000.0).floor() as u64)
                                            .clamp(16, 400);
                                        offscreen_hint_ms =
                                            Some(offscreen_hint_ms.map_or(ms, |p| p.min(ms)));
                                    }
                                    target.last_sheen_visible = in_bounds;
                                    continue;
                                }
                            }
                            target.last_sheen_visible = true;
                            drew_any = true;
                            b.bg_draws.push(w);
                        }
                    }
                    if !drew_any {
                        res.next_ambient_hint_ms = offscreen_hint_ms;
                    }
                }
                if waiting_just_finished {
                    self.waiting_paused = true;
                    res.schedule_waiting_resume_ms =
                        Some((WAITING_PAUSE_SECS * 1000.0).round().max(50.0) as u64);
                }
            }
            if has_continuous || (has_waiting_sheen && !self.waiting_paused) {
                res.ambient_active = true;
            }
        } else if !has_active_sheen && !res.fast_active {
            self.motion_secs = 0.0;
        }

        res
    }

    #[cfg(test)]
    fn advance(&mut self, dt: f64) -> (bool, bool) {
        let res = self.advance_into(dt, Some(dt), true, None);
        (res.fast_active || res.ambient_active, res.pop_moved)
    }
}

#[derive(Clone)]
pub struct AnimClock {
    inner: Rc<RefCell<AnimInner>>,
    armed_fast: Rc<Cell<bool>>,
    active_pop_flag: Rc<Cell<usize>>,
    batch: Rc<RefCell<DrawBatch>>,
    coord: AmbientCoordinator,
}

impl Default for AnimClock {
    fn default() -> Self {
        Self::new()
    }
}

impl AnimClock {
    pub fn new() -> Self {
        Self::new_with_coordinator(AmbientCoordinator::new())
    }

    pub fn new_with_coordinator(coord: AmbientCoordinator) -> Self {
        let inner = Rc::new(RefCell::new(AnimInner::default()));
        let active_pop_flag = Rc::clone(&inner.borrow().active_pop_flag);
        let armed_fast = Rc::new(Cell::new(false));
        let batch = Rc::new(RefCell::new(DrawBatch::default()));
        coord.register(&inner, &armed_fast, &batch);
        Self {
            inner,
            armed_fast,
            active_pop_flag,
            batch,
            coord,
        }
    }

    /// Attaches this clock to the surface's root container widget so it can
    /// arm/disarm GTK's frame clock cleanly and pause while unmapped.
    pub fn attach(&self, host: &impl IsA<gtk::Widget>) {
        let widget = host.upcast_ref::<gtk::Widget>();
        {
            let mut inner = self.inner.borrow_mut();
            inner.host = Some(widget.downgrade());
            inner.mapped = widget.is_mapped();
        }
        let inner_unmap = Rc::downgrade(&self.inner);
        let armed_unmap = Rc::downgrade(&self.armed_fast);
        let coord_unmap = self.coord.clone();
        widget.connect_unmap(move |_| {
            let (Some(inner_rc), Some(armed_rc)) = (inner_unmap.upgrade(), armed_unmap.upgrade())
            else {
                return;
            };
            {
                let mut inner = inner_rc.borrow_mut();
                inner.mapped = false;
                inner.pending_ambient_paint = false;
                inner.phase_target_us = 0;
                inner.next_ambient_due_us = 0;
                if let Some(id) = inner.tick_id.take() {
                    id.remove();
                }
                if let Some(src) = inner.resume_timer.take() {
                    src.remove();
                }
                disconnect_after_paint(&mut inner);
                inner.last_frame_us = None;
                inner.last_ambient_us = None;
                armed_rc.set(false);
            }
            coord_unmap.on_surface_unmapped();
        });
        let inner_map = Rc::downgrade(&self.inner);
        let armed_map = Rc::downgrade(&self.armed_fast);
        let batch_map = Rc::downgrade(&self.batch);
        let coord_map = self.coord.clone();
        widget.connect_map(move |w| {
            let (Some(inner_rc), Some(armed_rc), Some(batch_rc)) = (
                inner_map.upgrade(),
                armed_map.upgrade(),
                batch_map.upgrade(),
            ) else {
                return;
            };
            let should_poke = {
                let mut inner = inner_rc.borrow_mut();
                inner.mapped = true;
                inner.pending_ambient_paint = false;
                inner.phase_target_us = 0;
                inner.next_ambient_due_us = 0;
                // Reset waiting-sheen pause on re-map so a bar hidden during the pause resumes cleanly.
                inner.waiting_paused = false;
                inner.waiting_secs = 0.0;
                inner.last_frame_us = None;
                inner.last_ambient_us = None;
                attach_after_paint(&mut inner, w, &inner_rc, &coord_map);
                inner.has_fast_motion() || inner.wants_ambient()
            };
            coord_map.on_surface_mapped();
            if should_poke {
                poke_inner(&inner_rc, &armed_rc, &batch_rc, &coord_map);
            }
        });
        if widget.is_mapped() {
            let mut inner = self.inner.borrow_mut();
            attach_after_paint(&mut inner, widget, &self.inner, &self.coord);
        }
    }

    /// Registers the workspace canvas updated only when focus springs move.
    pub fn register_ws_target(&self, widget: &impl IsA<gtk::Widget>) {
        self.inner.borrow_mut().ws_target = Some(widget.upcast_ref::<gtk::Widget>().downgrade());
    }

    /// Registers per-lamp role targets so ticks only invalidate affected sub-layers.
    pub fn register_lamp_targets(
        &self,
        id: &str,
        backdrop: Option<&impl IsA<gtk::Widget>>,
        canvas: Option<&impl IsA<gtk::Widget>>,
        art: Option<&impl IsA<gtk::Widget>>,
        alloc: &impl IsA<gtk::Widget>,
    ) {
        let mut inner = self.inner.borrow_mut();
        let entry = inner.lamp_targets.entry(id.to_owned()).or_default();
        entry.backdrop = backdrop.map(|w| w.upcast_ref::<gtk::Widget>().downgrade());
        entry.canvas = canvas.map(|w| w.upcast_ref::<gtk::Widget>().downgrade());
        entry.art = art.map(|w| w.upcast_ref::<gtk::Widget>().downgrade());
        entry.alloc = Some(alloc.upcast_ref::<gtk::Widget>().downgrade());
        entry.last_sheen_visible = true;
    }

    /// Updates layout flags so `pop_age` and `flip_x` never invalidate hidden/unused targets.
    pub fn set_lamp_layout(&self, id: &str, has_visible_label: bool, has_canvas: bool) {
        if let Some(t) = self.inner.borrow_mut().lamp_targets.get_mut(id) {
            t.has_visible_label = has_visible_label;
            t.has_canvas = has_canvas;
        }
    }

    /// O(1) borrow-free check for `connect_get_child_position`.
    pub fn has_active_pop(&self) -> bool {
        self.active_pop_flag.get() > 0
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
                inner.ws_moving = false;
                false
            } else {
                let changed = (inner.ws_focus_x.target - x).abs() > 0.5
                    || (inner.ws_focus_w.target - width).abs() > 0.5;
                inner.ws_focus_x.target = x;
                inner.ws_focus_w.target = width;
                if changed {
                    inner.ws_moving = true;
                }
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
                    inner.refresh_pop_count();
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
                        let keep = entry.fill > 0.001;
                        inner.refresh_pop_count();
                        if keep {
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
            if !bg.get_visible() {
                bg.set_visible(true);
            }
            if bg.is_mapped() {
                bg.queue_draw();
            }
        }
        if let Some(bg) = hide_bg
            && bg.get_visible()
        {
            bg.set_visible(false);
        }
        if needs_poke {
            self.poke();
        }
    }

    /// Snaps a lamp's highlight curtain directly to `tone` (or removes it immediately)
    /// without running a rise/drain animation (used when flushing hidden state before show).
    pub fn set_highlight_immediate(&self, id: &str, tone: Option<LampTone>) {
        let (show_bg, hide_bg) = {
            let mut inner = self.inner.borrow_mut();
            let (show, hide) = match tone {
                Some(t) => {
                    inner.curtains.insert(
                        id.to_owned(),
                        CurtainState {
                            fill: 1.0,
                            target: 1.0,
                            tone: t,
                            ripple_age: None,
                            pop_age: None,
                        },
                    );
                    inner.refresh_pop_count();
                    (true, false)
                }
                None => {
                    inner.curtains.remove(id);
                    inner.refresh_pop_count();
                    (false, true)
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
            (bg_show, bg_hide)
        };
        if let Some(bg) = show_bg {
            if !bg.get_visible() {
                bg.set_visible(true);
            }
            if bg.is_mapped() {
                bg.queue_draw();
            }
        }
        if let Some(bg) = hide_bg
            && bg.get_visible()
        {
            bg.set_visible(false);
        }
    }

    /// Drops the highlights of lamps this surface no longer shows.
    pub fn retain_highlights(&self, keep: impl Fn(&str) -> bool) {
        let mut inner = self.inner.borrow_mut();
        inner.curtains.retain(|id, _| keep(id));
        inner.refresh_pop_count();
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

    /// Updates continuous ambient flags for a single lamp and manages waiting-sheen pause timers.
    pub fn set_lamp_ambient(&self, id: &str, amb: LampAmbient) {
        let needs_poke = {
            let mut inner = self.inner.borrow_mut();
            let prev = inner.ambient.get(id).copied().unwrap_or_default();
            if prev == amb {
                return;
            }
            let had_waiting = inner.waiting_sheen_count > 0;
            inner.apply_ambient_delta(prev, amb);
            if amb.is_idle() {
                inner.ambient.remove(id);
            } else {
                inner.ambient.insert(id.to_owned(), amb);
            }
            if let Some(t) = inner.lamp_targets.get_mut(id) {
                t.last_sheen_visible = true;
            }
            let has_waiting = inner.waiting_sheen_count > 0;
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
            let has_continuous = amb.sheen == SheenMode::Active || amb.art_playing;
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
        inner.active_sheen_count = 0;
        inner.waiting_sheen_count = 0;
        inner.art_playing_count = 0;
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

    /// Fetches `(phase, flip_x, pop_y, pop_scale)` in one `RefCell` borrow.
    pub fn instrument_motion(&self, id: &str) -> (f64, f64, f64, f64) {
        let inner = self.inner.borrow();
        let flip = if inner.flip_x.is_empty() {
            0.0
        } else {
            inner.flip_x.get(id).map_or(0.0, |s| s.value)
        };
        let (pop_y, pop_scale) = if self.active_pop_flag.get() == 0 {
            (0.0, 1.0)
        } else {
            inner
                .curtains
                .get(id)
                .and_then(|c| c.pop_age)
                .map_or((0.0, 1.0), |age| pop_curve(age / POP_DURATION_SECS))
        };
        (inner.pulse_phase, flip, pop_y, pop_scale)
    }

    pub fn pulse_phase(&self) -> f64 {
        self.inner.borrow().pulse_phase
    }

    /// Returns normalized diagonal sheen progress (`0.0..=1.0`), or `None` during a static pause.
    pub fn sheen_sweep_t(&self, mode: SheenMode, is_red: bool) -> Option<f64> {
        let inner = self.inner.borrow();
        sheen_t_for(
            inner.motion_secs,
            inner.waiting_secs,
            inner.waiting_paused,
            mode,
            is_red,
        )
    }

    /// Arms vsync tick callback if fast motion is active, otherwise arms the shared 33 ms ambient timer.
    pub fn poke(&self) {
        poke_inner(&self.inner, &self.armed_fast, &self.batch, &self.coord);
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
        disconnect_after_paint(&mut inner);
        inner.ws_target = None;
        inner.lamp_targets.clear();
        inner.ambient.clear();
        inner.active_sheen_count = 0;
        inner.waiting_sheen_count = 0;
        inner.art_playing_count = 0;
        inner.waiting_paused = false;
        inner.waiting_secs = 0.0;
        inner.pending_ambient_paint = false;
        inner.phase_target_us = 0;
        inner.next_ambient_due_us = 0;
        inner.last_frame_us = None;
        inner.last_ambient_us = None;
        inner.host = None;
        inner.mapped = false;
        inner.ws_moving = false;
        inner.active_pop_flag.set(0);
        self.armed_fast.set(false);
        drop(inner);
        self.coord.on_surface_unmapped();
    }
}

fn schedule_waiting_resume(
    inner: &mut AnimInner,
    inner_rc: &Rc<RefCell<AnimInner>>,
    armed_rc: &Rc<Cell<bool>>,
    batch_rc: &Rc<RefCell<DrawBatch>>,
    coord: &AmbientCoordinator,
    delay_ms: u64,
) {
    if let Some(old) = inner.resume_timer.take() {
        old.remove();
    }
    let inner_weak = Rc::downgrade(inner_rc);
    let armed_weak = Rc::downgrade(armed_rc);
    let batch_weak = Rc::downgrade(batch_rc);
    let coord_clone = coord.clone();
    let src = glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
        let (Some(inner_rc), Some(armed_rc), Some(batch_rc)) = (
            inner_weak.upgrade(),
            armed_weak.upgrade(),
            batch_weak.upgrade(),
        ) else {
            return;
        };
        let should_poke = {
            let mut inner = inner_rc.borrow_mut();
            inner.resume_timer = None;
            if inner.mapped && inner.waiting_sheen_count > 0 {
                inner.waiting_secs = 0.0;
                inner.waiting_paused = false;
                inner.last_ambient_us = None;
                true
            } else {
                false
            }
        };
        if should_poke {
            poke_inner(&inner_rc, &armed_rc, &batch_rc, &coord_clone);
        }
    });
    inner.resume_timer = Some(src);
}

fn poke_inner(
    inner_rc: &Rc<RefCell<AnimInner>>,
    armed_rc: &Rc<Cell<bool>>,
    batch_rc: &Rc<RefCell<DrawBatch>>,
    coord: &AmbientCoordinator,
) {
    let (mapped, need_fast, need_ambient, host) = {
        let inner = inner_rc.borrow();
        let host = inner.host.as_ref().and_then(glib::WeakRef::upgrade);
        (
            inner.mapped,
            inner.has_fast_motion(),
            inner.wants_ambient(),
            host,
        )
    };
    if !mapped {
        return;
    }
    if !need_fast {
        if need_ambient {
            coord.ensure_timer();
        }
        return;
    }
    if armed_rc.get() {
        return;
    }
    let Some(host) = host else { return };
    armed_rc.set(true);
    inner_rc.borrow_mut().last_frame_us = None;

    let inner_ref = Rc::clone(inner_rc);
    let armed_ref = Rc::clone(armed_rc);
    let batch_ref = Rc::clone(batch_rc);
    let coord_ref = coord.clone();
    let id = host.add_tick_callback(move |_, frame_clock| {
        let now_us = frame_clock.frame_time();
        let (still_fast, still_ambient) =
            step_fast(&inner_ref, &armed_ref, &batch_ref, &coord_ref, now_us);
        if !still_fast {
            armed_ref.set(false);
            let mut inner = inner_ref.borrow_mut();
            inner.tick_id = None;
            inner.last_frame_us = None;
            inner.pending_ambient_paint = false;
            inner.phase_target_us = 0;
            if still_ambient {
                inner.next_ambient_due_us = glib::monotonic_time() + AMBIENT_PERIOD_US;
            } else {
                inner.next_ambient_due_us = 0;
            }
            drop(inner);
            if still_ambient {
                coord_ref.ensure_timer();
            }
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
    inner_rc.borrow_mut().tick_id = Some(id);
}

fn step_fast(
    inner_rc: &Rc<RefCell<AnimInner>>,
    armed_rc: &Rc<Cell<bool>>,
    batch_rc: &Rc<RefCell<DrawBatch>>,
    coord: &AmbientCoordinator,
    now_us: i64,
) -> (bool, bool) {
    let res = {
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
        let mut batch = batch_rc.borrow_mut();
        let r = inner.advance_into(dt, ambient_dt, true, Some(&mut batch));
        if let Some(delay_ms) = r.schedule_waiting_resume_ms {
            schedule_waiting_resume(&mut inner, inner_rc, armed_rc, batch_rc, coord, delay_ms);
        }
        r
    };
    batch_rc.borrow_mut().flush();
    (res.fast_active, res.ambient_active)
}

fn disconnect_after_paint(inner: &mut AnimInner) {
    if let Some((fc_weak, sig_id)) = inner.after_paint_sig.take()
        && let Some(fc) = fc_weak.upgrade()
    {
        fc.disconnect(sig_id);
    }
}

fn attach_after_paint(
    inner: &mut AnimInner,
    widget: &gtk::Widget,
    inner_rc: &Rc<RefCell<AnimInner>>,
    coord: &AmbientCoordinator,
) {
    disconnect_after_paint(inner);
    let Some(fc) = widget.frame_clock() else {
        return;
    };
    let inner_weak = Rc::downgrade(inner_rc);
    let coord_cb = coord.clone();
    let sig = fc.connect_after_paint(move |clock| {
        let Some(irc) = inner_weak.upgrade() else {
            return;
        };
        let was_pending = irc.borrow().pending_ambient_paint;
        if was_pending {
            coord_cb.on_after_paint(&irc, clock);
        }
    });
    inner.after_paint_sig = Some((fc.downgrade(), sig));
}

fn step_ambient_only(
    inner_rc: &Rc<RefCell<AnimInner>>,
    armed_rc: &Rc<Cell<bool>>,
    batch_rc: &Rc<RefCell<DrawBatch>>,
    coord: &AmbientCoordinator,
    now_us: i64,
) -> (bool, bool, Option<u64>) {
    let (res, has_after_paint, had_pending) = {
        let mut inner = inner_rc.borrow_mut();
        if !inner.wants_ambient() {
            inner.pending_ambient_paint = false;
            return (false, false, None);
        }
        if inner.after_paint_sig.is_none()
            && let Some(host) = inner.host.as_ref().and_then(glib::WeakRef::upgrade)
        {
            attach_after_paint(&mut inner, &host, inner_rc, coord);
        }
        let adt = match inner.last_ambient_us {
            Some(prev) => ((now_us - prev).max(0) as f64 / 1_000_000.0).clamp(0.0, 0.5),
            None => 1.0 / 30.0,
        };
        inner.last_ambient_us = Some(now_us);
        let mut batch = batch_rc.borrow_mut();
        let r = inner.advance_into(adt, Some(adt), false, Some(&mut batch));
        let pending = batch.has_pending_draw();
        if let Some(delay_ms) = r.schedule_waiting_resume_ms {
            schedule_waiting_resume(&mut inner, inner_rc, armed_rc, batch_rc, coord, delay_ms);
        }
        (r, inner.after_paint_sig.is_some(), pending)
    };
    let did_queue = batch_rc.borrow_mut().flush();
    let did_draw = did_queue && has_after_paint;
    if did_draw {
        let mut inner = inner_rc.borrow_mut();
        inner.pending_ambient_paint = true;
        inner.next_ambient_due_us = 0;
    } else if had_pending && !did_queue {
        inner_rc.borrow_mut().pending_ambient_paint = false;
    }
    (res.ambient_active, did_draw, res.next_ambient_hint_ms)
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
        inner.refresh_pop_count();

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
        assert_eq!(inner.active_pop_flag.get(), 0);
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
        let amb = LampAmbient {
            sheen: SheenMode::Waiting,
            art_playing: false,
        };
        inner.apply_ambient_delta(LampAmbient::default(), amb);
        inner.ambient.insert("waybill".into(), amb);
        assert!(!inner.has_fast_motion());
        assert!(inner.wants_ambient());

        let mut paused_at = None;
        for i in 0..60 {
            let res = inner.advance_into(0.04, Some(0.04), true, None);
            if let Some(ms) = res.schedule_waiting_resume_ms {
                assert!(!res.fast_active);
                assert!(!res.ambient_active);
                assert!((1500..=1700).contains(&ms));
                paused_at = Some(i);
                break;
            }
        }
        assert!(paused_at.is_some());
        assert!(inner.waiting_paused);
        assert!(!inner.wants_ambient());
    }

    #[test]
    fn off_screen_sheen_band_detection_skips_edges() {
        assert!(!sheen_band_in_bounds(240.0, 28.0, 0.0));
        assert!(sheen_band_in_bounds(240.0, 28.0, 0.5));
        assert!(!sheen_band_in_bounds(240.0, 28.0, 1.0));
    }

    #[test]
    fn dpms_off_clock_does_not_block_live_clock() {
        let coord = AmbientCoordinator::new();
        let c1 = AnimClock::new_with_coordinator(coord.clone());
        let c2 = AnimClock::new_with_coordinator(coord.clone());
        let amb = LampAmbient {
            sheen: SheenMode::Active,
            art_playing: false,
        };
        {
            let mut b1 = c1.inner.borrow_mut();
            b1.apply_ambient_delta(LampAmbient::default(), amb);
            b1.ambient.insert("s".into(), amb);
            b1.pending_ambient_paint = true; // simulated DPMS-off monitor awaiting paint forever
        }
        {
            let mut b2 = c2.inner.borrow_mut();
            b2.apply_ambient_delta(LampAmbient::default(), amb);
            b2.ambient.insert("s".into(), amb);
            b2.pending_ambient_paint = false;
            b2.next_ambient_due_us = 100_000;
        }
        let clocks = &coord.inner.borrow().clocks;
        assert_eq!(compute_earliest_due_us(clocks, 50_000), Some(100_000));
        assert!(!should_step_clock(&c1.inner.borrow(), false, 100_000));
        assert!(should_step_clock(&c2.inner.borrow(), false, 100_000));
    }

    #[test]
    fn pixel_spring_settles_sooner_than_normalized_tolerance() {
        let mut norm = SpringState::at(0.0);
        norm.target = 240.0;
        let mut px = norm;
        let mut norm_frames = 0;
        let mut px_frames = 0;
        for _ in 0..200 {
            if !norm.step(SpringSpec::PANEL, 1.0 / 60.0) {
                norm_frames += 1;
            }
            if !px.step_with(SpringSpec::PANEL, 1.0 / 60.0, PX_POS_EPS, PX_VEL_EPS) {
                px_frames += 1;
            }
        }
        assert!(px_frames < norm_frames);
        assert!(px_frames <= 45, "px_frames={px_frames}");
    }
}
