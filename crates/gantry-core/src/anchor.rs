//! Exact widget-rect to `bar_anchor::Anchor` conversion.

use crate::config::BarPosition;
use bar_anchor::{Anchor, Edge};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WidgetRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Converts a clicked widget's coordinates inside Gantry's bar surface into a
/// monitor-local logical [`Anchor`] for `bar_anchor::handoff`.
pub fn build_anchor(
    monitor: Option<String>,
    position: BarPosition,
    edge_margin: f64,
    surface_rect: WidgetRect,
    monitor_size: (f64, f64),
    reserved: [f64; 4],
) -> Anchor {
    let (mw, mh) = monitor_size;
    let edge = match position {
        BarPosition::Top => Edge::Top,
        BarPosition::Bottom => Edge::Bottom,
    };
    let cx = surface_rect.x + surface_rect.width / 2.0;
    let cy = match edge {
        Edge::Top => edge_margin + surface_rect.y + surface_rect.height / 2.0,
        Edge::Bottom => (mh - reserved[3]).max(0.0) + surface_rect.y + surface_rect.height / 2.0,
        Edge::Left | Edge::Right => surface_rect.y + surface_rect.height / 2.0,
    };
    let x = reserved[0] + cx;
    Anchor {
        monitor,
        edge,
        x,
        y: cy,
        width: mw,
        height: mh,
        reserved,
        center: false,
        physical: false,
        inset: edge_margin.max(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_bottom_and_top_anchors() {
        let rect = WidgetRect {
            x: 1800.0,
            y: 4.0,
            width: 40.0,
            height: 26.0,
        };
        let a = build_anchor(
            Some("DP-3".into()),
            BarPosition::Bottom,
            6.0,
            rect,
            (2560.0, 1440.0),
            [0.0, 0.0, 0.0, 40.0],
        );
        assert_eq!(a.edge, Edge::Bottom);
        assert_eq!(a.x, 1820.0);
        assert_eq!(a.y, 1417.0);
        assert_eq!(a.inset, 6.0);

        let top = build_anchor(
            Some("DP-2".into()),
            BarPosition::Top,
            6.0,
            rect,
            (2560.0, 1440.0),
            [0.0, 40.0, 0.0, 0.0],
        );
        assert_eq!(top.edge, Edge::Top);
        assert_eq!(top.y, 23.0);
    }

    #[test]
    fn accounts_for_left_margin_and_dynamic_surface_height() {
        let left_margin = 6.0;
        let live_h = 56.0;
        let edge_margin = 6.0;
        let reserved = [0.0, 0.0, 0.0, live_h + edge_margin];
        let rect = WidgetRect {
            x: 1800.0 + left_margin,
            y: 22.0,
            width: 40.0,
            height: 30.0,
        };
        let a = build_anchor(
            Some("DP-2".into()),
            BarPosition::Bottom,
            edge_margin,
            rect,
            (2560.0, 1440.0),
            reserved,
        );
        assert_eq!(a.x, 1826.0);
        assert_eq!(a.y, 1415.0);
        assert_eq!(a.reserved, [0.0, 0.0, 0.0, 62.0]);
    }
}
