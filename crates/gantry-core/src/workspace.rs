//! Compositor-agnostic workspace, window and scrolling-tape models plus Hyprland JSON parsers.

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AppShape {
    Browser,
    Code,
    Term,
    Comms,
    Game,
    Agent,
    Other,
}

/// Maps a window class to a geometric shape category for the shape-grammar workspace mode.
pub fn window_class_shape(class: &str) -> AppShape {
    let low = class.to_ascii_lowercase();
    if low.contains("chrome") || low.contains("firefox") || low.contains("chromium") {
        AppShape::Browser
    } else if low.contains("t3code") || low.contains("claude") {
        AppShape::Agent
    } else if low.contains("slack") || low.contains("discord") || low.contains("zoom") {
        AppShape::Comms
    } else if low.contains("godot") || low.contains("blender") || low.contains("steam") {
        AppShape::Game
    } else if low.contains("neovide") || low.contains("nvim") || low.contains("code") {
        AppShape::Code
    } else if low.contains("kitty") || low.contains("foot") || low.contains("term") {
        AppShape::Term
    } else {
        AppShape::Other
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MonitorInfo {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub reserved: [f64; 4],
    pub active_workspace_id: i64,
    pub focused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WorkspaceInfo {
    pub id: i64,
    pub name: String,
    pub monitor: String,
    pub windows: usize,
    pub active: bool,
    pub urgent: bool,
    pub has_fullscreen: bool,
    pub last_window_title: String,
    pub tiled_layout: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientInfo {
    pub address: String,
    pub workspace_id: i64,
    pub monitor_id: i64,
    pub class: String,
    pub title: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub floating: bool,
    pub visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TapeColumn {
    pub address: String,
    pub class: String,
    pub shape: AppShape,
    /// Fractional share of the monitor's logical width (e.g. `0.33`, `0.50`, `0.67`, `1.0`).
    pub width_ratio: f64,
    /// Column left edge relative to the visible monitor viewport in ratios.
    pub offset_ratio: f64,
    /// True if any part of the column overlaps `[0.0, 1.0]`.
    pub in_viewport: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspaceSnapshot {
    pub monitors: Vec<MonitorInfo>,
    pub workspaces: Vec<WorkspaceInfo>,
    pub clients: Vec<ClientInfo>,
}

#[derive(Debug, Deserialize)]
struct HyprMonitorRef {
    id: i64,
}

#[derive(Debug, Deserialize)]
struct HyprMonitorRaw {
    name: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    #[serde(default = "one")]
    scale: f64,
    #[serde(default)]
    reserved: Vec<f64>,
    #[serde(rename = "activeWorkspace")]
    active_workspace: Option<HyprMonitorRef>,
    #[serde(default)]
    focused: bool,
}

fn one() -> f64 {
    1.0
}

#[derive(Debug, Deserialize)]
struct HyprWorkspaceRaw {
    id: i64,
    name: String,
    #[serde(default)]
    monitor: String,
    #[serde(default)]
    windows: usize,
    #[serde(default, rename = "hasfullscreen")]
    has_fullscreen: bool,
    #[serde(default, rename = "lastwindowtitle")]
    last_window_title: String,
    #[serde(default, rename = "tiledLayout")]
    tiled_layout: String,
}

#[derive(Debug, Deserialize)]
struct HyprClientWsRef {
    id: i64,
}

#[derive(Debug, Deserialize)]
struct HyprClientRaw {
    address: String,
    workspace: HyprClientWsRef,
    #[serde(default)]
    monitor: i64,
    #[serde(default)]
    class: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    at: [f64; 2],
    #[serde(default)]
    size: [f64; 2],
    #[serde(default)]
    floating: bool,
    #[serde(default)]
    visible: bool,
    #[serde(default)]
    mapped: bool,
}

pub fn parse_hypr_monitors(json: &str) -> Result<Vec<MonitorInfo>> {
    let raw: Vec<HyprMonitorRaw> = serde_json::from_str(json)?;
    Ok(raw
        .into_iter()
        .map(|m| {
            let mut reserved = [0.0; 4];
            for (i, v) in m.reserved.iter().take(4).enumerate() {
                reserved[i] = *v;
            }
            MonitorInfo {
                name: m.name,
                x: m.x,
                y: m.y,
                width: (m.width / m.scale.max(0.01)).round(),
                height: (m.height / m.scale.max(0.01)).round(),
                scale: m.scale,
                reserved,
                active_workspace_id: m.active_workspace.map_or(1, |w| w.id),
                focused: m.focused,
            }
        })
        .collect())
}

pub fn parse_hypr_workspaces(json: &str, monitors: &[MonitorInfo]) -> Result<Vec<WorkspaceInfo>> {
    let raw: Vec<HyprWorkspaceRaw> = serde_json::from_str(json)?;
    let mut list: Vec<WorkspaceInfo> = raw
        .into_iter()
        .filter(|w| w.id > 0)
        .map(|w| {
            let active = monitors
                .iter()
                .any(|m| m.name == w.monitor && m.active_workspace_id == w.id);
            WorkspaceInfo {
                id: w.id,
                name: w.name,
                monitor: w.monitor,
                windows: w.windows,
                active,
                urgent: false,
                has_fullscreen: w.has_fullscreen,
                last_window_title: w.last_window_title,
                tiled_layout: w.tiled_layout,
            }
        })
        .collect();
    list.sort_by_key(|w| w.id);
    Ok(list)
}

pub fn parse_hypr_clients(json: &str) -> Result<Vec<ClientInfo>> {
    let raw: Vec<HyprClientRaw> = serde_json::from_str(json)?;
    Ok(raw
        .into_iter()
        .filter(|c| c.mapped && c.workspace.id > 0)
        .map(|c| ClientInfo {
            address: c.address,
            workspace_id: c.workspace.id,
            monitor_id: c.monitor,
            class: c.class,
            title: c.title,
            x: c.at[0],
            y: c.at[1],
            width: c.size[0],
            height: c.size[1],
            floating: c.floating,
            visible: c.visible,
        })
        .collect())
}

/// Computes normalized scrolling-tape columns for `workspace_id` on a monitor
/// of width `monitor_w`.
pub fn compute_tape_columns(
    clients: &[ClientInfo],
    workspace_id: i64,
    monitor_w: f64,
) -> Vec<TapeColumn> {
    let denom = monitor_w.max(1.0);
    let mut cols: Vec<TapeColumn> = clients
        .iter()
        .filter(|c| c.workspace_id == workspace_id && !c.floating)
        .map(|c| {
            let offset_ratio = c.x / denom;
            let width_ratio = (c.width / denom).clamp(0.08, 1.5);
            let in_viewport = offset_ratio < 1.0 && (offset_ratio + width_ratio) > 0.0;
            TapeColumn {
                address: c.address.clone(),
                class: c.class.clone(),
                shape: window_class_shape(&c.class),
                width_ratio,
                offset_ratio,
                in_viewport,
            }
        })
        .collect();
    cols.sort_by(|a, b| a.offset_ratio.total_cmp(&b.offset_ratio));
    cols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_monitors_workspaces_and_scrolling_tape_columns() {
        let mon_json = r#"[{"name":"DP-3","x":0,"y":0,"width":2560,"height":1440,"scale":1.0,"reserved":[0,0,0,40],"activeWorkspace":{"id":4},"focused":true}]"#;
        let ws_json = r#"[{"id":4,"name":"4","monitor":"DP-3","windows":3,"hasfullscreen":false,"lastwindowtitle":"T3 Code","tiledLayout":"scrolling"}]"#;
        let cl_json = r#"[
            {"address":"0x1","workspace":{"id":4},"monitor":0,"class":"com.t3tools.T3Code","title":"T3","at":[0,0],"size":[1280,1400],"floating":false,"visible":true,"mapped":true},
            {"address":"0x2","workspace":{"id":4},"monitor":0,"class":"neovide","title":"nvim","at":[1280,0],"size":[1280,1400],"floating":false,"visible":true,"mapped":true},
            {"address":"0x3","workspace":{"id":4},"monitor":0,"class":"kitty","title":"sh","at":[2560,0],"size":[853,1400],"floating":false,"visible":false,"mapped":true}
        ]"#;
        let mons = parse_hypr_monitors(mon_json).unwrap();
        let ws = parse_hypr_workspaces(ws_json, &mons).unwrap();
        let clients = parse_hypr_clients(cl_json).unwrap();
        assert!(ws[0].active);
        assert_eq!(ws[0].tiled_layout, "scrolling");

        let cols = compute_tape_columns(&clients, 4, mons[0].width);
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].shape, AppShape::Agent);
        assert!(cols[0].in_viewport);
        assert!(cols[1].in_viewport);
        assert!(!cols[2].in_viewport);
        assert!((cols[2].width_ratio - 0.333).abs() < 0.01);
    }
}
