//! Direct Hyprland `.socket2.sock` event stream + cached `.socket.sock` snapshot client.
//!
//! Uses a single `[[BATCH]]` request on `.socket.sock` (1 connection / 1 round-trip),
//! polls `.socket2.sock` directly with `libc::poll` (no helper reader thread), caps
//! event/reply reads, folds paired v1+v2 events with a 2 ms leading-edge micro-batch
//! capped at 25 ms so title spam never starves layout updates, and updates visible
//! titles/focus in memory with zero IPC when safe.

use gantry_core::workspace::{
    HyprEvent, MonitorInfo, WorkspaceInfo, WorkspaceSnapshot, parse_hypr_active_window,
    parse_hypr_clients, parse_hypr_event, parse_hypr_monitors, parse_hypr_workspaces,
};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const MICRO_BATCH: Duration = Duration::from_millis(2);
const COALESCE_MAX: Duration = Duration::from_millis(25);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const HEAT_DECAY: f64 = 0.92;
const HEAT_FLOOR: f64 = 0.01;
const HEAT_SWITCH_BUMP: f64 = 0.55;
const MAX_EVENT_LINE_BYTES: usize = 64 * 1024;
const MAX_QUERY_BYTES: u64 = 4 * 1024 * 1024;

/// Runs the Hyprland event listener loop sending deduplicated `Arc<WorkspaceSnapshot>` values.
pub fn run<F>(track_heat: Arc<AtomicBool>, on_snapshot: F)
where
    F: Fn(Arc<WorkspaceSnapshot>) + Send + 'static,
{
    let mut urgent_addrs: HashSet<String> = HashSet::new();
    let mut heat: BTreeMap<i64, f64> = BTreeMap::new();
    let mut last_active_ws: BTreeMap<String, i64> = BTreeMap::new();
    let mut last_snap: Option<Arc<WorkspaceSnapshot>> = None;

    loop {
        let Some(sock2) = bar_anchor::hypr::event_socket() else {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        };
        let sock1 = sock2.with_file_name(".socket.sock");

        if let Some(snap) = fetch_snapshot(
            &sock1,
            &mut urgent_addrs,
            &mut heat,
            &mut last_active_ws,
            track_heat.load(Ordering::Relaxed),
        ) && last_snap.as_deref() != Some(&snap)
        {
            let arc = Arc::new(snap);
            last_snap = Some(Arc::clone(&arc));
            on_snapshot(arc);
        }

        let Ok(mut stream) = UnixStream::connect(&sock2) else {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        };
        let _ = stream.set_nonblocking(true);
        let fd = stream.as_raw_fd();

        let mut raw_buf: Vec<u8> = Vec::with_capacity(1024);
        let mut tmp = [0u8; 4096];
        let mut discarding_line = false;
        let mut pending_lines: Vec<HyprEvent> = Vec::new();

        let mut layout_dirty = false;
        let mut title_dirty = false;
        let mut pending_mem_emit = false;
        let mut first_dirty = Instant::now();
        let mut pending_aw_class: Option<String> = None;
        let mut pending_aw_title: Option<String> = None;

        let flush_pending =
            |layout_dirty: &mut bool,
             title_dirty: &mut bool,
             pending_mem_emit: &mut bool,
             pending_aw_class: &mut Option<String>,
             pending_aw_title: &mut Option<String>,
             urgent_addrs: &mut HashSet<String>,
             heat: &mut BTreeMap<i64, f64>,
             last_active_ws: &mut BTreeMap<String, i64>,
             last_snap: &mut Option<Arc<WorkspaceSnapshot>>| {
                let heat_on = track_heat.load(Ordering::Relaxed);
                // If `activewindow` arrived without its paired `activewindowv2` before flush,
                // take both hints without short-circuiting and fetch an authoritative snapshot.
                let aw_c = pending_aw_class.take();
                let aw_t = pending_aw_title.take();
                if aw_c.is_some() || aw_t.is_some() {
                    *layout_dirty = true;
                }

                if *layout_dirty || last_snap.is_none() {
                    if let Some(snap) =
                        fetch_snapshot(&sock1, urgent_addrs, heat, last_active_ws, heat_on)
                    {
                        if should_emit_layout(last_snap.as_deref(), &snap, *pending_mem_emit) {
                            let arc = Arc::new(snap);
                            *last_snap = Some(Arc::clone(&arc));
                            on_snapshot(arc);
                        }
                    } else if *pending_mem_emit && let Some(cur) = last_snap.as_ref() {
                        on_snapshot(Arc::clone(cur));
                    }
                } else if *title_dirty && let Some(cur) = last_snap.as_ref() {
                    let mut next = (**cur).clone();
                    if fetch_active_window_only(&sock1, &mut next) {
                        let arc = Arc::new(next);
                        *last_snap = Some(Arc::clone(&arc));
                        on_snapshot(arc);
                    } else if *pending_mem_emit {
                        on_snapshot(Arc::clone(cur));
                    }
                } else if *pending_mem_emit && let Some(cur) = last_snap.as_ref() {
                    on_snapshot(Arc::clone(cur));
                }
                *layout_dirty = false;
                *title_dirty = false;
                *pending_mem_emit = false;
            };

        'conn: loop {
            if pending_lines.is_empty() {
                let wait_ms = if layout_dirty || title_dirty || pending_mem_emit {
                    let deadline = first_dirty + MICRO_BATCH;
                    let cap = first_dirty + COALESCE_MAX;
                    let rem = deadline.min(cap).saturating_duration_since(Instant::now());
                    rem.as_millis() as i32
                } else {
                    -1
                };
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: fd is an open UnixStream owned by this loop.
                let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if rc < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break 'conn;
                }
                if rc == 0 {
                    flush_pending(
                        &mut layout_dirty,
                        &mut title_dirty,
                        &mut pending_mem_emit,
                        &mut pending_aw_class,
                        &mut pending_aw_title,
                        &mut urgent_addrs,
                        &mut heat,
                        &mut last_active_ws,
                        &mut last_snap,
                    );
                    continue;
                }
                if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                    break 'conn;
                }
                if pfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                    loop {
                        match stream.read(&mut tmp) {
                            Ok(0) => break 'conn,
                            Ok(n) => {
                                if drain_hypr_events(
                                    &tmp[..n],
                                    &mut raw_buf,
                                    &mut discarding_line,
                                    &mut pending_lines,
                                ) {
                                    if !layout_dirty && !title_dirty && !pending_mem_emit {
                                        first_dirty = Instant::now();
                                    }
                                    layout_dirty = true;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(_) => break 'conn,
                        }
                    }
                }
                if pending_lines.is_empty() {
                    continue;
                }
            }

            for ev in pending_lines.drain(..) {
                let was_clean = !layout_dirty && !title_dirty && !pending_mem_emit;
                match ev {
                    HyprEvent::Urgent(addr) => {
                        if !addr.is_empty() {
                            urgent_addrs.insert(normalize_addr(&addr));
                        }
                        layout_dirty = true;
                    }
                    HyprEvent::WindowTitle { addr, title } => {
                        if let Some(cur) = last_snap.as_ref() {
                            let mut next = (**cur).clone();
                            match apply_title_event(&mut next, &addr, &title) {
                                TitleOutcome::EmittedChange => {
                                    last_snap = Some(Arc::new(next));
                                    pending_mem_emit = true;
                                }
                                TitleOutcome::BackgroundOnly => {
                                    last_snap = Some(Arc::new(next));
                                }
                                TitleOutcome::UnknownClient => {
                                    layout_dirty = true;
                                }
                            }
                        } else {
                            layout_dirty = true;
                        }
                    }
                    HyprEvent::Title => {
                        title_dirty = true;
                    }
                    HyprEvent::ActiveWindow { class, title } => {
                        pending_aw_class = Some(class);
                        pending_aw_title = Some(title);
                        if was_clean {
                            first_dirty = Instant::now();
                        }
                        // Wait briefly for the paired `activewindowv2>>ADDR` event before deciding IPC.
                        pending_mem_emit = true;
                        continue;
                    }
                    HyprEvent::ActiveWindowV2(addr) => {
                        let cls = pending_aw_class.take();
                        let ttl = pending_aw_title.take();
                        if let Some(cur) = last_snap.as_ref() {
                            let mut next = (**cur).clone();
                            match apply_active_window_v2(
                                &mut next,
                                &mut urgent_addrs,
                                &addr,
                                cls.as_deref(),
                                ttl.as_deref(),
                            ) {
                                FocusOutcome::UpdatedInMemory => {
                                    last_snap = Some(Arc::new(next));
                                    pending_mem_emit = true;
                                }
                                FocusOutcome::NeedsLayoutFetch => layout_dirty = true,
                                FocusOutcome::Unchanged => {}
                            }
                        } else {
                            layout_dirty = true;
                        }
                    }
                    _ => {
                        layout_dirty = true;
                    }
                }
                if was_clean && (layout_dirty || title_dirty || pending_mem_emit) {
                    first_dirty = Instant::now();
                }
            }
            if (layout_dirty || title_dirty || pending_mem_emit)
                && first_dirty.elapsed() >= COALESCE_MAX
            {
                flush_pending(
                    &mut layout_dirty,
                    &mut title_dirty,
                    &mut pending_mem_emit,
                    &mut pending_aw_class,
                    &mut pending_aw_title,
                    &mut urgent_addrs,
                    &mut heat,
                    &mut last_active_ws,
                    &mut last_snap,
                );
            }
        }
        // Clear transient compositor-scoped state on disconnect/restart.
        urgent_addrs.clear();
        heat.clear();
        last_active_ws.clear();
        thread::sleep(RECONNECT_BACKOFF);
    }
}

fn should_emit_layout(
    last_snap: Option<&WorkspaceSnapshot>,
    snap: &WorkspaceSnapshot,
    pending_mem_emit: bool,
) -> bool {
    last_snap != Some(snap) || pending_mem_emit
}

fn drain_hypr_events(
    chunk: &[u8],
    raw_buf: &mut Vec<u8>,
    discarding_line: &mut bool,
    out: &mut Vec<HyprEvent>,
) -> bool {
    let mut overflowed = false;
    let mut start = 0usize;
    while start < chunk.len() {
        if let Some(rel) = chunk[start..].iter().position(|&b| b == b'\n') {
            let seg = &chunk[start..start + rel];
            start += rel + 1;
            if *discarding_line {
                *discarding_line = false;
                raw_buf.clear();
                continue;
            }
            if raw_buf.len() + seg.len() <= MAX_EVENT_LINE_BYTES {
                raw_buf.extend_from_slice(seg);
                if let Ok(line) = std::str::from_utf8(raw_buf)
                    && let Some(ev) = parse_hypr_event(line)
                {
                    out.push(ev);
                }
            } else {
                overflowed = true;
            }
            raw_buf.clear();
        } else {
            let seg = &chunk[start..];
            if !*discarding_line {
                if raw_buf.len() + seg.len() > MAX_EVENT_LINE_BYTES {
                    raw_buf.clear();
                    *discarding_line = true;
                    overflowed = true;
                } else {
                    raw_buf.extend_from_slice(seg);
                }
            }
            break;
        }
    }
    overflowed
}

enum TitleOutcome {
    EmittedChange,
    BackgroundOnly,
    UnknownClient,
}

enum FocusOutcome {
    UpdatedInMemory,
    NeedsLayoutFetch,
    Unchanged,
}

fn strip_0x(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t)
}

fn is_empty_addr(raw: &str) -> bool {
    let s = strip_0x(raw);
    s.is_empty() || s.bytes().all(|b| b == b'0')
}

fn addrs_eq(a: &str, b: &str) -> bool {
    strip_0x(a).eq_ignore_ascii_case(strip_0x(b))
}

fn normalize_addr(addr: &str) -> String {
    strip_0x(addr).to_ascii_lowercase()
}

fn apply_title_event(snap: &mut WorkspaceSnapshot, addr: &str, title: &str) -> TitleOutcome {
    let Some(c) = snap.clients.iter_mut().find(|c| addrs_eq(&c.address, addr)) else {
        return TitleOutcome::UnknownClient;
    };
    let ws_id = c.workspace_id;
    let prev_title = c.title.clone();
    let client_changed = prev_title != title;
    if client_changed {
        c.title.clear();
        c.title.push_str(title);
    }
    let is_active_win = snap
        .active_window_address
        .as_deref()
        .is_some_and(|a| addrs_eq(a, addr));
    let mut visible_change = false;
    if is_active_win && snap.active_window_title.as_deref() != Some(title) {
        snap.active_window_title = Some(title.to_owned());
        visible_change = true;
    }
    let is_active_ws = snap.monitors.iter().any(|m| m.active_workspace_id == ws_id);
    if is_active_ws
        && let Some(ws) = snap.workspaces.iter_mut().find(|w| w.id == ws_id)
        && ws.last_window_title != title
        && (is_active_win
            || snap.active_window_address.is_none()
            || ws.last_window_title == prev_title)
    {
        ws.last_window_title.clear();
        ws.last_window_title.push_str(title);
        visible_change = true;
    }
    if visible_change {
        TitleOutcome::EmittedChange
    } else {
        TitleOutcome::BackgroundOnly
    }
}

fn apply_active_window_v2(
    snap: &mut WorkspaceSnapshot,
    urgent_addrs: &mut HashSet<String>,
    raw_addr: &str,
    class_hint: Option<&str>,
    title_hint: Option<&str>,
) -> FocusOutcome {
    if is_empty_addr(raw_addr) {
        let changed = snap.active_window_address.is_some()
            || snap.active_window_class.is_some()
            || snap.active_window_title.is_some();
        snap.active_window_address = None;
        snap.active_window_class = None;
        snap.active_window_title = None;
        return if changed {
            FocusOutcome::UpdatedInMemory
        } else {
            FocusOutcome::Unchanged
        };
    }
    let trimmed = strip_0x(raw_addr);
    let Some(c_idx) = snap
        .clients
        .iter()
        .position(|c| addrs_eq(&c.address, trimmed))
    else {
        return FocusOutcome::NeedsLayoutFetch;
    };
    let ws_id = snap.clients[c_idx].workspace_id;
    let is_scrolling = snap
        .workspaces
        .iter()
        .any(|w| w.id == ws_id && w.tiled_layout == "scrolling");
    if is_scrolling {
        // Focusing a column on a scrolling tape can pan `at[0]` coordinates across all columns.
        return FocusOutcome::NeedsLayoutFetch;
    }
    let c = &mut snap.clients[c_idx];
    if let Some(cls) = class_hint
        && !cls.is_empty()
    {
        c.class.clear();
        c.class.push_str(cls);
    }
    if let Some(ttl) = title_hint {
        c.title.clear();
        c.title.push_str(ttl);
    }
    let addr = c.address.clone();
    let cls = c.class.clone();
    let ttl = c.title.clone();

    let norm = normalize_addr(&addr);
    if urgent_addrs.remove(&norm) {
        return FocusOutcome::NeedsLayoutFetch;
    }
    let mut changed = snap.active_window_address.as_deref() != Some(addr.as_str())
        || snap.active_window_class.as_deref() != Some(cls.as_str())
        || snap.active_window_title.as_deref() != Some(ttl.as_str());
    snap.active_window_address = Some(addr);
    snap.active_window_class = Some(cls);
    snap.active_window_title = Some(ttl.clone());
    if let Some(ws) = snap.workspaces.iter_mut().find(|w| w.id == ws_id)
        && ws.last_window_title != ttl
    {
        ws.last_window_title = ttl;
        changed = true;
    }
    if changed {
        FocusOutcome::UpdatedInMemory
    } else {
        FocusOutcome::Unchanged
    }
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
        let prev = last_active_ws.get(m.name.as_str()).copied();
        if prev != Some(m.active_workspace_id) {
            last_active_ws.insert(m.name.clone(), m.active_workspace_id);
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

fn hypr_query(sock_path: &Path, req: &[u8]) -> std::io::Result<String> {
    let mut s = UnixStream::connect(sock_path)?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    s.write_all(req)?;
    let mut out = String::with_capacity(2048);
    s.take(MAX_QUERY_BYTES).read_to_string(&mut out)?;
    Ok(out)
}

fn fetch_active_window_only(sock1: &Path, last_snap: &mut WorkspaceSnapshot) -> bool {
    let active_win = match hypr_query(sock1, b"j/activewindow") {
        Ok(json)
            if serde_json::from_str::<serde_json::Value>(json.trim())
                .is_ok_and(|v| v.is_object()) =>
        {
            parse_hypr_active_window(&json)
        }
        _ => match bar_anchor::active_window() {
            Ok(opt) => opt.map(|w| (w.id, w.app_id, w.title)),
            Err(_) => return false,
        },
    };
    let (next_addr, next_class, next_title) = match &active_win {
        Some((a, c, t)) => (Some(a.as_str()), Some(c.as_str()), Some(t.as_str())),
        None => (None, None, None),
    };
    let mut changed = last_snap.active_window_address.as_deref() != next_addr
        || last_snap.active_window_class.as_deref() != next_class
        || last_snap.active_window_title.as_deref() != next_title;
    if let Some((addr, class, title)) = active_win {
        let mut active_ws = None;
        if let Some(c) = last_snap
            .clients
            .iter_mut()
            .find(|c| addrs_eq(&c.address, &addr))
        {
            if c.class != class || c.title != title {
                c.class = class.clone();
                c.title = title.clone();
                changed = true;
            }
            active_ws = Some(c.workspace_id);
        }
        if let Some(ws_id) = active_ws
            && let Some(ws) = last_snap.workspaces.iter_mut().find(|ws| ws.id == ws_id)
            && ws.last_window_title != title
        {
            ws.last_window_title = title.clone();
            changed = true;
        }
        last_snap.active_window_address = Some(addr);
        last_snap.active_window_class = Some(class);
        last_snap.active_window_title = Some(title);
    } else {
        last_snap.active_window_address = None;
        last_snap.active_window_class = None;
        last_snap.active_window_title = None;
    }
    changed
}

fn parse_hypr_parts(
    mon_json: &str,
    ws_json: &str,
    cl_json: &str,
    aw_json: &str,
) -> Option<WorkspaceSnapshot> {
    let monitors = parse_hypr_monitors(mon_json).ok()?;
    let workspaces = parse_hypr_workspaces(ws_json, &monitors).ok()?;
    let clients = parse_hypr_clients(cl_json).ok()?;
    let active_win = parse_hypr_active_window(aw_json);
    let (active_window_address, active_window_class, active_window_title) = match active_win {
        Some((a, c, t)) => (Some(a), Some(c), Some(t)),
        None => (None, None, None),
    };
    Some(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses: Vec::new(),
        active_window_address,
        active_window_class,
        active_window_title,
        heat: BTreeMap::new(),
    })
}

fn fetch_hypr_direct(sock1: &Path) -> Option<WorkspaceSnapshot> {
    // Fast path: 1 connection / 1 round-trip using Hyprland [[BATCH]] delimited by "\n\n\n".
    if let Ok(batch) = hypr_query(
        sock1,
        b"[[BATCH]]j/monitors;j/workspaces;j/clients;j/activewindow",
    ) {
        let mut parts = batch.split("\n\n\n").map(str::trim);
        if let (Some(m), Some(w), Some(c), Some(a)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && !m.is_empty()
            && !w.is_empty()
            && !c.is_empty()
            && !a.is_empty()
            && a.starts_with('{')
            && let Some(snap) = parse_hypr_parts(m, w, c, a)
        {
            return Some(snap);
        }
    }
    // Fallback for older emitters / unexpected batch replies.
    let mon_json = hypr_query(sock1, b"j/monitors").ok()?;
    let ws_json = hypr_query(sock1, b"j/workspaces").ok()?;
    let cl_json = hypr_query(sock1, b"j/clients").ok()?;
    let aw_json = hypr_query(sock1, b"j/activewindow")
        .ok()
        .unwrap_or_default();
    parse_hypr_parts(&mon_json, &ws_json, &cl_json, &aw_json)
}

fn fetch_snapshot(
    sock1: &Path,
    urgent_addrs: &mut HashSet<String>,
    heat: &mut BTreeMap<i64, f64>,
    last_active_ws: &mut BTreeMap<String, i64>,
    include_heat: bool,
) -> Option<WorkspaceSnapshot> {
    let mut snap = fetch_hypr_direct(sock1).or_else(crate::compositor::fetch_typed_snapshot)?;
    update_heat(heat, &snap.monitors, &snap.workspaces, last_active_ws);

    urgent_addrs.retain(|u| {
        snap.clients
            .iter()
            .find(|c| addrs_eq(&c.address, u))
            .is_some_and(|c| {
                !snap
                    .monitors
                    .iter()
                    .any(|m| m.active_workspace_id == c.workspace_id)
            })
    });

    for ws in &mut snap.workspaces {
        let has_urgent = !urgent_addrs.is_empty()
            && snap.clients.iter().any(|c| {
                c.workspace_id == ws.id && urgent_addrs.iter().any(|u| addrs_eq(&c.address, u))
            });
        ws.urgent = has_urgent;
    }

    let mut urgent_vec: Vec<String> = urgent_addrs.iter().cloned().collect();
    urgent_vec.sort();
    snap.urgent_addresses = urgent_vec;
    snap.heat = if include_heat {
        heat.clone()
    } else {
        BTreeMap::new()
    };
    Some(snap)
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

        assert!(update_heat(
            &mut heat,
            &[mon("DP-1", 1)],
            &[ws(1, 0), ws(2, 2)],
            &mut last
        ));
        assert!((heat[&1] - 0.55).abs() < 1e-6);
        assert!((heat[&2] - 0.4).abs() < 1e-6);
        assert!(!heat.contains_key(&9));

        let before = heat.clone();
        assert!(!update_heat(
            &mut heat,
            &[mon("DP-1", 1)],
            &[ws(1, 0), ws(2, 2)],
            &mut last
        ));
        assert_eq!(heat, before);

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

    #[test]
    fn empty_addr_handles_0x0() {
        assert!(is_empty_addr(""));
        assert!(is_empty_addr("0"));
        assert!(is_empty_addr("0x0"));
        assert!(is_empty_addr("0x0000"));
        assert!(!is_empty_addr("0x1a2b"));
    }

    #[test]
    fn layout_emit_respects_pending_mem_emit_and_drain_flags_overflow() {
        let snap = WorkspaceSnapshot::default();
        assert!(!should_emit_layout(Some(&snap), &snap, false));
        assert!(should_emit_layout(Some(&snap), &snap, true));
        let mut raw = vec![b'a'; MAX_EVENT_LINE_BYTES - 10];
        let mut disc = false;
        let mut out = Vec::new();
        assert!(drain_hypr_events(
            &vec![b'b'; 20]
                .into_iter()
                .chain(std::iter::once(b'\n'))
                .collect::<Vec<_>>(),
            &mut raw,
            &mut disc,
            &mut out
        ));
    }
}
