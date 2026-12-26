//! Direct Hyprland `.socket2.sock` event stream + `.socket.sock` snapshot client.
//!
//! Avoids spawning `hyprctl` subprocesses completely: reads live events over
//! Hyprland's UNIX socket, coalesces bursts over 25 ms, tracks urgency and
//! per-workspace activity heat, and emits updated `WorkspaceSnapshot` values.

use gantry_core::workspace::{
    HyprEvent, MonitorInfo, WorkspaceInfo, WorkspaceSnapshot, hypr_socket2_path,
    parse_hypr_active_window, parse_hypr_clients, parse_hypr_event, parse_hypr_monitors,
    parse_hypr_workspaces,
};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(25);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const HEAT_DECAY: f64 = 0.92;
const HEAT_FLOOR: f64 = 0.01;
const HEAT_SWITCH_BUMP: f64 = 0.55;

/// Spawns the Hyprland event listener thread sending coalesced snapshots to `on_snapshot`.
pub fn start<F>(track_heat: Arc<AtomicBool>, on_snapshot: F)
where
    F: Fn(WorkspaceSnapshot) + Send + 'static,
{
    thread::spawn(move || {
        let mut urgent_addrs: HashSet<String> = HashSet::new();
        let mut heat: BTreeMap<i64, f64> = BTreeMap::new();
        let mut last_active_ws: BTreeMap<String, i64> = BTreeMap::new();
        let mut last_snap: Option<WorkspaceSnapshot> = None;

        // Send initial state immediately.
        if let Some(snap) = fetch_snapshot(
            &mut urgent_addrs,
            &mut heat,
            &mut last_active_ws,
            track_heat.load(Ordering::Relaxed),
        ) {
            last_snap = Some(snap.clone());
            on_snapshot(snap);
        }

        loop {
            let Some(sock2) = hypr_socket2_path() else {
                thread::sleep(RECONNECT_BACKOFF);
                continue;
            };
            let Ok(stream) = UnixStream::connect(&sock2) else {
                thread::sleep(RECONNECT_BACKOFF);
                continue;
            };
            let (ev_tx, ev_rx) = mpsc::channel::<HyprEvent>();
            let reader_thread = thread::spawn(move || {
                let reader = BufReader::new(stream);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if let Some(ev) = parse_hypr_event(&line)
                        && ev_tx.send(ev).is_err()
                    {
                        break;
                    }
                }
            });

            let mut layout_dirty = false;
            let mut title_dirty = false;
            let mut last_event = Instant::now();
            loop {
                let ev = if layout_dirty || title_dirty {
                    let timeout = DEBOUNCE.saturating_sub(last_event.elapsed());
                    match ev_rx.recv_timeout(timeout) {
                        Ok(ev) => ev,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let heat_on = track_heat.load(Ordering::Relaxed);
                            if layout_dirty || last_snap.is_none() {
                                if let Some(snap) = fetch_snapshot(
                                    &mut urgent_addrs,
                                    &mut heat,
                                    &mut last_active_ws,
                                    heat_on,
                                ) {
                                    last_snap = Some(snap.clone());
                                    on_snapshot(snap);
                                }
                            } else if title_dirty
                                && let Some(snap) = last_snap.as_mut()
                                && fetch_active_window_only(snap)
                            {
                                on_snapshot(snap.clone());
                            }
                            layout_dirty = false;
                            title_dirty = false;
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    match ev_rx.recv() {
                        Ok(ev) => ev,
                        Err(_) => break,
                    }
                };

                match ev {
                    HyprEvent::Urgent(addr) => {
                        if !addr.is_empty() {
                            urgent_addrs.insert(normalize_addr(&addr));
                        }
                        layout_dirty = true;
                    }
                    HyprEvent::Title => {
                        title_dirty = true;
                    }
                    _ => {
                        layout_dirty = true;
                    }
                }
                last_event = Instant::now();
            }
            let _ = reader_thread.join();
            thread::sleep(RECONNECT_BACKOFF);
        }
    });
}

/// Switches focus to `ws_id` directly over Hyprland's `.socket.sock`.
pub fn focus_workspace(ws_id: i64) {
    let cmd = format!("dispatch hl.dsp.focus({{ workspace = {ws_id} }})");
    let _ = bar_anchor::hypr::query(&cmd);
}

fn normalize_addr(addr: &str) -> String {
    addr.trim()
        .strip_prefix("0x")
        .unwrap_or(addr.trim())
        .to_ascii_lowercase()
}

/// Updates workspace activity heat, decaying only when at least one monitor
/// switches workspaces and snapping tiny values below `HEAT_FLOOR` to zero.
fn update_heat(
    heat: &mut BTreeMap<i64, f64>,
    monitors: &[MonitorInfo],
    workspaces: &[WorkspaceInfo],
    last_active_ws: &mut BTreeMap<String, i64>,
) -> bool {
    let mut switched_to = Vec::new();
    for m in monitors {
        let prev = last_active_ws.insert(m.name.clone(), m.active_workspace_id);
        if prev != Some(m.active_workspace_id) {
            switched_to.push(m.active_workspace_id);
        }
    }
    let switched = !switched_to.is_empty();
    if switched {
        heat.retain(|_, v| {
            let next = *v * HEAT_DECAY;
            if next < HEAT_FLOOR {
                false
            } else {
                *v = next;
                true
            }
        });
        for ws_id in switched_to {
            let entry = heat.entry(ws_id).or_insert(0.0);
            *entry = (*entry + HEAT_SWITCH_BUMP).min(1.0);
        }
    }
    for ws in workspaces {
        let baseline = (ws.windows as f64 / 5.0).clamp(0.0, 0.7);
        if baseline > 0.0 {
            let entry = heat.entry(ws.id).or_insert(baseline);
            if *entry < baseline {
                *entry = baseline;
            }
        }
    }
    switched
}

fn fetch_active_window_only(last_snap: &mut WorkspaceSnapshot) -> bool {
    let Ok(raw) = bar_anchor::hypr::query("j/activewindow") else {
        return false;
    };
    let active_win = parse_hypr_active_window(&raw);
    let next_addr = active_win.as_ref().map(|(a, _, _)| a.clone());
    let next_class = active_win.as_ref().map(|(_, c, _)| c.clone());
    let next_title = active_win.as_ref().map(|(_, _, t)| t.clone());
    let mut changed = last_snap.active_window_address != next_addr
        || last_snap.active_window_class != next_class
        || last_snap.active_window_title != next_title;
    last_snap.active_window_address = next_addr;
    last_snap.active_window_class = next_class;
    last_snap.active_window_title = next_title;
    if let Some((addr, cls, title)) = active_win {
        let mut active_ws = None;
        if let Some(c) = last_snap.clients.iter_mut().find(|c| c.address == addr) {
            if c.class != cls || c.title != title {
                c.class = cls;
                c.title = title.clone();
                changed = true;
            }
            active_ws = Some(c.workspace_id);
        }
        if let Some(ws_id) = active_ws
            && let Some(ws) = last_snap.workspaces.iter_mut().find(|w| w.id == ws_id)
            && ws.last_window_title != title
        {
            ws.last_window_title = title;
            changed = true;
        }
    }
    changed
}

fn fetch_snapshot(
    urgent_addrs: &mut HashSet<String>,
    heat: &mut BTreeMap<i64, f64>,
    last_active_ws: &mut BTreeMap<String, i64>,
    include_heat: bool,
) -> Option<WorkspaceSnapshot> {
    let mon_raw = bar_anchor::hypr::query("j/monitors").ok()?;
    let monitors = parse_hypr_monitors(&mon_raw).ok()?;
    let mut workspaces = bar_anchor::hypr::query("j/workspaces")
        .ok()
        .and_then(|r| parse_hypr_workspaces(&r, &monitors).ok())
        .unwrap_or_default();
    let clients = bar_anchor::hypr::query("j/clients")
        .ok()
        .and_then(|r| parse_hypr_clients(&r).ok())
        .unwrap_or_default();
    let active_win = bar_anchor::hypr::query("j/activewindow")
        .ok()
        .and_then(|r| parse_hypr_active_window(&r));

    let active_ws_ids: HashSet<i64> = monitors.iter().map(|m| m.active_workspace_id).collect();
    update_heat(heat, &monitors, &workspaces, last_active_ws);

    // Prune urgency for addresses that closed or live on an active workspace.
    urgent_addrs.retain(|u| {
        clients
            .iter()
            .find(|c| normalize_addr(&c.address) == *u)
            .is_some_and(|c| !active_ws_ids.contains(&c.workspace_id))
    });

    for ws in &mut workspaces {
        let has_urgent = clients
            .iter()
            .any(|c| c.workspace_id == ws.id && urgent_addrs.contains(&normalize_addr(&c.address)));
        ws.urgent = has_urgent;
    }

    let mut urgent_vec: Vec<String> = urgent_addrs.iter().cloned().collect();
    urgent_vec.sort();

    Some(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses: urgent_vec,
        active_window_address: active_win.as_ref().map(|(a, _, _)| a.clone()),
        active_window_title: active_win.as_ref().map(|(_, _, t)| t.clone()),
        active_window_class: active_win.as_ref().map(|(_, c, _)| c.clone()),
        heat: if include_heat {
            heat.clone()
        } else {
            BTreeMap::new()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(name: &str, active_ws: i64) -> MonitorInfo {
        MonitorInfo {
            name: name.into(),
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
            reserved: [0.0; 4],
            active_workspace_id: active_ws,
            focused: true,
        }
    }

    fn ws(id: i64, windows: usize) -> WorkspaceInfo {
        WorkspaceInfo {
            id,
            name: id.to_string(),
            monitor: "DP-1".into(),
            windows,
            active: false,
            urgent: false,
            has_fullscreen: false,
            last_window_title: String::new(),
            tiled_layout: String::new(),
        }
    }

    #[test]
    fn heat_decays_only_on_workspace_switch_and_snaps_floor() {
        let mut heat = BTreeMap::new();
        heat.insert(9, 0.0105);
        let mut last = BTreeMap::new();

        // First observation counts as switching onto workspace 1.
        assert!(update_heat(
            &mut heat,
            &[mon("DP-1", 1)],
            &[ws(1, 0), ws(2, 2)],
            &mut last
        ));
        assert!((heat[&1] - 0.55).abs() < 1e-6);
        assert!((heat[&2] - 0.4).abs() < 1e-6);
        // 0.0105 * 0.92 = 0.00966 < 0.01, snapped to zero (removed).
        assert!(!heat.contains_key(&9));

        // Staying on workspace 1 must not decay heat.
        let before = heat.clone();
        assert!(!update_heat(
            &mut heat,
            &[mon("DP-1", 1)],
            &[ws(1, 0), ws(2, 2)],
            &mut last
        ));
        assert_eq!(heat, before);

        // Switching to workspace 2 decays ws 1 and bumps ws 2 (capped at 1.0).
        heat.insert(2, 0.8);
        assert!(update_heat(
            &mut heat,
            &[mon("DP-1", 2)],
            &[ws(1, 0), ws(2, 2)],
            &mut last
        ));
        assert!((heat[&1] - 0.55 * 0.92).abs() < 1e-6);
        assert!((heat[&2] - 1.0).abs() < 1e-6);
    }
}
