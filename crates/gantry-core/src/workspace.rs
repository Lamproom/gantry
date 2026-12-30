//! Compositor-agnostic workspace, window and scrolling-tape models plus Hyprland JSON parsers.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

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
    let b = class.as_bytes();
    if contains_ascii_ci(b, b"chrome")
        || contains_ascii_ci(b, b"firefox")
        || contains_ascii_ci(b, b"chromium")
    {
        AppShape::Browser
    } else if contains_ascii_ci(b, b"t3code") || contains_ascii_ci(b, b"claude") {
        AppShape::Agent
    } else if contains_ascii_ci(b, b"slack")
        || contains_ascii_ci(b, b"discord")
        || contains_ascii_ci(b, b"zoom")
    {
        AppShape::Comms
    } else if contains_ascii_ci(b, b"godot")
        || contains_ascii_ci(b, b"blender")
        || contains_ascii_ci(b, b"steam")
    {
        AppShape::Game
    } else if contains_ascii_ci(b, b"neovide")
        || contains_ascii_ci(b, b"nvim")
        || contains_ascii_ci(b, b"code")
    {
        AppShape::Code
    } else if contains_ascii_ci(b, b"kitty")
        || contains_ascii_ci(b, b"foot")
        || contains_ascii_ci(b, b"term")
    {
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

/// Allocation-free scrolling-tape column geometry (no `address` / `class` clones).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TapeColumnGeom {
    pub shape: AppShape,
    pub width_ratio: f64,
    pub offset_ratio: f64,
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
    ActiveWindow { class: String, title: String },
    ActiveWindowV2(String),
    Urgent(String),
    Fullscreen,
    MonitorChange,
    WindowTitle { addr: String, title: String },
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
        "openwindow" | "closewindow" | "movewindow" | "movewindowv2" | "changefloatingmode" => {
            Some(HyprEvent::WindowChange)
        }
        "activewindow" => {
            let (class, title) = payload.split_once(',').unwrap_or((payload, ""));
            Some(HyprEvent::ActiveWindow {
                class: class.to_owned(),
                title: title.to_owned(),
            })
        }
        "activewindowv2" => Some(HyprEvent::ActiveWindowV2(payload.trim().to_owned())),
        "urgent" => Some(HyprEvent::Urgent(payload.trim().to_owned())),
        "fullscreen" => Some(HyprEvent::Fullscreen),
        "monitoradded" | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" => {
            Some(HyprEvent::MonitorChange)
        }
        "windowtitlev2" => {
            if let Some((addr, title)) = payload.split_once(',') {
                Some(HyprEvent::WindowTitle {
                    addr: addr.trim().to_owned(),
                    title: title.to_owned(),
                })
            } else {
                Some(HyprEvent::Title)
            }
        }
        "windowtitle" => Some(HyprEvent::Title),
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

/// Borrowed-return variant of `rewrite_window_title` avoiding allocations for unchanged/static titles.
pub fn rewrite_window_title_cow<'a>(class: &str, title: &'a str) -> Cow<'a, str> {
    let t = title.trim();
    if t.is_empty() {
        return Cow::Borrowed("");
    }
    if let Some(rest) = t.strip_suffix(" - Google Chrome") {
        return Cow::Owned(format!("  {rest}"));
    }
    if let Some(rest) = t.strip_suffix(" - Discord") {
        return Cow::Owned(format!("  {rest}"));
    }
    if let Some(rest) = t.strip_suffix(" - Digital Turbine - Slack") {
        return Cow::Owned(format!("  {rest}"));
    }
    if let Some(rest) = t.strip_suffix(" - Slack") {
        return Cow::Owned(format!("  {rest}"));
    }
    if let Some(rest) = t.strip_prefix("nate@FROSTYARCH:") {
        return Cow::Owned(format!("  {rest}"));
    }
    if t.starts_with("~/") {
        return Cow::Owned(format!("  {t}"));
    }
    if t.starts_with("T3 Code") || class.eq_ignore_ascii_case("com.t3tools.T3Code") {
        return Cow::Borrowed("  T3 Code");
    }
    if t == "vit" || t == "Waybill" || class == "io.github.nathanielinman.Waybill" {
        return Cow::Borrowed("  tasks");
    }
    Cow::Borrowed(t)
}

/// Mirrors the Waybar window-title rewrites with crisp icon prefixes.
pub fn rewrite_window_title(class: &str, title: &str) -> String {
    rewrite_window_title_cow(class, title).into_owned()
}

/// Extracts workspace ids and names from Points' tooltip line (`Muted workspaces: 10, 3`).
pub fn parse_muted_workspaces(points_tooltip: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in points_tooltip.lines() {
        if let Some(rest) = line.trim().strip_prefix("Muted workspaces:") {
            for tok in rest.split(',').map(str::trim) {
                if !tok.is_empty() && !out.iter().any(|o| o == tok) {
                    out.push(tok.to_owned());
                }
            }
        }
    }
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
    #[derive(Default, Deserialize)]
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
        #[serde(default = "one")]
        scale: f64,
        #[serde(default)]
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
        #[serde(default)]
        rect: Option<SwayRect>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct SwayWinProps {
        class: Option<String>,
        instance: Option<String>,
        title: Option<String>,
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
        window_properties: Option<SwayWinProps>,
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

    fn sway_reserved_insets(o: &SwayRect, r: &SwayRect) -> [f64; 4] {
        let insets = [
            r.x - o.x,
            r.y - o.y,
            (o.x + o.width) - (r.x + r.width),
            (o.y + o.height) - (r.y + r.height),
        ];
        let gap = insets.iter().copied().fold(f64::INFINITY, f64::min);
        let mut reserved = insets.map(|i| (i - gap).max(0.0));
        if reserved[0] == reserved[2] {
            reserved[0] = 0.0;
            reserved[2] = 0.0;
        }
        reserved
    }

    fn sway_node_app(node: &mut SwayNode) -> Option<String> {
        if let Some(app) = node.app_id.take().filter(|s| !s.is_empty()) {
            return Some(app);
        }
        let props = node.window_properties.as_mut()?;
        props
            .class
            .take()
            .filter(|s| !s.is_empty())
            .or_else(|| props.instance.take().filter(|s| !s.is_empty()))
    }

    let raw_outs: Vec<SwayOut> = serde_json::from_str(outputs_json)?;
    let raw_ws: Vec<SwayWs> = serde_json::from_str(workspaces_json)?;
    let tree: SwayNode = serde_json::from_str(tree_json)?;

    let monitors: Vec<MonitorInfo> = raw_outs
        .into_iter()
        .filter(|o| o.active)
        .map(|o| {
            let cur_ws = o
                .current_workspace
                .as_deref()
                .and_then(|n| raw_ws.iter().find(|w| w.output == o.name && w.name == n))
                .or_else(|| {
                    o.current_workspace
                        .as_deref()
                        .and_then(|n| raw_ws.iter().find(|w| w.name == n))
                });
            let active_id = cur_ws.map(|w| w.num).unwrap_or(1);
            let reserved = cur_ws
                .and_then(|w| w.rect.as_ref())
                .map(|wr| sway_reserved_insets(&o.rect, wr))
                .unwrap_or([0.0; 4]);
            MonitorInfo {
                name: o.name,
                x: o.rect.x,
                y: o.rect.y,
                width: o.rect.width,
                height: o.rect.height,
                scale: if o.scale > 0.0 { o.scale } else { 1.0 },
                reserved,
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
        mut node: SwayNode,
        cur_ws: Option<i64>,
        floating: bool,
        scratch: bool,
        clients: &mut Vec<ClientInfo>,
        active_win: &mut Option<(String, String, String)>,
        urgent_addrs: &mut Vec<String>,
        ws_counts: &mut BTreeMap<i64, usize>,
        ws_fullscreen: &mut BTreeMap<i64, bool>,
        ws_last_title: &mut BTreeMap<i64, String>,
    ) {
        let is_ws = node.kind == "workspace";
        let next_scratch = scratch || (is_ws && node.name.as_deref() == Some("__i3_scratch"));
        let next_ws = if next_scratch {
            None
        } else if is_ws {
            node.num.filter(|n| *n > 0)
        } else {
            cur_ws
        };
        let is_leaf = node.nodes.is_empty() && node.floating_nodes.is_empty();
        let is_window_kind = matches!(node.kind.as_str(), "con" | "floating_con");
        if !next_scratch
            && is_window_kind
            && is_leaf
            && let (Some(ws_id), Some(app)) = (next_ws, sway_node_app(&mut node))
        {
            let title = node
                .name
                .take()
                .or_else(|| node.window_properties.as_mut().and_then(|p| p.title.take()))
                .unwrap_or_default();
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
                *active_win = Some((addr.clone(), app.clone(), title.clone()));
                ws_last_title.insert(ws_id, title.clone());
            } else {
                ws_last_title.entry(ws_id).or_insert_with(|| title.clone());
            }
            clients.push(ClientInfo {
                address: addr,
                workspace_id: ws_id,
                monitor_id: 0,
                class: app,
                title,
                x: r.map_or(0.0, |v| v.x),
                y: r.map_or(0.0, |v| v.y),
                width: r.map_or(800.0, |v| v.width),
                height: r.map_or(600.0, |v| v.height),
                floating: floating || node.kind == "floating_con",
                visible: true,
            });
        }
        for child in node.nodes {
            walk(
                child,
                next_ws,
                floating,
                next_scratch,
                clients,
                active_win,
                urgent_addrs,
                ws_counts,
                ws_fullscreen,
                ws_last_title,
            );
        }
        for child in node.floating_nodes {
            walk(
                child,
                next_ws,
                true,
                next_scratch,
                clients,
                active_win,
                urgent_addrs,
                ws_counts,
                ws_fullscreen,
                ws_last_title,
            );
        }
    }

    walk(
        tree,
        None,
        false,
        false,
        &mut clients,
        &mut active_win,
        &mut urgent_addrs,
        &mut ws_counts,
        &mut ws_fullscreen,
        &mut ws_last_title,
    );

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

    let (active_window_address, active_window_class, active_window_title) = match active_win {
        Some((a, c, t)) => (Some(a), Some(c), Some(t)),
        None => (None, None, None),
    };
    Ok(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses: urgent_addrs,
        active_window_address,
        active_window_class,
        active_window_title,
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
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct NiriWindowLayout {
        tile_pos_in_workspace_view: Option<[f64; 2]>,
        window_offset_in_tile: Option<[f64; 2]>,
        window_size: Option<[f64; 2]>,
        tile_size: Option<[f64; 2]>,
        pos_in_scrolling_layout: Option<[usize; 2]>,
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
        #[serde(default)]
        layout: Option<NiriWindowLayout>,
    }

    #[derive(Deserialize)]
    struct NiriOutputsWrap {
        #[serde(rename = "Outputs")]
        outputs: BTreeMap<String, NiriOutput>,
    }
    #[derive(Deserialize)]
    struct NiriWorkspacesWrap {
        #[serde(rename = "Workspaces")]
        workspaces: Vec<NiriWs>,
    }
    #[derive(Deserialize)]
    struct NiriWindowsWrap {
        #[serde(rename = "Windows")]
        windows: Vec<NiriWin>,
    }
    #[derive(Deserialize)]
    enum NiriReply<T> {
        Ok(T),
        Err(serde::de::IgnoredAny),
    }

    fn unwrap_niri<T>(json: &str, what: &str) -> Result<T>
    where
        T: for<'de> Deserialize<'de>,
    {
        match serde_json::from_str::<NiriReply<T>>(json)? {
            NiriReply::Ok(v) => Ok(v),
            NiriReply::Err(_) => anyhow::bail!("niri {what} returned Err"),
        }
    }

    let outs_map = unwrap_niri::<NiriOutputsWrap>(outputs_json, "Outputs")?.outputs;
    let raw_ws = unwrap_niri::<NiriWorkspacesWrap>(workspaces_json, "Workspaces")?.workspaces;
    let raw_wins = unwrap_niri::<NiriWindowsWrap>(windows_json, "Windows")?.windows;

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

    let out_origins: BTreeMap<&str, (f64, f64)> = outs_map
        .values()
        .filter_map(|o| o.logical.as_ref().map(|l| (o.name.as_str(), (l.x, l.y))))
        .collect();
    let ws_outputs: BTreeMap<u64, &str> = raw_ws
        .iter()
        .filter_map(|w| w.output.as_deref().map(|o| (w.id, o)))
        .collect();

    // Precompute max column widths and explicit right edges per workspace so tiled
    // windows with `tile_pos_in_workspace_view: null` keep their real scrolling order
    // without overlapping explicitly positioned tiled windows.
    let mut ws_col_widths: BTreeMap<(i64, usize), f64> = BTreeMap::new();
    let mut ws_explicit_right: BTreeMap<i64, f64> = BTreeMap::new();
    for win in &raw_wins {
        if win.is_floating {
            continue;
        }
        let Some(ws_idx) = win
            .workspace_id
            .and_then(|id| ws_id_to_idx.get(&id).copied())
        else {
            continue;
        };
        if let Some(l) = win.layout.as_ref() {
            if let Some([col, _]) = l.pos_in_scrolling_layout
                && col >= 1
            {
                let w = l.window_size.or(l.tile_size).map_or(0.0, |s| s[0]);
                let entry = ws_col_widths.entry((ws_idx, col)).or_insert(0.0);
                if w > *entry {
                    *entry = w;
                }
            } else if l.pos_in_scrolling_layout.is_none()
                && let Some(pos) = l.tile_pos_in_workspace_view
            {
                let w = l.tile_size.or(l.window_size).map_or(0.0, |s| s[0]);
                let off = l.window_offset_in_tile.unwrap_or([0.0, 0.0]);
                let right = (pos[0] + off[0] + w).max(0.0);
                let entry = ws_explicit_right.entry(ws_idx).or_insert(0.0);
                if right > *entry {
                    *entry = right;
                }
            }
        }
    }

    let mut clients = Vec::with_capacity(raw_wins.len());
    let mut urgent_addrs = Vec::new();
    let mut active_win: Option<(String, String, String)> = None;
    let mut ws_counts: BTreeMap<i64, usize> = BTreeMap::new();
    let mut ws_last_title: BTreeMap<i64, String> = BTreeMap::new();
    for win in raw_wins {
        // A window being dragged is on no workspace: it does not belong on the first one.
        let Some(ws_idx) = win
            .workspace_id
            .and_then(|id| ws_id_to_idx.get(&id).copied())
        else {
            continue;
        };
        let out_origin = win
            .workspace_id
            .and_then(|id| ws_outputs.get(&id).copied())
            .and_then(|name| out_origins.get(name).copied())
            .unwrap_or((0.0, 0.0));
        let (x, y, width, height) = match win.layout.as_ref() {
            Some(l) => {
                let size = l.window_size.or(l.tile_size).unwrap_or([0.0, 0.0]);
                if let Some(pos) = l.tile_pos_in_workspace_view {
                    let off = l.window_offset_in_tile.unwrap_or([0.0, 0.0]);
                    (
                        out_origin.0 + pos[0] + off[0],
                        out_origin.1 + pos[1] + off[1],
                        size[0],
                        size[1],
                    )
                } else if let Some([col, _]) = l.pos_in_scrolling_layout
                    && col >= 1
                {
                    let explicit_base = ws_explicit_right.get(&ws_idx).copied().unwrap_or(0.0);
                    let prev_sum: f64 = ws_col_widths
                        .range((ws_idx, 1)..(ws_idx, col))
                        .map(|(_, &w)| w)
                        .sum();
                    (
                        out_origin.0 + explicit_base + prev_sum,
                        out_origin.1,
                        size[0],
                        size[1],
                    )
                } else {
                    (out_origin.0, out_origin.1, size[0], size[1])
                }
            }
            None => (0.0, 0.0, 0.0, 0.0),
        };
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
            x,
            y,
            width,
            height,
            floating: win.is_floating,
            visible: true,
        });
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
                scale: if l.scale > 0.0 { l.scale } else { 1.0 },
                reserved: [0.0; 4],
                active_workspace_id: active_id,
                focused,
            })
        })
        .collect();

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

    let (active_window_address, active_window_class, active_window_title) = match active_win {
        Some((a, c, t)) => (Some(a), Some(c), Some(t)),
        None => (None, None, None),
    };
    Ok(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses: urgent_addrs,
        active_window_address,
        active_window_class,
        active_window_title,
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
        .map(|m| MonitorInfo {
            name: m.name,
            x: m.x,
            y: m.y,
            width: (m.width / m.scale.max(0.01)).round(),
            height: (m.height / m.scale.max(0.01)).round(),
            scale: m.scale,
            reserved: [
                m.reserved.first().copied().unwrap_or(0.0),
                m.reserved.get(1).copied().unwrap_or(0.0),
                m.reserved.get(2).copied().unwrap_or(0.0),
                m.reserved.get(3).copied().unwrap_or(0.0),
            ],
            active_workspace_id: m.active_workspace.map_or(1, |w| w.id),
            focused: m.focused,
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

/// Computes normalized scrolling-tape geometry into `out` with zero string clones.
pub fn compute_tape_geometry<'a>(
    clients: impl IntoIterator<Item = &'a ClientInfo>,
    workspace_id: i64,
    monitor_x: f64,
    monitor_w: f64,
    out: &mut Vec<TapeColumnGeom>,
) {
    out.clear();
    let denom = monitor_w.max(1.0);
    for c in clients {
        if c.workspace_id != workspace_id || c.floating {
            continue;
        }
        let offset_ratio = (c.x - monitor_x) / denom;
        let width_ratio = (c.width / denom).clamp(0.08, 1.5);
        let in_viewport = offset_ratio < 1.0 && (offset_ratio + width_ratio) > 0.0;
        out.push(TapeColumnGeom {
            shape: window_class_shape(&c.class),
            width_ratio,
            offset_ratio,
            in_viewport,
        });
    }
    out.sort_by(|a, b| a.offset_ratio.total_cmp(&b.offset_ratio));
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
        assert_eq!(parse_hypr_event("workspace>>4"), Some(HyprEvent::Workspace));
        assert_eq!(
            parse_hypr_event("focusedmon>>DP-1,2"),
            Some(HyprEvent::FocusedMon)
        );
        assert_eq!(
            parse_hypr_event("windowtitle>>0x1234"),
            Some(HyprEvent::Title)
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
            parse_muted_workspaces(
                "Output: Desk 50%\nMuted workspaces: 10, chat room\nLast: 09:25"
            ),
            vec!["10", "chat room"]
        );
        assert_eq!(
            parse_hypr_active_window(r#"{"address":"0xabc","class":"kitty","title":"sh"}"#),
            Some(("0xabc".into(), "kitty".into(), "sh".into()))
        );
    }

    #[test]
    fn parses_sway_and_niri_snapshots() {
        let sway_out = r#"[{"name":"DP-1","active":true,"focused":true,"scale":1.5,"rect":{"x":0,"y":0,"width":1920,"height":1080},"current_workspace":"2"}]"#;
        let sway_ws = r#"[{"num":2,"name":"2","output":"DP-1","focused":true,"urgent":false,"rect":{"x":0,"y":0,"width":1920,"height":1042}}]"#;
        let sway_tree = r#"{"type":"root","nodes":[{"type":"workspace","num":2,"nodes":[{"id":7,"type":"con","name":"Editor","app_id":"neovide","focused":true,"urgent":false,"fullscreen_mode":0,"rect":{"x":0,"y":0,"width":960,"height":1042}},{"id":8,"type":"con","name":"Steam","app_id":null,"window_properties":{"class":"steam","instance":"steamwebhelper"},"focused":false,"urgent":false,"fullscreen_mode":0,"rect":{"x":960,"y":0,"width":960,"height":1042}}]}]}"#;
        let s = parse_sway_snapshot(sway_out, sway_ws, sway_tree).unwrap();
        assert_eq!(s.monitors[0].name, "DP-1");
        assert!((s.monitors[0].scale - 1.5).abs() < 0.001);
        assert_eq!(s.monitors[0].reserved, [0.0, 0.0, 0.0, 38.0]);
        assert_eq!(s.workspaces[0].windows, 2);
        assert_eq!(s.clients[1].class, "steam");
        assert_eq!(s.active_window_class.as_deref(), Some("neovide"));

        let niri_out = r#"{"Ok":{"Outputs":{"eDP-1":{"name":"eDP-1","logical":{"x":0,"y":0,"width":1440,"height":900,"scale":2.0}}}}}"#;
        let niri_ws = r#"{"Ok":{"Workspaces":[{"id":10,"idx":1,"name":"code","output":"eDP-1","is_active":true,"is_focused":true,"is_urgent":false}]}}"#;
        let niri_wins = r#"{"Ok":{"Windows":[{"id":42,"title":"main.rs","app_id":"kitty","workspace_id":10,"is_focused":true,"is_floating":false,"is_urgent":false,"layout":{"window_size":[1360.0,860.0],"tile_size":[1400.0,880.0],"tile_pos_in_workspace_view":[20.0,10.0],"window_offset_in_tile":[4.0,2.0]}},{"id":43,"title":"a","app_id":"kitty","workspace_id":10,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"window_size":[1260.0,860.0],"tile_pos_in_workspace_view":null,"pos_in_scrolling_layout":[1,1]}},{"id":44,"title":"b","app_id":"firefox","workspace_id":10,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"window_size":[800.0,860.0],"tile_pos_in_workspace_view":null,"pos_in_scrolling_layout":[2,1]}}]}}"#;
        let n = parse_niri_snapshot(niri_out, niri_ws, niri_wins).unwrap();
        assert_eq!(n.monitors[0].name, "eDP-1");
        assert_eq!(n.workspaces[0].name, "code");
        assert_eq!(n.clients[0].class, "kitty");
        assert_eq!(n.clients[0].width, 1360.0);
        assert_eq!(n.clients[0].height, 860.0);
        assert_eq!(n.clients[0].x, 24.0);
        assert_eq!(n.clients[0].y, 12.0);
        assert_eq!(n.clients[1].x, 1424.0);
        assert_eq!(n.clients[2].x, 2684.0);
        // Mixed indexed null-position + indexed explicit-position keeps [1,1] at x=0.
        let niri_mixed_wins = r#"{"Ok":{"Windows":[{"id":45,"title":"a","app_id":"kitty","workspace_id":10,"is_focused":true,"is_floating":false,"is_urgent":false,"layout":{"window_size":[1260.0,860.0],"tile_pos_in_workspace_view":null,"pos_in_scrolling_layout":[1,1]}},{"id":46,"title":"b","app_id":"firefox","workspace_id":10,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"window_size":[800.0,860.0],"tile_pos_in_workspace_view":[0.0,0.0],"pos_in_scrolling_layout":[2,1]}}]}}"#;
        let nm = parse_niri_snapshot(niri_out, niri_ws, niri_mixed_wins).unwrap();
        assert_eq!(nm.clients[0].x, 0.0);
        assert_eq!(nm.clients[1].x, 0.0);
        // Pure null-position scrolling workspace starts at x=0 and accumulates column widths.
        let niri_null_wins = r#"{"Ok":{"Windows":[{"id":50,"title":"a","app_id":"kitty","workspace_id":10,"is_focused":true,"is_floating":false,"is_urgent":false,"layout":{"window_size":[1260.0,860.0],"tile_pos_in_workspace_view":null,"pos_in_scrolling_layout":[1,1]}},{"id":51,"title":"b","app_id":"firefox","workspace_id":10,"is_focused":false,"is_floating":false,"is_urgent":false,"layout":{"window_size":[800.0,860.0],"tile_pos_in_workspace_view":null,"pos_in_scrolling_layout":[2,1]}},{"id":52,"title":"float","app_id":"mpv","workspace_id":10,"is_focused":false,"is_floating":true,"is_urgent":false,"layout":{"window_size":[500.0,300.0],"tile_pos_in_workspace_view":[10.0,10.0]}}]}}"#;
        let nn = parse_niri_snapshot(niri_out, niri_ws, niri_null_wins).unwrap();
        assert_eq!(nn.clients[0].x, 0.0);
        assert_eq!(nn.clients[1].x, 1260.0);
        // A window being dragged has no workspace, and does not count on workspace 1.
        let niri_dragged = r#"{"Ok":{"Windows":[{"id":60,"title":"a","app_id":"kitty","workspace_id":null,"is_focused":true,"is_floating":true,"is_urgent":false}]}}"#;
        let nd = parse_niri_snapshot(niri_out, niri_ws, niri_dragged).unwrap();
        assert!(nd.clients.is_empty());
        assert_eq!(nd.workspaces[0].windows, 0);
        // Niri error reply must return Err rather than silently wiping workspaces.
        assert!(parse_niri_snapshot(niri_out, r#"{"Err":"boom"}"#, niri_wins).is_err());
        assert!(parse_niri_snapshot(niri_out, niri_ws, r#"{"Err":"boom"}"#).is_err());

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
