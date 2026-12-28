//! Priority-weighted horizontal overflow solver.
//!
//! Lower `priority` shrinks first (`window` before `tannoy.text` before
//! `timetable.event`), keeping fixed lamps and the clock readable on narrow
//! monitors.

#[derive(Debug, Clone, PartialEq)]
pub struct OverflowSlot {
    pub id: String,
    pub min_w: f64,
    pub pref_w: f64,
    pub priority: u32,
}

/// Allocation-free overflow slot for fixed-size stack solving.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlexSlot {
    pub min_w: f64,
    pub pref_w: f64,
    pub priority: u32,
}

/// Allocates widths within `budget` without heap allocation, shrinking
/// lowest-priority slots first down to `min_w`.
pub fn solve_widths_array<const N: usize>(budget: f64, slots: &[FlexSlot; N]) -> [f64; N] {
    let mut widths = [0.0; N];
    let mut total = 0.0;
    for i in 0..N {
        let w = slots[i].pref_w.max(slots[i].min_w);
        widths[i] = w;
        total += w;
    }
    if total <= budget {
        return widths;
    }
    let mut deficit = total - budget;
    let mut order = [0usize; N];
    for (i, slot) in order.iter_mut().enumerate() {
        *slot = i;
    }
    order.sort_by_key(|&i| slots[i].priority);
    for idx in order {
        if deficit <= 0.0 {
            break;
        }
        let room = (widths[idx] - slots[idx].min_w).max(0.0);
        let take = room.min(deficit);
        widths[idx] -= take;
        deficit -= take;
    }
    widths
}

/// Allocates widths within `budget`, shrinking lowest-priority slots first down
/// to `min_w`.
pub fn solve_widths(budget: f64, slots: &[OverflowSlot]) -> Vec<f64> {
    let mut widths: Vec<f64> = slots.iter().map(|s| s.pref_w.max(s.min_w)).collect();
    let total: f64 = widths.iter().sum();
    if total <= budget {
        return widths;
    }
    let mut deficit = total - budget;

    let mut order: Vec<usize> = (0..slots.len()).collect();
    order.sort_by_key(|&i| slots[i].priority);

    for idx in order {
        if deficit <= 0.0 {
            break;
        }
        let room = (widths[idx] - slots[idx].min_w).max(0.0);
        let take = room.min(deficit);
        widths[idx] -= take;
        deficit -= take;
    }
    widths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_widths_alone_when_space_fits() {
        let slots = vec![
            OverflowSlot {
                id: "window".into(),
                min_w: 0.0,
                pref_w: 240.0,
                priority: 10,
            },
            OverflowSlot {
                id: "clock".into(),
                min_w: 60.0,
                pref_w: 120.0,
                priority: 90,
            },
        ];
        assert_eq!(solve_widths(500.0, &slots), vec![240.0, 120.0]);
    }

    #[test]
    fn shrinks_lowest_priority_first_preserving_clock() {
        let slots = vec![
            OverflowSlot {
                id: "window".into(),
                min_w: 0.0,
                pref_w: 240.0,
                priority: 10,
            },
            OverflowSlot {
                id: "tannoy".into(),
                min_w: 24.0,
                pref_w: 180.0,
                priority: 30,
            },
            OverflowSlot {
                id: "clock".into(),
                min_w: 60.0,
                pref_w: 120.0,
                priority: 90,
            },
        ];
        // Total 540, budget 260 => deficit 280: window drops 240->0, tannoy drops 180->140, clock untouched.
        assert_eq!(solve_widths(260.0, &slots), vec![0.0, 140.0, 120.0]);
        // Extreme deficit stops cleanly at each slot's min_w.
        assert_eq!(solve_widths(10.0, &slots), vec![0.0, 24.0, 60.0]);
    }
}
