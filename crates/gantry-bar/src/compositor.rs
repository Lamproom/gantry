//! Compositor-agnostic workspace event stream and focus dispatch across
//! Hyprland, sway, and niri (using `bar-anchor`'s socket lookup rules).

use crate::hypr_ipc;
use gantry_core::workspace::{WorkspaceSnapshot, parse_niri_snapshot, parse_sway_snapshot};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

const SWAY_MAGIC: &[u8; 6] = b"i3-ipc";
const SWAY_RUN_COMMAND: u32 = 0;
const SWAY_GET_WORKSPACES: u32 = 1;
const SWAY_SUBSCRIBE: u32 = 2;
const SWAY_GET_OUTPUTS: u32 = 3;
const SWAY_GET_TREE: u32 = 4;

/// Starts the appropriate IPC listener for the active Wayland compositor.
pub fn start<F>(track_heat: Arc<AtomicBool>, on_snapshot: F)
where
    F: Fn(WorkspaceSnapshot) + Send + 'static,
{
    match bar_anchor::compositor() {
        Some("sway") => start_sway(on_snapshot),
        Some("niri") => start_niri(on_snapshot),
        _ => hypr_ipc::start(track_heat, on_snapshot),
    }
}

/// Focuses workspace `ws_id` on whichever compositor is active.
pub fn focus_workspace(ws_id: i64) {
    match bar_anchor::compositor() {
        Some("sway") => {
            if let Some(sock) = bar_anchor::sway::socket() {
                let payload = format!("workspace number {ws_id}");
                let _ = sway_ipc(&sock, SWAY_RUN_COMMAND, payload.as_bytes());
            }
        }
        Some("niri") => {
            if let Some(sock) = bar_anchor::niri::socket()
                && let Ok(mut s) = UnixStream::connect(sock)
            {
                let req = serde_json::json!({
                    "Action": { "FocusWorkspace": { "reference": { "Index": ws_id } } }
                });
                let _ = writeln!(s, "{req}");
            }
        }
        _ => hypr_ipc::focus_workspace(ws_id),
    }
}

fn sway_ipc(path: &std::path::Path, kind: u32, payload: &[u8]) -> Option<String> {
    let mut s = UnixStream::connect(path).ok()?;
    let mut msg = Vec::with_capacity(14 + payload.len());
    msg.extend_from_slice(SWAY_MAGIC);
    msg.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    msg.extend_from_slice(&kind.to_ne_bytes());
    msg.extend_from_slice(payload);
    s.write_all(&msg).ok()?;
    let mut head = [0u8; 14];
    s.read_exact(&mut head).ok()?;
    if &head[..6] != SWAY_MAGIC {
        return None;
    }
    let len = u32::from_ne_bytes([head[6], head[7], head[8], head[9]]) as usize;
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).ok()?;
    String::from_utf8(body).ok()
}

fn fetch_sway(sock: &std::path::Path) -> Option<WorkspaceSnapshot> {
    let outs = sway_ipc(sock, SWAY_GET_OUTPUTS, b"")?;
    let ws = sway_ipc(sock, SWAY_GET_WORKSPACES, b"")?;
    let tree = sway_ipc(sock, SWAY_GET_TREE, b"").unwrap_or_default();
    parse_sway_snapshot(&outs, &ws, &tree).ok()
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
            if let Some(snap) = fetch_sway(&sock) {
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
            msg.extend_from_slice(&SWAY_SUBSCRIBE.to_ne_bytes());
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
                if let Some(snap) = fetch_sway(&sock) {
                    on_snapshot(snap);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn fetch_niri() -> Option<WorkspaceSnapshot> {
    let outs = bar_anchor::niri::query("Outputs").ok()?;
    let ws = bar_anchor::niri::query("Workspaces").ok()?;
    let wins = bar_anchor::niri::query("Windows").unwrap_or_default();
    parse_niri_snapshot(&outs, &ws, &wins).ok()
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
            if let Some(snap) = fetch_niri() {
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
                if let Some(snap) = fetch_niri() {
                    on_snapshot(snap);
                }
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}
