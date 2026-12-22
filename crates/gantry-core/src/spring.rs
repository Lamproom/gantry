//! Damped-spring physics matching `bar-anchor/src/motion.rs`.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringSpec {
    pub stiffness: f64,
    pub damping: f64,
}

impl SpringSpec {
    /// Drawer unfold (`bar_anchor::motion::Motion::PANEL`).
    pub const PANEL: Self = Self {
        stiffness: 340.0,
        damping: 24.0,
    };
    /// Staggered drawer rows (`bar_anchor::motion::Motion::ROW`).
    pub const ROW: Self = Self {
        stiffness: 420.0,
        damping: 26.0,
    };
    /// Urgent lamp vertical kick (`bar_anchor::motion::Motion::NUDGE`).
    pub const NUDGE: Self = Self {
        stiffness: 600.0,
        damping: 18.0,
    };

    /// Stagger offset in milliseconds matching `bar_anchor::motion::stagger`.
    pub fn row_stagger_ms(n: usize) -> u32 {
        70 + n.min(24) as u32 * 26
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringState {
    pub value: f64,
    pub velocity: f64,
    pub target: f64,
}

impl SpringState {
    pub fn at(value: f64) -> Self {
        Self {
            value,
            velocity: 0.0,
            target: value,
        }
    }

    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() < 0.002 && self.velocity.abs() < 0.002
    }

    /// Advances the spring by `dt` seconds using 4 sub-steps for stability.
    /// Returns `true` when settled so GTK's frame clock can pause at 0 Hz.
    pub fn step(&mut self, spec: SpringSpec, dt: f64) -> bool {
        let clamped = dt.clamp(0.0, 0.05);
        let h = clamped / 4.0;
        for _ in 0..4 {
            let accel = -spec.stiffness * (self.value - self.target) - spec.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
        }
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_spring_converges_and_settles() {
        let mut s = SpringState::at(0.0);
        s.target = 1.0;
        let mut settled = false;
        for _ in 0..120 {
            if s.step(SpringSpec::PANEL, 1.0 / 60.0) {
                settled = true;
                break;
            }
        }
        assert!(settled);
        assert_eq!(s.value, 1.0);
        assert_eq!(s.velocity, 0.0);
        assert_eq!(SpringSpec::row_stagger_ms(0), 70);
        assert_eq!(SpringSpec::row_stagger_ms(3), 148);
    }

    #[test]
    fn nudge_and_row_springs_settle() {
        let mut nudge = SpringState::at(1.0);
        nudge.velocity = 3.2;
        nudge.target = 0.0;
        let mut ok = false;
        for _ in 0..120 {
            if nudge.step(SpringSpec::NUDGE, 1.0 / 60.0) {
                ok = true;
                break;
            }
        }
        assert!(ok);
        assert_eq!(nudge.value, 0.0);

        let mut row = SpringState::at(0.0);
        row.target = 1.0;
        let mut ok_row = false;
        for _ in 0..120 {
            if row.step(SpringSpec::ROW, 1.0 / 60.0) {
                ok_row = true;
                break;
            }
        }
        assert!(ok_row);
    }
}
