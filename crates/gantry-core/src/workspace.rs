//! Compositor-agnostic workspace, window and scrolling-tape models plus Hyprland JSON parsers.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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
    pub urgent_addresses: Vec<String>,
    pub active_window_address: Option<String>,
    pub active_window_title: Option<String>,
    pub active_window_class: Option<String>,
    pub heat: BTreeMap<i64, f64>,
}

/// Coalesced Hyprland `.socket2.sock` event kinds that affect the bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HyprEvent {
    Workspace,
    FocusedMon,
    WindowChange,
    Urgent(String),
    Fullscreen,
    MonitorChange,
    Title,
}

/// Parses one `EVENT>>PAYLOAD` line from Hyprland's `.socket2.sock`.
pub fn parse_hypr_event(line: &str) -> Option<HyprEvent> {
    let trimmed = line.trim();
    let (kind, payload) = trimmed.split_once(">>")?;
    match kind {
        "workspace" | "workspacev2" | "createworkspace" | "createworkspacev2"
        | "destroyworkspace" | "destroyworkspacev2" | "moveworkspace" | "moveworkspacev2"
        | "renameworkspace" | "activespecial" => Some(HyprEvent::Workspace),
        "focusedmon" | "focusedmonv2" => Some(HyprEvent::FocusedMon),
        "openwindow" | "closewindow" | "movewindow" | "movewindowv2" | "changefloatingmode"
        | "activewindow" | "activewindowv2" => Some(HyprEvent::WindowChange),
        "urgent" => Some(HyprEvent::Urgent(payload.trim().to_owned())),
        "fullscreen" => Some(HyprEvent::Fullscreen),
        "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" => {
            Some(HyprEvent::MonitorChange)
        }
        "windowtitle" | "windowtitlev2" => Some(HyprEvent::Title),
        _ => None,
    }
}

/// Checks whether a workspace name matches ignore patterns without pulling in regex.
/// Supports `^1[1-9]$`, `^[2-9][0-9]+$`, exact names, and `special:` prefixes.
pub fn workspace_ignored(name: &str, patterns: &[String]) -> bool {
    let num = name.parse::<i64>().ok();
    for pat in patterns {
        match pat.as_str() {
            "^1[1-9]$" => {
                if let Some(n) = num
                    && (11..=19).contains(&n)
                {
                    return true;
                }
            }
            "^[2-9][0-9]+$" => {
                if let Some(n) = num
                    && n >= 20
                {
                    return true;
                }
            }
            other => {
                let clean = other.trim_start_matches('^').trim_end_matches('$');
                if name == clean
                    || (other.ends_with('*') && name.starts_with(clean.trim_end_matches('*')))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Mirrors the Waybar window-title rewrites with crisp icon prefixes.
pub fn rewrite_window_title(class: &str, title: &str) -> String {
    let t = title.trim();
    if t.is_empty() {
        return String::new();
    }
    if let Some(rest) = t.strip_suffix(" - Google Chrome") {
        return format!("  {rest}");
    }
    if let Some(rest) = t.strip_suffix(" - Discord") {
        return format!("  {rest}");
    }
    if let Some(rest) = t.strip_suffix(" - Digital Turbine - Slack") {
        return format!("  {rest}");
    }
    if let Some(rest) = t.strip_suffix(" - Slack") {
        return format!("  {rest}");
    }
    if let Some(rest) = t.strip_prefix("nate@FROSTYARCH:") {
        return format!("  {rest}");
    }
    if t.starts_with("~/") {
        return format!("  {t}");
    }
    if t.starts_with("T3 Code") || class.eq_ignore_ascii_case("com.t3tools.T3Code") {
        return "  T3 Code".into();
    }
    if t == "vit" || t == "Waybill" || class == "io.github.nathanielinman.Waybill" {
        return "  tasks".into();
    }
    t.to_owned()
}

/// Extracts workspace IDs from Points' tooltip line (`Muted workspaces: 10, 3`).
pub fn parse_muted_workspaces(points_tooltip: &str) -> Vec<i64> {
    let mut out = Vec::new();
    for line in points_tooltip.lines() {
        if let Some(rest) = line.trim().strip_prefix("Muted workspaces:") {
            for tok in rest.split([',', ' ', '\t']) {
                if let Ok(id) = tok.trim().parse::<i64>()
                    && !out.contains(&id)
                {
                    out.push(id);
                }
            }
        }
    }
    out.sort_unstable();
    out
}

/// Parses `j/activewindow` into `(address, class, title)`.
pub fn parse_hypr_active_window(json: &str) -> Option<(String, String, String)> {
    #[derive(Deserialize)]
    struct Raw {
        #[serde(default)]
        address: String,
        #[serde(default)]
        class: String,
        #[serde(default)]
        title: String,
    }
    let raw: Raw = serde_json::from_str(json).ok()?;
    if raw.address.is_empty() && raw.title.is_empty() {
        return None;
    }
    Some((raw.address, raw.class, raw.title))
}

/// Parses sway `GET_OUTPUTS`, `GET_WORKSPACES` and `GET_TREE` JSON replies into
/// a unified `WorkspaceSnapshot`.
pub fn parse_sway_snapshot(
    outputs_json: &str,
    workspaces_json: &str,
    tree_json: &str,
) -> Result<WorkspaceSnapshot> {
    #[derive(Deserialize)]
    struct SwayRect {
        #[serde(default)]
        x: f64,
        #[serde(default)]
        y: f64,
        #[serde(default)]
        width: f64,
        #[serde(default)]
        height: f64,
    }
    #[derive(Deserialize)]
    struct SwayOut {
        name: String,
        #[serde(default)]
        active: bool,
        #[serde(default)]
        focused: bool,
        rect: SwayRect,
        #[serde(default)]
        current_workspace: Option<String>,
    }
    #[derive(Deserialize)]
    struct SwayWs {
        #[serde(default)]
        num: i64,
        name: String,
        #[serde(default)]
        output: String,
        #[serde(default)]
        focused: bool,
        #[serde(default)]
        urgent: bool,
    }
    #[derive(Deserialize)]
    struct SwayNode {
        #[serde(default)]
        id: i64,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        app_id: Option<String>,
        #[serde(default)]
        focused: bool,
        #[serde(default)]
        urgent: bool,
        #[serde(default)]
        fullscreen_mode: i64,
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        num: Option<i64>,
        #[serde(default)]
        rect: Option<SwayRect>,
        #[serde(default)]
        nodes: Vec<SwayNode>,
        #[serde(default)]
        floating_nodes: Vec<SwayNode>,
    }

    let raw_outs: Vec<SwayOut> = serde_json::from_str(outputs_json)?;
    let raw_ws: Vec<SwayWs> = serde_json::from_str(workspaces_json).unwrap_or_default();
    let tree: Option<SwayNode> = serde_json::from_str(tree_json).ok();

    let monitors: Vec<MonitorInfo> = raw_outs
        .into_iter()
        .filter(|o| o.active)
        .map(|o| {
            let active_id = o
                .current_workspace
                .as_deref()
                .and_then(|n| raw_ws.iter().find(|w| w.name == n).map(|w| w.num))
                .unwrap_or(1);
            MonitorInfo {
                name: o.name,
                x: o.rect.x,
                y: o.rect.y,
                width: o.rect.width,
                height: o.rect.height,
                scale: 1.0,
                reserved: [0.0; 4],
                active_workspace_id: active_id,
                focused: o.focused,
            }
        })
        .collect();

    let mut clients = Vec::new();
    let mut active_win: Option<(String, String, String)> = None;
    let mut urgent_addrs = Vec::new();
    let mut ws_counts: BTreeMap<i64, usize> = BTreeMap::new();
    let mut ws_fullscreen: BTreeMap<i64, bool> = BTreeMap::new();
    let mut ws_last_title: BTreeMap<i64, String> = BTreeMap::new();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        node: &SwayNode,
        cur_ws: Option<i64>,
        floating: bool,
        clients: &mut Vec<ClientInfo>,
        active_win: &mut Option<(String, String, String)>,
        urgent_addrs: &mut Vec<String>,
        ws_counts: &mut BTreeMap<i64, usize>,
        ws_fullscreen: &mut BTreeMap<i64, bool>,
        ws_last_title: &mut BTreeMap<i64, String>,
    ) {
        let next_ws = if node.kind == "workspace" {
            node.num.filter(|n| *n > 0)
        } else {
            cur_ws
        };
        if let (Some(ws_id), Some(app)) = (next_ws, node.app_id.as_deref()) {
            let title = node.name.clone().unwrap_or_default();
            let addr = node.id.to_string();
            let r = node.rect.as_ref();
            *ws_counts.entry(ws_id).or_insert(0) += 1;
            if node.fullscreen_mode > 0 {
                ws_fullscreen.insert(ws_id, true);
            }
            if node.urgent {
                urgent_addrs.push(addr.clone());
            }
            if node.focused {
                *active_win = Some((addr.clone(), app.to_owned(), title.clone()));
                ws_last_title.insert(ws_id, title.clone());
            } else {
                ws_last_title.entry(ws_id).or_insert_with(|| title.clone());
            }
            clients.push(ClientInfo {
                address: addr,
                workspace_id: ws_id,
                monitor_id: 0,
                class: app.to_owned(),
                title,
                x: r.map_or(0.0, |v| v.x),
                y: r.map_or(0.0, |v| v.y),
                width: r.map_or(800.0, |v| v.width),
                height: r.map_or(600.0, |v| v.height),
                floating,
                visible: true,
            });
        }
        for child in &node.nodes {
            walk(
                child,
                next_ws,
                floating,
                clients,
                active_win,
                urgent_addrs,
                ws_counts,
                ws_fullscreen,
                ws_last_title,
            );
        }
        for child in &node.floating_nodes {
            walk(
                child,
                next_ws,
                true,
                clients,
                active_win,
                urgent_addrs,
                ws_counts,
                ws_fullscreen,
                ws_last_title,
            );
        }
    }

    if let Some(root) = &tree {
        walk(
            root,
            None,
            false,
            &mut clients,
            &mut active_win,
            &mut urgent_addrs,
            &mut ws_counts,
            &mut ws_fullscreen,
            &mut ws_last_title,
        );
    }

    let mut workspaces: Vec<WorkspaceInfo> = raw_ws
        .into_iter()
        .filter(|w| w.num > 0)
        .map(|w| {
            let active = w.focused
                || monitors
                    .iter()
                    .any(|m| m.name == w.output && m.active_workspace_id == w.num);
            WorkspaceInfo {
                id: w.num,
                name: w.name,
                monitor: w.output,
                windows: ws_counts.get(&w.num).copied().unwrap_or(0),
                active,
                urgent: w.urgent,
                has_fullscreen: ws_fullscreen.get(&w.num).copied().unwrap_or(false),
                last_window_title: ws_last_title.remove(&w.num).unwrap_or_default(),
                tiled_layout: "sway".into(),
            }
        })
        .collect();
    workspaces.sort_by_key(|w| w.id);

    Ok(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses: urgent_addrs,
        active_window_address: active_win.as_ref().map(|(a, _, _)| a.clone()),
        active_window_class: active_win.as_ref().map(|(_, c, _)| c.clone()),
        active_window_title: active_win.as_ref().map(|(_, _, t)| t.clone()),
        heat: BTreeMap::new(),
    })
}

/// Parses niri `Outputs`, `Workspaces` and `Windows` JSON replies into a
/// unified `WorkspaceSnapshot`.
pub fn parse_niri_snapshot(
    outputs_json: &str,
    workspaces_json: &str,
    windows_json: &str,
) -> Result<WorkspaceSnapshot> {
    #[derive(Deserialize)]
    struct NiriLogical {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        #[serde(default = "one")]
        scale: f64,
    }
    #[derive(Deserialize)]
    struct NiriOutput {
        name: String,
        logical: Option<NiriLogical>,
    }
    #[derive(Deserialize)]
    struct NiriWs {
        id: u64,
        #[serde(default)]
        idx: i64,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        is_active: bool,
        #[serde(default)]
        is_focused: bool,
        #[serde(default)]
        is_urgent: bool,
    }
    #[derive(Deserialize)]
    struct NiriWin {
        id: u64,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        app_id: Option<String>,
        #[serde(default)]
        workspace_id: Option<u64>,
        #[serde(default)]
        is_focused: bool,
        #[serde(default)]
        is_floating: bool,
        #[serde(default)]
        is_urgent: bool,
    }

    let out_val: serde_json::Value = serde_json::from_str(outputs_json)?;
    let outs_map: BTreeMap<String, NiriOutput> = out_val
        .pointer("/Ok/Outputs")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let ws_val: serde_json::Value = serde_json::from_str(workspaces_json).unwrap_or_default();
    let raw_ws: Vec<NiriWs> = ws_val
        .pointer("/Ok/Workspaces")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let win_val: serde_json::Value = serde_json::from_str(windows_json).unwrap_or_default();
    let raw_wins: Vec<NiriWin> = win_val
        .pointer("/Ok/Windows")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let mut used: BTreeSet<i64> = BTreeSet::new();
    let mut ws_id_to_idx: BTreeMap<u64, i64> = BTreeMap::new();
    let mut rest: Vec<&NiriWs> = Vec::new();
    let mut ordered: Vec<&NiriWs> = raw_ws.iter().collect();
    ordered.sort_by_key(|w| (w.output.as_deref().unwrap_or(""), w.idx, w.id));
    for w in ordered {
        if let Some(n) = w
            .name
            .as_deref()
            .map(str::trim)
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|n| *n >= 1)
            && used.insert(n)
        {
            ws_id_to_idx.insert(w.id, n);
        } else {
            rest.push(w);
        }
    }
    for w in rest {
        let preferred = w.idx.max(1);
        let assigned = if used.insert(preferred) {
            preferred
        } else {
            let next = used.iter().next_back().copied().unwrap_or(0) + 1;
            used.insert(next);
            next
        };
        ws_id_to_idx.insert(w.id, assigned);
    }

    let monitors: Vec<MonitorInfo> = outs_map
        .into_values()
        .filter_map(|o| {
            let l = o.logical?;
            let active_id = raw_ws
                .iter()
                .find(|w| w.output.as_deref() == Some(o.name.as_str()) && w.is_active)
                .and_then(|w| ws_id_to_idx.get(&w.id).copied())
                .unwrap_or(1);
            let focused = raw_ws
                .iter()
                .any(|w| w.output.as_deref() == Some(o.name.as_str()) && w.is_focused);
            Some(MonitorInfo {
                name: o.name,
                x: l.x,
                y: l.y,
                width: l.width,
                height: l.height,
                scale: l.scale,
                reserved: [0.0; 4],
                active_workspace_id: active_id,
                focused,
            })
        })
        .collect();

    let mut clients = Vec::new();
    let mut urgent_addrs = Vec::new();
    let mut active_win: Option<(String, String, String)> = None;
    let mut ws_counts: BTreeMap<i64, usize> = BTreeMap::new();
    let mut ws_last_title: BTreeMap<i64, String> = BTreeMap::new();
    for win in raw_wins {
        let ws_idx = win
            .workspace_id
            .and_then(|id| ws_id_to_idx.get(&id).copied())
            .unwrap_or(1);
        let addr = win.id.to_string();
        let class = win.app_id.unwrap_or_default();
        let title = win.title.unwrap_or_default();
        *ws_counts.entry(ws_idx).or_insert(0) += 1;
        if win.is_urgent {
            urgent_addrs.push(addr.clone());
        }
        if win.is_focused {
            active_win = Some((addr.clone(), class.clone(), title.clone()));
            ws_last_title.insert(ws_idx, title.clone());
        } else {
            ws_last_title.entry(ws_idx).or_insert_with(|| title.clone());
        }
        clients.push(ClientInfo {
            address: addr,
            workspace_id: ws_idx,
            monitor_id: 0,
            class,
            title,
            x: 0.0,
            y: 0.0,
            width: 1280.0,
            height: 720.0,
            floating: win.is_floating,
            visible: true,
        });
    }

    let mut workspaces: Vec<WorkspaceInfo> = raw_ws
        .into_iter()
        .map(|w| {
            let id = ws_id_to_idx
                .get(&w.id)
                .copied()
                .unwrap_or_else(|| w.idx.max(1));
            WorkspaceInfo {
                id,
                name: w.name.unwrap_or_else(|| id.to_string()),
                monitor: w.output.unwrap_or_default(),
                windows: ws_counts.get(&id).copied().unwrap_or(0),
                active: w.is_active,
                urgent: w.is_urgent,
                has_fullscreen: false,
                last_window_title: ws_last_title.remove(&id).unwrap_or_default(),
                tiled_layout: "scrolling".into(),
            }
        })
        .collect();
    workspaces.sort_by_key(|w| w.id);

    Ok(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses: urgent_addrs,
        active_window_address: active_win.as_ref().map(|(a, _, _)| a.clone()),
        active_window_class: active_win.as_ref().map(|(_, c, _)| c.clone()),
        active_window_title: active_win.as_ref().map(|(_, _, t)| t.clone()),
        heat: BTreeMap::new(),
    })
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
/// starting at `monitor_x` with width `monitor_w`.
pub fn compute_tape_columns(
    clients: &[ClientInfo],
    workspace_id: i64,
    monitor_x: f64,
    monitor_w: f64,
) -> Vec<TapeColumn> {
    let denom = monitor_w.max(1.0);
    let mut cols: Vec<TapeColumn> = clients
        .iter()
        .filter(|c| c.workspace_id == workspace_id && !c.floating)
        .map(|c| {
            let offset_ratio = (c.x - monitor_x) / denom;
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

        let cols = compute_tape_columns(&clients, 4, mons[0].x, mons[0].width);
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].shape, AppShape::Agent);
        assert!(cols[0].in_viewport);
        assert!(cols[1].in_viewport);
        assert!(!cols[2].in_viewport);
        assert!((cols[2].width_ratio - 0.333).abs() < 0.01);
    }

    #[test]
    fn normalizes_tape_columns_on_secondary_monitor_offset() {
        let mon_json = r#"[{"name":"DP-2","x":2560,"y":0,"width":2560,"height":1440,"scale":1.0,"reserved":[0,0,0,44],"activeWorkspace":{"id":8},"focused":false}]"#;
        let cl_json = r#"[
            {"address":"0x10","workspace":{"id":8},"monitor":1,"class":"kitty","title":"sh","at":[2560,0],"size":[1280,1396],"floating":false,"visible":true,"mapped":true},
            {"address":"0x11","workspace":{"id":8},"monitor":1,"class":"google-chrome","title":"web","at":[5120,0],"size":[1280,1396],"floating":false,"visible":false,"mapped":true}
        ]"#;
        let mons = parse_hypr_monitors(mon_json).unwrap();
        let clients = parse_hypr_clients(cl_json).unwrap();
        let cols = compute_tape_columns(&clients, 8, mons[0].x, mons[0].width);
        assert_eq!(cols.len(), 2);
        assert!((cols[0].offset_ratio - 0.0).abs() < 0.001);
        assert!(cols[0].in_viewport);
        assert!((cols[1].offset_ratio - 1.0).abs() < 0.001);
        assert!(!cols[1].in_viewport);
    }

    #[test]
    fn parses_events_ignores_rewrites_and_muted_workspaces() {
        assert_eq!(
            parse_hypr_event("urgent>>560a1b2c\n"),
            Some(HyprEvent::Urgent("560a1b2c".into()))
        );
        assert_eq!(
            parse_hypr_event("workspacev2>>4,4"),
            Some(HyprEvent::Workspace)
        );
        assert_eq!(parse_hypr_event("unknown>>foo"), None);

        let pats = vec!["^1[1-9]$".into(), "^[2-9][0-9]+$".into()];
        assert!(!workspace_ignored("10", &pats));
        assert!(workspace_ignored("11", &pats));
        assert!(workspace_ignored("42", &pats));

        assert_eq!(
            rewrite_window_title("google-chrome", "Docs - Google Chrome"),
            "  Docs"
        );
        assert_eq!(
            rewrite_window_title("com.t3tools.T3Code", "T3 Code - main"),
            "  T3 Code"
        );
        assert_eq!(
            rewrite_window_title("slack", "#eng - Digital Turbine - Slack"),
            "  #eng"
        );
        assert_eq!(
            parse_muted_workspaces("Output: Desk 50%\nMuted workspaces: 10, 3\nLast: 09:25"),
            vec![3, 10]
        );
        assert_eq!(
            parse_hypr_active_window(r#"{"address":"0xabc","class":"kitty","title":"sh"}"#),
            Some(("0xabc".into(), "kitty".into(), "sh".into()))
        );
    }

    #[test]
    fn parses_sway_and_niri_snapshots() {
        let sway_out = r#"[{"name":"DP-1","active":true,"focused":true,"rect":{"x":0,"y":0,"width":1920,"height":1080},"current_workspace":"2"}]"#;
        let sway_ws = r#"[{"num":2,"name":"2","output":"DP-1","focused":true,"urgent":false}]"#;
        let sway_tree = r#"{"type":"root","nodes":[{"type":"workspace","num":2,"nodes":[{"id":7,"name":"Editor","app_id":"neovide","focused":true,"urgent":false,"fullscreen_mode":0,"rect":{"x":0,"y":0,"width":960,"height":1050}}]}]}"#;
        let s = parse_sway_snapshot(sway_out, sway_ws, sway_tree).unwrap();
        assert_eq!(s.monitors[0].name, "DP-1");
        assert_eq!(s.workspaces[0].windows, 1);
        assert_eq!(s.active_window_class.as_deref(), Some("neovide"));

        let niri_out = r#"{"Ok":{"Outputs":{"eDP-1":{"name":"eDP-1","logical":{"x":0,"y":0,"width":1440,"height":900,"scale":2.0}}}}}"#;
        let niri_ws = r#"{"Ok":{"Workspaces":[{"id":10,"idx":1,"name":"code","output":"eDP-1","is_active":true,"is_focused":true,"is_urgent":false}]}}"#;
        let niri_wins = r#"{"Ok":{"Windows":[{"id":42,"title":"main.rs","app_id":"kitty","workspace_id":10,"is_focused":true,"is_floating":false,"is_urgent":false}]}}"#;
        let n = parse_niri_snapshot(niri_out, niri_ws, niri_wins).unwrap();
        assert_eq!(n.monitors[0].name, "eDP-1");
        assert_eq!(n.workspaces[0].name, "code");
        assert_eq!(n.clients[0].class, "kitty");

        let g9_out = r#"{"Ok":{"Outputs":{
            "DP-3":{"name":"DP-3","logical":{"x":0,"y":0,"width":2560,"height":1440,"scale":1.0}},
            "DP-2":{"name":"DP-2","logical":{"x":2560,"y":0,"width":2560,"height":1440,"scale":1.0}}
        }}}"#;
        let g9_ws = r#"{"Ok":{"Workspaces":[
            {"id":1,"idx":1,"name":"1","output":"DP-3","is_active":false,"is_focused":false,"is_urgent":false},
            {"id":4,"idx":2,"name":"6","output":"DP-3","is_active":true,"is_focused":true,"is_urgent":false},
            {"id":5,"idx":1,"name":"2","output":"DP-2","is_active":true,"is_focused":false,"is_urgent":false},
            {"id":11,"idx":3,"name":null,"output":"DP-3","is_active":false,"is_focused":false,"is_urgent":false},
            {"id":12,"idx":2,"name":null,"output":"DP-2","is_active":false,"is_focused":false,"is_urgent":false}
        ]}}"#;
        let g9_wins = r#"{"Ok":{"Windows":[
            {"id":77,"title":"Waybill","app_id":"io.github.nathanielinman.Waybill","workspace_id":4,"is_focused":true,"is_floating":false,"is_urgent":false}
        ]}}"#;
        let g9 = parse_niri_snapshot(g9_out, g9_ws, g9_wins).unwrap();
        let ids: Vec<i64> = g9.workspaces.iter().map(|w| w.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 6, 7]);
        assert_eq!(g9.clients[0].workspace_id, 6);
        assert_eq!(
            g9.monitors
                .iter()
                .find(|m| m.name == "DP-3")
                .unwrap()
                .active_workspace_id,
            6
        );
        assert_eq!(
            g9.monitors
                .iter()
                .find(|m| m.name == "DP-2")
                .unwrap()
                .active_workspace_id,
            2
        );
    }
}
