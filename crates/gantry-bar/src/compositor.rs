//! Compositor-agnostic workspace event stream and focus dispatch across
//! Hyprland, sway, and niri (using `bar-anchor`'s typed compositor APIs).

use crate::hypr_ipc;
use gantry_core::workspace::{ClientInfo, MonitorInfo, WorkspaceInfo, WorkspaceSnapshot};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

const SWAY_MAGIC: &[u8; 6] = b"i3-ipc";

/// Starts the appropriate IPC listener for the active Wayland compositor.
pub fn start<F>(track_heat: Arc<AtomicBool>, on_snapshot: F)
where
    F: Fn(WorkspaceSnapshot) + Send + 'static,
{
    match bar_anchor::compositor_kind() {
        Some(bar_anchor::Compositor::Sway) => start_sway(on_snapshot),
        Some(bar_anchor::Compositor::Niri) => start_niri(on_snapshot),
        _ => hypr_ipc::start(track_heat, on_snapshot),
    }
}

/// Focuses workspace `ws_id` on whichever compositor is active.
pub fn focus_workspace(ws_id: i64) {
    let _ = bar_anchor::switch_workspace(&bar_anchor::WorkspaceRef::Id(ws_id));
}

/// Maps `bar-anchor`'s typed monitors, workspaces, windows, and active window
/// into Gantry's `WorkspaceSnapshot`.
pub(crate) fn fetch_typed_snapshot() -> Option<WorkspaceSnapshot> {
    let monitors: Vec<MonitorInfo> = bar_anchor::monitors()
        .ok()?
        .into_iter()
        .map(|m| MonitorInfo {
            name: m.name,
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            scale: m.scale,
            reserved: m.reserved,
            active_workspace_id: m.active_workspace.map_or(1, |w| w.id),
            focused: m.focused,
        })
        .collect();
    let workspaces: Vec<WorkspaceInfo> = bar_anchor::workspaces()
        .ok()
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.id > 0)
        .map(|w| WorkspaceInfo {
            id: w.id,
            name: w.name,
            monitor: w.monitor,
            windows: w.windows,
            active: w.active,
            urgent: w.urgent,
            has_fullscreen: w.has_fullscreen,
            last_window_title: w.last_window_title,
            tiled_layout: w.tiled_layout,
        })
        .collect();
    let raw_windows = bar_anchor::windows().ok().unwrap_or_default();
    let mut urgent_addresses = Vec::new();
    let clients: Vec<ClientInfo> = raw_windows
        .into_iter()
        .filter(|w| w.mapped && w.workspace_id > 0)
        .map(|w| {
            if w.urgent {
                urgent_addresses.push(w.id.clone());
            }
            ClientInfo {
                address: w.id,
                workspace_id: w.workspace_id,
                monitor_id: w.monitor_id.unwrap_or(0),
                class: w.app_id,
                title: w.title,
                x: w.x,
                y: w.y,
                width: w.width,
                height: w.height,
                floating: w.floating,
                visible: w.visible,
            }
        })
        .collect();
    let active_win = bar_anchor::active_window().ok().flatten();
    Some(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses,
        active_window_address: active_win.as_ref().map(|w| w.id.clone()),
        active_window_class: active_win.as_ref().map(|w| w.app_id.clone()),
        active_window_title: active_win.as_ref().map(|w| w.title.clone()),
        heat: BTreeMap::new(),
    })
}

fn start_sway<F>(on_snapshot: F)
where
    F: Fn(WorkspaceSnapshot) + Send + 'static,
{
    thread::spawn(move || {
        loop {
            let Some(sock) = bar_anchor::sway::socket() else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            if let Some(snap) = fetch_typed_snapshot() {
                on_snapshot(snap);
            }
            let Ok(mut stream) = UnixStream::connect(&sock) else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            let payload = br#"["workspace","window","output"]"#;
            let mut msg = Vec::with_capacity(14 + payload.len());
            msg.extend_from_slice(SWAY_MAGIC);
            msg.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
            msg.extend_from_slice(&bar_anchor::sway::SUBSCRIBE.to_ne_bytes());
            msg.extend_from_slice(payload);
            if stream.write_all(&msg).is_err() {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            loop {
                let mut head = [0u8; 14];
                if stream.read_exact(&mut head).is_err() {
                    break;
                }
                let len = u32::from_ne_bytes([head[6], head[7], head[8], head[9]]) as usize;
                if len > 16 * 1024 * 1024 {
                    break;
                }
                let mut skip = vec![0u8; len];
                if stream.read_exact(&mut skip).is_err() {
                    break;
                }
                if let Some(snap) = fetch_typed_snapshot() {
                    on_snapshot(snap);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn start_niri<F>(on_snapshot: F)
where
    F: Fn(WorkspaceSnapshot) + Send + 'static,
{
    thread::spawn(move || {
        loop {
            let Some(sock) = bar_anchor::niri::socket() else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            if let Some(snap) = fetch_typed_snapshot() {
                on_snapshot(snap);
            }
            let Ok(mut stream) = UnixStream::connect(&sock) else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            if stream.write_all(b"\"EventStream\"\n").is_err() {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            let reader = BufReader::new(stream);
            for line in reader.lines() {
                if line.is_err() {
                    break;
                }
                if let Some(snap) = fetch_typed_snapshot() {
                    on_snapshot(snap);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}
