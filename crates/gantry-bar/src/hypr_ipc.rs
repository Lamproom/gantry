//! Direct Hyprland `.socket2.sock` event stream + `.socket.sock` snapshot client.
//!
//! Avoids spawning `hyprctl` subprocesses completely: reads live events over
//! Hyprland's UNIX socket, coalesces bursts over 25 ms, tracks urgency and
//! per-workspace activity heat, and emits updated `WorkspaceSnapshot` values.

use gantry_core::workspace::{
    HyprEvent, WorkspaceSnapshot, hypr_socket2_path, parse_hypr_active_window, parse_hypr_clients,
    parse_hypr_event, parse_hypr_monitors, parse_hypr_workspaces,
};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(25);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Spawns the Hyprland event listener thread sending coalesced snapshots to `on_snapshot`.
pub fn start<F>(on_snapshot: F)
where
    F: Fn(WorkspaceSnapshot) + Send + 'static,
{
    thread::spawn(move || {
        let mut urgent_addrs: HashSet<String> = HashSet::new();
        let mut heat: BTreeMap<i64, f64> = BTreeMap::new();
        let mut last_active_ws: BTreeMap<String, i64> = BTreeMap::new();

        // Send initial state immediately.
        if let Some(snap) = fetch_snapshot(&mut urgent_addrs, &mut heat, &mut last_active_ws) {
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

            let mut dirty = false;
            let mut last_event = Instant::now();
            loop {
                let timeout = if dirty {
                    DEBOUNCE.saturating_sub(last_event.elapsed())
                } else {
                    Duration::from_millis(500)
                };
                match ev_rx.recv_timeout(timeout) {
                    Ok(HyprEvent::Urgent(addr)) => {
                        if !addr.is_empty() {
                            urgent_addrs.insert(normalize_addr(&addr));
                        }
                        dirty = true;
                        last_event = Instant::now();
                    }
                    Ok(_) => {
                        dirty = true;
                        last_event = Instant::now();
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if dirty {
                            if let Some(snap) =
                                fetch_snapshot(&mut urgent_addrs, &mut heat, &mut last_active_ws)
                            {
                                on_snapshot(snap);
                            }
                            dirty = false;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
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

fn fetch_snapshot(
    urgent_addrs: &mut HashSet<String>,
    heat: &mut BTreeMap<i64, f64>,
    last_active_ws: &mut BTreeMap<String, i64>,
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

    // Decay existing heat slightly on every change.
    for v in heat.values_mut() {
        *v = (*v * 0.92).max(0.0);
    }

    // Track workspace switches for heat bump and clearing urgency on viewed workspaces.
    let mut active_ws_ids = HashSet::new();
    for m in &monitors {
        active_ws_ids.insert(m.active_workspace_id);
        let prev = last_active_ws.insert(m.name.clone(), m.active_workspace_id);
        if prev != Some(m.active_workspace_id) {
            let entry = heat.entry(m.active_workspace_id).or_insert(0.0);
            *entry = (*entry + 0.55).min(1.0);
        }
    }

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
        let baseline = (ws.windows as f64 / 5.0).clamp(0.0, 0.7);
        let entry = heat.entry(ws.id).or_insert(baseline);
        if *entry < baseline {
            *entry = baseline;
        }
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
        heat: heat.clone(),
    })
}
