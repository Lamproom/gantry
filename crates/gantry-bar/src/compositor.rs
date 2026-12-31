//! Compositor-agnostic workspace event stream and off-thread focus dispatch across
//! Hyprland, sway, niri, and Roadbed.
//!
//! Avoids `bar_anchor`'s per-query socket discovery probing on hot paths by caching
//! the resolved command socket (pipelined persistent socket on sway, cached path on
//! niri, Roadbed, and Hyprland), polling event sockets directly via `libc::poll` (zero
//! helper reader threads), coalescing event bursts, and validating framing/caps.

use crate::hypr_ipc;
use gantry_core::workspace::{
    ClientInfo, MonitorInfo, WorkspaceInfo, WorkspaceSnapshot, parse_niri_snapshot,
    parse_sway_snapshot,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const SWAY_MAGIC: &[u8; 6] = b"i3-ipc";
const SWAY_RUN_COMMAND: u32 = 0;
const SWAY_GET_WORKSPACES: u32 = 1;
const SWAY_GET_OUTPUTS: u32 = 3;
const SWAY_GET_TREE: u32 = 4;
const SWAY_EVENT_MASK: u32 = 0x8000_0000;
const SWAY_EVENT_WINDOW: u32 = SWAY_EVENT_MASK | 3;
const MICRO_BATCH: Duration = Duration::from_millis(2);
const COALESCE_MAX: Duration = Duration::from_millis(25);
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const MAX_EVENT_LINE_BYTES: usize = 64 * 1024;
const MAX_QUERY_BYTES: u64 = 4 * 1024 * 1024;

/// Starts the appropriate IPC listener for the active Wayland compositor off the GTK thread.
pub fn start<F>(track_heat: Arc<AtomicBool>, on_snapshot: F)
where
    F: Fn(Arc<WorkspaceSnapshot>) + Send + 'static,
{
    thread::spawn(move || match bar_anchor::compositor_kind() {
        Some(bar_anchor::Compositor::Sway) => run_sway(on_snapshot),
        Some(c) if c.is_niri_like() => run_niri(on_snapshot),
        _ => hypr_ipc::run(track_heat, on_snapshot),
    });
}

enum FocusResult {
    Ok,
    NotSent,
    Rejected,
    SentNoAck,
}

fn focus_socket(kind: Option<bar_anchor::Compositor>) -> Option<PathBuf> {
    match kind {
        Some(bar_anchor::Compositor::Sway) => bar_anchor::sway::socket(),
        Some(c) if c.is_niri_like() => bar_anchor::wm::niri_like_socket(),
        _ => bar_anchor::hypr::event_socket().map(|p| p.with_file_name(".socket.sock")),
    }
}

/// Focuses workspace `ws_id` asynchronously on a single worker thread with cached socket
/// resolution so GTK click and scroll handlers never block or re-probe sockets.
pub fn focus_workspace(ws_id: i64) {
    static FOCUS_TX: OnceLock<mpsc::Sender<i64>> = OnceLock::new();
    let tx = FOCUS_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<i64>();
        thread::spawn(move || {
            let kind = bar_anchor::compositor_kind();
            let mut cached_sock = focus_socket(kind);
            while let Ok(mut ws) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    ws = newer;
                }
                let res = match (kind, cached_sock.as_deref()) {
                    (Some(bar_anchor::Compositor::Sway), Some(sock)) => sway_focus_direct(sock, ws),
                    (Some(c), Some(sock)) if c.is_niri_like() => niri_focus_direct(sock, ws),
                    (Some(bar_anchor::Compositor::Hyprland) | None, Some(sock)) => {
                        hypr_focus_direct(sock, ws)
                    }
                    _ => FocusResult::NotSent,
                };
                if matches!(res, FocusResult::NotSent | FocusResult::Rejected) {
                    let _ = bar_anchor::switch_workspace(&bar_anchor::WorkspaceRef::Id(ws));
                    cached_sock = focus_socket(kind);
                }
            }
        });
        tx
    });
    let _ = tx.send(ws_id);
}

fn hypr_focus_direct(sock: &Path, ws_id: i64) -> FocusResult {
    let Ok(mut s) = UnixStream::connect(sock) else {
        return FocusResult::NotSent;
    };
    let _ = s.set_write_timeout(Some(Duration::from_millis(300)));
    let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
    let cmd = format!("dispatch workspace {ws_id}");
    if s.write_all(cmd.as_bytes()).is_err() {
        return FocusResult::NotSent;
    }
    let mut reply = [0u8; 64];
    loop {
        match s.read(&mut reply) {
            Ok(0) => return FocusResult::SentNoAck,
            Ok(n) => {
                return if reply[..n].starts_with(b"ok") {
                    FocusResult::Ok
                } else {
                    FocusResult::Rejected
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return FocusResult::SentNoAck,
        }
    }
}

#[derive(Deserialize)]
struct SwayOk {
    success: bool,
}

#[derive(Deserialize)]
struct SwayEventChange {
    #[serde(default)]
    change: String,
}

fn sway_subscribe_ok(body: &str) -> bool {
    serde_json::from_str::<SwayOk>(body).is_ok_and(|r| r.success)
}

fn sway_command_ok(body: &str) -> bool {
    serde_json::from_str::<Vec<SwayOk>>(body)
        .is_ok_and(|v| !v.is_empty() && v.iter().all(|r| r.success))
}

fn sway_focus_direct(sock: &Path, ws_id: i64) -> FocusResult {
    let Ok(mut s) = UnixStream::connect(sock) else {
        return FocusResult::NotSent;
    };
    let _ = s.set_write_timeout(Some(Duration::from_millis(300)));
    let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
    let cmd = format!("workspace number {ws_id}");
    let mut head = [0u8; 14];
    head[0..6].copy_from_slice(SWAY_MAGIC);
    head[6..10].copy_from_slice(&(cmd.len() as u32).to_ne_bytes());
    head[10..14].copy_from_slice(&SWAY_RUN_COMMAND.to_ne_bytes());
    if s.write_all(&head).is_err() || s.write_all(cmd.as_bytes()).is_err() {
        return FocusResult::NotSent;
    }
    let mut buf = Vec::new();
    match sway_read_reply(&mut s, &mut buf) {
        Ok((_, body)) if sway_command_ok(body) => FocusResult::Ok,
        Ok(_) => FocusResult::Rejected,
        Err(_) => FocusResult::SentNoAck,
    }
}

/// Fallback typed snapshot mapper using `bar-anchor` APIs if direct queries fail.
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
    let (active_window_address, active_window_class, active_window_title) = match active_win {
        Some(w) => (Some(w.id), Some(w.app_id), Some(w.title)),
        None => (None, None, None),
    };
    Some(WorkspaceSnapshot {
        monitors,
        workspaces,
        clients,
        urgent_addresses,
        active_window_address,
        active_window_class,
        active_window_title,
        heat: BTreeMap::new(),
    })
}

fn sway_write_header(out: &mut Vec<u8>, msg_type: u32, payload_len: u32) {
    out.extend_from_slice(SWAY_MAGIC);
    out.extend_from_slice(&payload_len.to_ne_bytes());
    out.extend_from_slice(&msg_type.to_ne_bytes());
}

fn sway_read_reply<'a>(
    stream: &mut UnixStream,
    buf: &'a mut Vec<u8>,
) -> std::io::Result<(u32, &'a str)> {
    let mut head = [0u8; 14];
    stream.read_exact(&mut head)?;
    if &head[0..6] != SWAY_MAGIC {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad sway ipc magic",
        ));
    }
    let len = u32::from_ne_bytes([head[6], head[7], head[8], head[9]]) as usize;
    let msg_type = u32::from_ne_bytes([head[10], head[11], head[12], head[13]]);
    if len as u64 > MAX_QUERY_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "sway ipc payload too large",
        ));
    }
    buf.resize(len, 0);
    stream.read_exact(&mut buf[..len])?;
    let s = std::str::from_utf8(&buf[..len])
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok((msg_type, s))
}

struct SwayScratch {
    outs: Vec<u8>,
    wss: Vec<u8>,
    tree: Vec<u8>,
    req: Vec<u8>,
}

impl SwayScratch {
    fn new() -> Self {
        let mut req = Vec::with_capacity(42);
        sway_write_header(&mut req, SWAY_GET_OUTPUTS, 0);
        sway_write_header(&mut req, SWAY_GET_WORKSPACES, 0);
        sway_write_header(&mut req, SWAY_GET_TREE, 0);
        Self {
            outs: Vec::with_capacity(4096),
            wss: Vec::with_capacity(2048),
            tree: Vec::with_capacity(8192),
            req,
        }
    }
}

fn fetch_sway_direct(
    cmd_sock: &mut Option<UnixStream>,
    sock_path: &Path,
    scratch: &mut SwayScratch,
) -> Option<WorkspaceSnapshot> {
    for attempt in 0..2 {
        if cmd_sock.is_none() {
            let s = UnixStream::connect(sock_path).ok()?;
            let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
            let _ = s.set_write_timeout(Some(Duration::from_millis(800)));
            *cmd_sock = Some(s);
        }
        let s = cmd_sock.as_mut()?;
        // Pipeline all 3 requests before reading replies, reusing persistent Vec buffers.
        let res = (|| -> std::io::Result<()> {
            s.write_all(&scratch.req)?;
            let _ = sway_read_reply(s, &mut scratch.outs)?;
            let _ = sway_read_reply(s, &mut scratch.wss)?;
            let _ = sway_read_reply(s, &mut scratch.tree)?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                let outs = std::str::from_utf8(&scratch.outs).ok()?;
                let wss = std::str::from_utf8(&scratch.wss).ok()?;
                let tree = std::str::from_utf8(&scratch.tree).ok()?;
                return parse_sway_snapshot(outs, wss, tree).ok();
            }
            Err(_) => {
                *cmd_sock = None;
                if attempt == 1 {
                    return None;
                }
            }
        }
    }
    None
}

fn sway_event_relevant(msg_type: u32, payload: &[u8]) -> bool {
    if (msg_type & SWAY_EVENT_MASK) == 0 {
        return false;
    }
    if msg_type == SWAY_EVENT_WINDOW
        && let Ok(ev) = serde_json::from_slice::<SwayEventChange>(payload)
        && ev.change == "mark"
    {
        return false;
    }
    true
}

fn run_sway<F>(on_snapshot: F)
where
    F: Fn(Arc<WorkspaceSnapshot>) + Send + 'static,
{
    let mut last_snap: Option<Arc<WorkspaceSnapshot>> = None;
    let mut scratch = SwayScratch::new();
    let mut ev_buf = Vec::with_capacity(2048);

    loop {
        let Some(sock) = bar_anchor::sway::socket() else {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        };
        let mut cmd_sock: Option<UnixStream> = None;
        if let Some(snap) =
            fetch_sway_direct(&mut cmd_sock, &sock, &mut scratch).or_else(fetch_typed_snapshot)
            && last_snap.as_deref() != Some(&snap)
        {
            let arc = Arc::new(snap);
            last_snap = Some(Arc::clone(&arc));
            on_snapshot(arc);
        }
        let Ok(mut stream) = UnixStream::connect(&sock) else {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
        let payload = br#"["workspace","window","output"]"#;
        let mut msg = Vec::with_capacity(14 + payload.len());
        sway_write_header(&mut msg, bar_anchor::sway::SUBSCRIBE, payload.len() as u32);
        msg.extend_from_slice(payload);
        if stream.write_all(&msg).is_err() {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        }
        // Validate SUBSCRIBE ack before entering the non-blocking poll loop.
        let ack_ok = sway_read_reply(&mut stream, &mut ev_buf)
            .is_ok_and(|(_, body)| sway_subscribe_ok(body));
        if !ack_ok {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        }
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_nonblocking(true);
        let fd = stream.as_raw_fd();

        let mut frame_buf = Vec::with_capacity(2048);
        let mut tmp = [0u8; 4096];
        let mut dirty = false;
        let mut first_dirty = Instant::now();

        'conn: loop {
            let wait_ms = if dirty {
                let deadline = first_dirty + MICRO_BATCH;
                let cap = first_dirty + COALESCE_MAX;
                deadline
                    .min(cap)
                    .saturating_duration_since(Instant::now())
                    .as_millis() as i32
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
                if let Some(snap) = fetch_sway_direct(&mut cmd_sock, &sock, &mut scratch)
                    .or_else(fetch_typed_snapshot)
                    && last_snap.as_deref() != Some(&snap)
                {
                    let arc = Arc::new(snap);
                    last_snap = Some(Arc::clone(&arc));
                    on_snapshot(arc);
                }
                dirty = false;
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
                            frame_buf.extend_from_slice(&tmp[..n]);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break 'conn,
                    }
                }
                let mut off = 0usize;
                let mut saw_event = false;
                while frame_buf.len() - off >= 14 {
                    if &frame_buf[off..off + 6] != SWAY_MAGIC {
                        break 'conn;
                    }
                    let len = u32::from_ne_bytes([
                        frame_buf[off + 6],
                        frame_buf[off + 7],
                        frame_buf[off + 8],
                        frame_buf[off + 9],
                    ]) as usize;
                    let msg_type = u32::from_ne_bytes([
                        frame_buf[off + 10],
                        frame_buf[off + 11],
                        frame_buf[off + 12],
                        frame_buf[off + 13],
                    ]);
                    if len as u64 > MAX_QUERY_BYTES {
                        break 'conn;
                    }
                    if frame_buf.len() - off < 14 + len {
                        break;
                    }
                    let body = &frame_buf[off + 14..off + 14 + len];
                    if sway_event_relevant(msg_type, body) {
                        saw_event = true;
                    }
                    off += 14 + len;
                }
                if off > 0 {
                    frame_buf.drain(..off);
                }
                if saw_event {
                    if !dirty {
                        dirty = true;
                        first_dirty = Instant::now();
                    }
                    if first_dirty.elapsed() >= COALESCE_MAX {
                        if let Some(snap) = fetch_sway_direct(&mut cmd_sock, &sock, &mut scratch)
                            .or_else(fetch_typed_snapshot)
                            && last_snap.as_deref() != Some(&snap)
                        {
                            let arc = Arc::new(snap);
                            last_snap = Some(Arc::clone(&arc));
                            on_snapshot(arc);
                        }
                        dirty = false;
                    }
                }
            }
        }
        thread::sleep(RECONNECT_BACKOFF);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NiriWsRef {
    Id(u64),
    Index(u8),
    Name(String),
}

impl NiriWsRef {
    fn to_json(&self) -> serde_json::Value {
        match self {
            NiriWsRef::Id(id) => serde_json::json!({ "Id": id }),
            NiriWsRef::Index(idx) => serde_json::json!({ "Index": idx }),
            NiriWsRef::Name(name) => serde_json::json!({ "Name": name }),
        }
    }
}

static NIRI_WS_REFS: OnceLock<Mutex<BTreeMap<i64, NiriWsRef>>> = OnceLock::new();

fn niri_ws_refs_cache() -> &'static Mutex<BTreeMap<i64, NiriWsRef>> {
    NIRI_WS_REFS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn parse_niri_workspace_refs(workspaces_json: &str) -> Option<BTreeMap<i64, NiriWsRef>> {
    #[derive(Deserialize)]
    struct NiriWs {
        id: u64,
        #[serde(default)]
        idx: i64,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        output: Option<String>,
    }
    #[derive(Deserialize)]
    struct NiriWorkspacesWrap {
        #[serde(rename = "Workspaces")]
        workspaces: Vec<NiriWs>,
    }
    #[derive(Deserialize)]
    enum NiriReply<T> {
        Ok(T),
        Err(serde::de::IgnoredAny),
    }

    let raw_ws =
        match serde_json::from_str::<NiriReply<NiriWorkspacesWrap>>(workspaces_json).ok()? {
            NiriReply::Ok(wrap) => wrap.workspaces,
            NiriReply::Err(_) => return None,
        };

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

    let multi_output = raw_ws
        .iter()
        .filter_map(|w| w.output.as_deref())
        .filter(|o| !o.is_empty())
        .collect::<BTreeSet<_>>()
        .len()
        > 1;
    let mut refs = BTreeMap::new();
    for w in &raw_ws {
        let Some(&target_id) = ws_id_to_idx.get(&w.id) else {
            continue;
        };
        let ws_ref = if let Some(name) = w
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| *n == target_id.to_string())
        {
            NiriWsRef::Name(name.to_owned())
        } else if w.idx != target_id || multi_output {
            NiriWsRef::Id(w.id)
        } else if let Ok(idx) = u8::try_from(target_id)
            && idx >= 1
        {
            NiriWsRef::Index(idx)
        } else {
            NiriWsRef::Id(w.id)
        };
        refs.insert(target_id, ws_ref);
    }
    Some(refs)
}

fn update_niri_ws_refs(workspaces_json: &str) {
    if let Some(refs) = parse_niri_workspace_refs(workspaces_json)
        && let Ok(mut cache) = niri_ws_refs_cache().lock()
    {
        *cache = refs;
    }
}

fn cached_niri_ws_ref(ws_id: i64) -> Option<NiriWsRef> {
    niri_ws_refs_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&ws_id).cloned())
}

fn niri_focus_request(ws_id: i64, cached_ref: Option<&NiriWsRef>) -> Option<String> {
    let reference = match cached_ref {
        Some(r) => r.to_json(),
        None => {
            let idx = u8::try_from(ws_id).ok().filter(|n| *n >= 1)?;
            serde_json::json!({ "Index": idx })
        }
    };
    let req = serde_json::json!({
        "Action": { "FocusWorkspace": { "reference": reference } }
    });
    Some(format!("{req}\n"))
}

fn niri_focus_direct_with_ref(
    sock: &Path,
    ws_id: i64,
    cached_ref: Option<&NiriWsRef>,
) -> FocusResult {
    use std::io::{BufRead, BufReader};
    let Some(req) = niri_focus_request(ws_id, cached_ref) else {
        return FocusResult::NotSent;
    };
    let Ok(mut s) = UnixStream::connect(sock) else {
        return FocusResult::NotSent;
    };
    let _ = s.set_write_timeout(Some(Duration::from_millis(300)));
    let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
    if s.write_all(req.as_bytes()).is_err() {
        return FocusResult::NotSent;
    }
    let mut reply = String::new();
    match BufReader::new(s.take(MAX_QUERY_BYTES)).read_line(&mut reply) {
        Ok(0) | Err(_) => FocusResult::SentNoAck,
        Ok(_) => {
            if bar_anchor::niri::parse_action_reply(&reply).is_ok() {
                FocusResult::Ok
            } else {
                FocusResult::Rejected
            }
        }
    }
}

fn niri_focus_direct(sock: &Path, ws_id: i64) -> FocusResult {
    niri_focus_direct_with_ref(sock, ws_id, cached_niri_ws_ref(ws_id).as_ref())
}

fn niri_query(sock_path: &Path, req: &[u8]) -> std::io::Result<String> {
    use std::io::{BufRead, BufReader};
    let mut s = UnixStream::connect(sock_path)?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(800)));
    s.write_all(req)?;
    let mut out = String::with_capacity(2048);
    BufReader::new(s.take(MAX_QUERY_BYTES)).read_line(&mut out)?;
    Ok(out)
}

fn fetch_niri_direct(sock_path: &Path) -> Option<WorkspaceSnapshot> {
    let outs = niri_query(sock_path, b"\"Outputs\"\n").ok()?;
    let wss = niri_query(sock_path, b"\"Workspaces\"\n").ok()?;
    update_niri_ws_refs(&wss);
    let wins = niri_query(sock_path, b"\"Windows\"\n").ok()?;
    parse_niri_snapshot(&outs, &wss, &wins).ok()
}

fn niri_event_relevant(line: &str) -> bool {
    let t = line.trim();
    // Keep WindowLayoutsChanged so column resizes update tape widths promptly.
    !(t.starts_with("{\"KeyboardLayoutsChanged\"")
        || t.starts_with("{\"KeyboardLayoutSwitched\"")
        || t.starts_with("{\"OverviewOpenedOrClosed\"")
        || t.starts_with("{\"ConfigLoaded\"")
        || t.starts_with("{\"ScreenshotCaptured\"")
        || t.starts_with("{\"RoadbedPointerPress\"")
        || t.starts_with("{\"TouchpadToggled\"")
        || t.starts_with("{\"CastsChanged\"")
        || t.starts_with("{\"CastStartedOrChanged\"")
        || t.starts_with("{\"CastStopped\"")
        || t.starts_with("{\"Ok\":\"Handled\"")
        || t.is_empty())
}

fn run_niri<F>(on_snapshot: F)
where
    F: Fn(Arc<WorkspaceSnapshot>) + Send + 'static,
{
    let mut last_snap: Option<Arc<WorkspaceSnapshot>> = None;
    loop {
        let Some(sock) = bar_anchor::wm::niri_like_socket() else {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        };
        if let Some(snap) = fetch_niri_direct(&sock).or_else(fetch_typed_snapshot)
            && last_snap.as_deref() != Some(&snap)
        {
            let arc = Arc::new(snap);
            last_snap = Some(Arc::clone(&arc));
            on_snapshot(arc);
        }
        let Ok(mut stream) = UnixStream::connect(&sock) else {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        };
        if stream.write_all(b"\"EventStream\"\n").is_err() {
            thread::sleep(RECONNECT_BACKOFF);
            continue;
        }
        let _ = stream.set_nonblocking(true);
        let fd = stream.as_raw_fd();

        let mut raw_buf: Vec<u8> = Vec::with_capacity(1024);
        let mut tmp = [0u8; 4096];
        let mut discarding_line = false;
        let mut dirty = false;
        let mut first_dirty = Instant::now();

        'conn: loop {
            let wait_ms = if dirty {
                let deadline = first_dirty + MICRO_BATCH;
                let cap = first_dirty + COALESCE_MAX;
                deadline
                    .min(cap)
                    .saturating_duration_since(Instant::now())
                    .as_millis() as i32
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
                if let Some(snap) = fetch_niri_direct(&sock).or_else(fetch_typed_snapshot)
                    && last_snap.as_deref() != Some(&snap)
                {
                    let arc = Arc::new(snap);
                    last_snap = Some(Arc::clone(&arc));
                    on_snapshot(arc);
                }
                dirty = false;
                continue;
            }
            if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                break 'conn;
            }
            if pfd.revents & (libc::POLLIN | libc::POLLHUP) != 0 {
                let mut saw_relevant = false;
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break 'conn,
                        Ok(n) => {
                            let chunk = &tmp[..n];
                            let mut start = 0usize;
                            while start < chunk.len() {
                                if let Some(rel) = chunk[start..].iter().position(|&b| b == b'\n') {
                                    let seg = &chunk[start..start + rel];
                                    start += rel + 1;
                                    if discarding_line {
                                        discarding_line = false;
                                        raw_buf.clear();
                                        continue;
                                    }
                                    if raw_buf.len() + seg.len() <= MAX_EVENT_LINE_BYTES {
                                        raw_buf.extend_from_slice(seg);
                                        if let Ok(line) = std::str::from_utf8(&raw_buf)
                                            && niri_event_relevant(line)
                                        {
                                            saw_relevant = true;
                                        }
                                    } else {
                                        saw_relevant = true;
                                    }
                                    raw_buf.clear();
                                } else {
                                    let seg = &chunk[start..];
                                    if !discarding_line {
                                        if raw_buf.len() + seg.len() > MAX_EVENT_LINE_BYTES {
                                            raw_buf.clear();
                                            discarding_line = true;
                                            saw_relevant = true;
                                        } else {
                                            raw_buf.extend_from_slice(seg);
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break 'conn,
                    }
                }
                if saw_relevant {
                    if !dirty {
                        dirty = true;
                        first_dirty = Instant::now();
                    }
                    if first_dirty.elapsed() >= COALESCE_MAX {
                        if let Some(snap) = fetch_niri_direct(&sock).or_else(fetch_typed_snapshot)
                            && last_snap.as_deref() != Some(&snap)
                        {
                            let arc = Arc::new(snap);
                            last_snap = Some(Arc::clone(&arc));
                            on_snapshot(arc);
                        }
                        dirty = false;
                    }
                }
            }
        }
        thread::sleep(RECONNECT_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sway_spaced_json_acks_and_window_change() {
        assert!(sway_subscribe_ok(r#"{ "success": true }"#));
        assert!(sway_subscribe_ok(r#"{"success":true}"#));
        assert!(!sway_subscribe_ok(r#"{ "success": false }"#));
        assert!(sway_command_ok(r#"[{ "success": true }]"#));
        assert!(!sway_command_ok(r#"[{ "success": false }]"#));
        assert!(!sway_command_ok("[]"));
        assert!(!sway_event_relevant(
            SWAY_EVENT_WINDOW,
            br#"{ "change": "mark", "container": {} }"#
        ));
        assert!(sway_event_relevant(
            SWAY_EVENT_WINDOW,
            br#"{ "change": "focus", "container": { "name": "\"change\":\"mark\"" } }"#
        ));
    }

    #[test]
    fn hypr_focus_direct_distinguishes_ok_rejected_and_eof() {
        use std::os::unix::net::UnixListener;

        fn run_mock(reply: Option<&'static [u8]>) -> FocusResult {
            let dir = std::env::temp_dir().join(format!(
                "gantry-hypr-focus-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let sock = dir.join(".socket.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let srv = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req = [0u8; 64];
                let _ = conn.read(&mut req);
                if let Some(bytes) = reply {
                    let _ = conn.write_all(bytes);
                }
            });
            let res = hypr_focus_direct(&sock, 3);
            let _ = srv.join();
            let _ = std::fs::remove_dir_all(&dir);
            res
        }

        assert!(matches!(run_mock(Some(b"ok")), FocusResult::Ok));
        assert!(matches!(
            run_mock(Some(b"error: [string \"return hl.dispatch(workspace 3)\"]")),
            FocusResult::Rejected
        ));
        assert!(matches!(run_mock(None), FocusResult::SentNoAck));
    }

    #[test]
    fn niri_focus_request_formats_index_name_and_id_refs() {
        let idx_req = niri_focus_request(3, None).unwrap();
        assert!(idx_req.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&idx_req).unwrap(),
            serde_json::json!({
                "Action": { "FocusWorkspace": { "reference": { "Index": 3 } } }
            })
        );

        let name_req = niri_focus_request(6, Some(&NiriWsRef::Name("6".into()))).unwrap();
        assert!(name_req.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&name_req).unwrap(),
            serde_json::json!({
                "Action": { "FocusWorkspace": { "reference": { "Name": "6" } } }
            })
        );

        let id_req = niri_focus_request(3, Some(&NiriWsRef::Id(201))).unwrap();
        assert!(id_req.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&id_req).unwrap(),
            serde_json::json!({
                "Action": { "FocusWorkspace": { "reference": { "Id": 201 } } }
            })
        );

        assert!(niri_focus_request(0, None).is_none());
        assert!(niri_focus_request(-1, None).is_none());
        assert!(niri_focus_request(256, None).is_none());
    }

    #[test]
    fn parse_niri_workspace_refs_resolves_single_and_dual_monitor_layouts() {
        let single_unnamed = r#"{"Ok":{"Workspaces":[
            {"id":10,"idx":1,"name":null,"output":"DP-1"},
            {"id":11,"idx":2,"name":null,"output":"DP-1"}
        ]}}"#;
        let single = parse_niri_workspace_refs(single_unnamed).unwrap();
        assert_eq!(single.get(&1), Some(&NiriWsRef::Index(1)));
        assert_eq!(single.get(&2), Some(&NiriWsRef::Index(2)));

        let dual_named = r#"{"Ok":{"Workspaces":[
            {"id":1,"idx":1,"name":"1","output":"DP-1"},
            {"id":2,"idx":1,"name":"6","output":"DP-2"},
            {"id":11,"idx":2,"name":null,"output":"DP-2"}
        ]}}"#;
        let named = parse_niri_workspace_refs(dual_named).unwrap();
        assert_eq!(named.get(&1), Some(&NiriWsRef::Name("1".into())));
        assert_eq!(named.get(&6), Some(&NiriWsRef::Name("6".into())));
        assert_eq!(named.get(&2), Some(&NiriWsRef::Id(11)));

        let dual_unnamed = r#"{"Ok":{"Workspaces":[
            {"id":101,"idx":1,"name":null,"output":"DP-1"},
            {"id":102,"idx":2,"name":null,"output":"DP-1"},
            {"id":201,"idx":1,"name":null,"output":"DP-2"},
            {"id":202,"idx":2,"name":null,"output":"DP-2"}
        ]}}"#;
        let unnamed = parse_niri_workspace_refs(dual_unnamed).unwrap();
        assert_eq!(unnamed.get(&1), Some(&NiriWsRef::Id(101)));
        assert_eq!(unnamed.get(&2), Some(&NiriWsRef::Id(102)));
        assert_eq!(unnamed.get(&3), Some(&NiriWsRef::Id(201)));
        assert_eq!(unnamed.get(&4), Some(&NiriWsRef::Id(202)));

        let shifted = r#"{"Ok":{"Workspaces":[
            {"id":50,"idx":1,"name":"code","output":"DP-1"},
            {"id":51,"idx":1,"name":"2","output":"DP-1"}
        ]}}"#;
        let shifted_refs = parse_niri_workspace_refs(shifted).unwrap();
        assert_eq!(shifted_refs.get(&2), Some(&NiriWsRef::Name("2".into())));
        assert_eq!(shifted_refs.get(&1), Some(&NiriWsRef::Index(1)));

        let dynamic_offset = r#"{"Ok":{"Workspaces":[
            {"id":70,"idx":1,"name":"1","output":"DP-1"},
            {"id":71,"idx":1,"name":null,"output":"DP-1"}
        ]}}"#;
        let dynamic_refs = parse_niri_workspace_refs(dynamic_offset).unwrap();
        assert_eq!(dynamic_refs.get(&1), Some(&NiriWsRef::Name("1".into())));
        assert_eq!(dynamic_refs.get(&2), Some(&NiriWsRef::Id(71)));

        assert!(parse_niri_workspace_refs(r#"{"Err":"boom"}"#).is_none());
        assert!(parse_niri_workspace_refs("not json").is_none());
    }

    #[test]
    fn niri_focus_direct_distinguishes_ok_rejected_and_eof() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        fn run_mock(
            ws_id: i64,
            cached_ref: Option<&NiriWsRef>,
            reply: Option<&'static [u8]>,
        ) -> (FocusResult, String) {
            let dir = std::env::temp_dir().join(format!(
                "gantry-niri-focus-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let sock = dir.join("niri.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let srv = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req = String::new();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let _ = reader.read_line(&mut req);
                if let Some(bytes) = reply {
                    let _ = conn.write_all(bytes);
                }
                req
            });
            let res = niri_focus_direct_with_ref(&sock, ws_id, cached_ref);
            let got_req = srv.join().unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            (res, got_req)
        }

        let ws_ref = NiriWsRef::Id(201);
        let expected = niri_focus_request(3, Some(&ws_ref)).unwrap();
        let (ok_res, ok_req) = run_mock(3, Some(&ws_ref), Some(b"{\"Ok\":\"Handled\"}\n"));
        assert!(matches!(ok_res, FocusResult::Ok));
        assert_eq!(ok_req, expected);

        let (rej_res, rej_req) =
            run_mock(3, Some(&ws_ref), Some(b"{\"Err\":\"no such workspace\"}\n"));
        assert!(matches!(rej_res, FocusResult::Rejected));
        assert_eq!(rej_req, expected);

        let (bad_res, _) = run_mock(3, Some(&ws_ref), Some(b"not-json\n"));
        assert!(matches!(bad_res, FocusResult::Rejected));

        let (eof_res, eof_req) = run_mock(3, Some(&ws_ref), None);
        assert!(matches!(eof_res, FocusResult::SentNoAck));
        assert_eq!(eof_req, expected);
    }

    #[test]
    fn niri_event_relevant_ignores_roadbed_pointer_press_and_keeps_workspace_events() {
        assert!(!niri_event_relevant(
            r#"{"RoadbedPointerPress":{"x":10.0,"y":20.0,"button":272}}"#
        ));
        assert!(!niri_event_relevant(r#"{"TouchpadToggled":{"on":true}}"#));
        assert!(!niri_event_relevant(r#"{"CastsChanged":{"casts":[]}}"#));
        assert!(!niri_event_relevant(
            r#"{"CastStartedOrChanged":{"cast":{}}}"#
        ));
        assert!(!niri_event_relevant(r#"{"CastStopped":{"stream_id":1}}"#));
        assert!(niri_event_relevant(
            r#"{"WorkspaceActivated":{"id":1,"focused":true}}"#
        ));
        assert!(niri_event_relevant(
            r#"{"WindowLayoutsChanged":{"changes":[]}}"#
        ));
    }
}
