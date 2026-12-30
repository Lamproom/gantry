//! Single-exec process supervisor for Gantry lamps.
//!
//! Spawns exactly one child process per configured lamp across all monitors,
//! tracks PID/RSS/latency/restarts, executes click actions with exact
//! `bar-anchor` handoff, and diffs configuration on hot reload so unchanged
//! lamps stay alive with 0 ms downtime.

use anyhow::{Context, Result};
use gantry_core::config::LampConfig;
use gantry_core::ipc::LampSummary;
use gantry_core::protocol::LampFrame;
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_LAMP_LINE_BYTES: usize = 64 * 1024;
/// A lamp that ran this long was working: its next exit is news again.
const LAMP_SETTLED: Duration = Duration::from_secs(60);
/// How long a lamp may take to exit after closing its stdout.
const EOF_GRACE: Duration = Duration::from_secs(2);
static STRIP_GSK_RENDERER: AtomicBool = AtomicBool::new(false);

/// Marks that `gantry-bar` itself defaulted `GSK_RENDERER`, so spawned children
/// (lamps, click actions, tray launches) do not inherit software rendering.
pub fn set_strip_gsk_renderer(strip: bool) {
    STRIP_GSK_RENDERER.store(strip, Ordering::Relaxed);
}

/// Returns true if `gantry-bar` set `GSK_RENDERER` itself and children should strip it.
pub fn strip_gsk_renderer_enabled() -> bool {
    STRIP_GSK_RENDERER.load(Ordering::Relaxed)
}

#[derive(Debug)]
struct ChildHandle {
    pid: u32,
    #[cfg(target_os = "linux")]
    pidfd: i32,
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.pidfd >= 0 {
            // SAFETY: pidfd is owned exclusively by this ChildHandle and closed once.
            unsafe {
                libc::close(self.pidfd);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn open_pidfd(pid: u32) -> i32 {
    // SAFETY: SYS_pidfd_open takes a positive pid and flags=0, returning an fd or -1.
    unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_int, 0 as libc::c_uint) as i32 }
}

fn send_signal_handle(h: &ChildHandle, sig: i32) {
    #[cfg(target_os = "linux")]
    {
        if h.pidfd >= 0 {
            // SAFETY: h is guarded while child is unreaped; pidfd is valid and cannot target a reused PID.
            unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    h.pidfd as libc::c_int,
                    sig,
                    std::ptr::null::<libc::siginfo_t>(),
                    0 as libc::c_uint,
                );
                libc::kill(-(h.pid as i32), sig);
            }
            return;
        }
    }
    send_signal(h.pid, sig);
}

/// Reads at most `cap` bytes up to and including `\n` using `fill_buf`/`consume`
/// so oversized or non-UTF-8 lines never discard bytes from the following frame.
fn read_line_capped<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<usize> {
    buf.clear();
    let mut discarding = false;
    loop {
        let avail = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            if discarding {
                buf.clear();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "lamp output line exceeded cap",
                ));
            }
            return Ok(buf.len());
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if discarding || buf.len() + take > cap {
                reader.consume(take);
                buf.clear();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "lamp output line exceeded cap",
                ));
            }
            buf.extend_from_slice(&avail[..take]);
            reader.consume(take);
            return Ok(buf.len());
        }
        let len = avail.len();
        if !discarding {
            if buf.len() + len > cap {
                buf.clear();
                discarding = true;
            } else {
                buf.extend_from_slice(avail);
            }
        }
        reader.consume(len);
    }
}

#[cfg(target_os = "linux")]
fn wait_pidfd_unreaped(pidfd: i32) -> bool {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: pidfd is kept open and child is unreaped while we wait with WNOWAIT.
        let rc = unsafe {
            libc::waitid(
                libc::P_PIDFD,
                pidfd as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            return true;
        }
        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return false;
    }
}

#[cfg(target_os = "linux")]
fn pidfd_exits_within(pidfd: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        let mut fds = libc::pollfd {
            fd: pidfd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd, and the caller keeps pidfd open for the call.
        let rc = unsafe { libc::poll(&mut fds, 1, rem.as_millis() as libc::c_int) };
        if rc < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return rc > 0;
    }
}

#[derive(Debug, Clone)]
pub struct LampEvent {
    pub id: Arc<str>,
    pub frame: Arc<LampFrame>,
    pub latency_us: u64,
}

#[derive(Debug, Default)]
struct LampStats {
    pid: Option<u32>,
    restarts: u32,
    last_latency_us: u64,
    last_frame: Option<Arc<LampFrame>>,
}

struct ManagedLamp {
    exec: String,
    quiet_classes: Vec<String>,
    stop_flag: Arc<AtomicBool>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    child_handle: Arc<Mutex<Option<ChildHandle>>>,
    stats: Arc<Mutex<LampStats>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl ManagedLamp {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        {
            let mut stopped = self.stop.0.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            self.stop.1.notify_all();
        }
        let guard = self.child_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = guard.as_ref() {
            send_signal_handle(h, libc::SIGTERM);
        }
    }

    fn wait_done(&self, deadline: Instant) -> bool {
        let rem = deadline.saturating_duration_since(Instant::now());
        let guard = self.done.0.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .done
            .1
            .wait_timeout_while(guard, rem, |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    fn kill(&self) {
        let guard = self.child_handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = guard.as_ref() {
            send_signal_handle(h, libc::SIGKILL);
        }
    }
}

/// Stops lamps within about a second in total, however many of them refuse to die:
/// a reload runs this on the bar's own thread.
fn shutdown_batch(departing: Vec<ManagedLamp>) {
    for m in &departing {
        m.signal_stop();
    }
    let deadline = Instant::now() + Duration::from_millis(200);
    for m in &departing {
        if !m.wait_done(deadline) {
            m.kill();
        }
    }
    let deadline = Instant::now() + Duration::from_millis(800);
    for mut m in departing {
        // Detach the reader if a setsid descendant kept stdout open.
        if m.wait_done(deadline)
            && let Some(h) = m.thread.take()
        {
            let _ = h.join();
        }
    }
}

pub type EventCallback = Arc<dyn Fn(LampEvent) + Send + Sync + 'static>;

pub struct Supervisor {
    lamps: HashMap<String, ManagedLamp>,
    restart_interval: Arc<AtomicU64>,
    on_event: EventCallback,
}

impl Supervisor {
    pub fn new(restart_interval_secs: u64, on_event: EventCallback) -> Self {
        Self {
            lamps: HashMap::new(),
            restart_interval: Arc::new(AtomicU64::new(restart_interval_secs.max(1))),
            on_event,
        }
    }

    /// Applies a reloaded `restart_interval_secs` to running lamps from their next restart.
    pub fn set_restart_interval(&self, secs: u64) {
        self.restart_interval.store(secs.max(1), Ordering::Relaxed);
    }

    /// Reconciles running lamps against `desired`. Lamps whose `exec` string is
    /// unchanged keep running untouched (0 ms downtime).
    pub fn reconcile<C: Borrow<LampConfig>>(&mut self, desired: &BTreeMap<String, C>) {
        let to_remove: Vec<String> = self
            .lamps
            .iter()
            .filter(|(id, managed)| {
                desired.get(*id).is_none_or(|cfg| {
                    let c = cfg.borrow();
                    c.exec.trim().is_empty() || c.exec.trim() != managed.exec
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut departing = Vec::with_capacity(to_remove.len());
        for id in to_remove {
            if let Some(m) = self.lamps.remove(&id) {
                departing.push(m);
            }
        }
        shutdown_batch(departing);

        // Update quiet classes on kept lamps and start new ones.
        for (id, cfg) in desired {
            let c = cfg.borrow();
            let exec = c.exec.trim();
            if exec.is_empty() {
                continue;
            }
            if let Some(existing) = self.lamps.get_mut(id) {
                existing.quiet_classes = c.quiet_classes.clone();
                continue;
            }
            let managed = spawn_lamp(
                Arc::from(id.as_str()),
                exec.to_owned(),
                c.quiet_classes.clone(),
                Arc::clone(&self.restart_interval),
                Arc::clone(&self.on_event),
            );
            self.lamps.insert(id.clone(), managed);
        }
    }

    /// Returns the live OS PID for `id`, if running.
    pub fn pid_of(&self, id: &str) -> Option<u32> {
        let m = self.lamps.get(id)?;
        m.child_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|h| h.pid)
    }

    /// Returns summaries for all supervised lamps including live RSS from `/proc`.
    pub fn summaries(&self) -> Vec<LampSummary> {
        let mut out: Vec<LampSummary> = self
            .lamps
            .iter()
            .map(|(id, m)| build_summary(id, m))
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Returns a summary for a single supervised lamp, reading `/proc` only for that PID.
    pub fn summary_of(&self, id: &str) -> Option<LampSummary> {
        let m = self.lamps.get(id)?;
        Some(build_summary(id, m))
    }

    pub fn active_count(&self) -> usize {
        self.lamps.len()
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let departing: Vec<ManagedLamp> = self.lamps.drain().map(|(_, m)| m).collect();
        shutdown_batch(departing);
    }
}

fn build_summary(id: &str, m: &ManagedLamp) -> LampSummary {
    let (pid, restarts, last_latency_us, frame) = {
        let st = m.stats.lock().unwrap_or_else(|e| e.into_inner());
        (
            st.pid,
            st.restarts,
            st.last_latency_us,
            st.last_frame.clone(),
        )
    };
    let rss_kib = pid.map_or(0, read_rss_kib);
    let (quiet, text) = match frame {
        Some(f) => (f.is_quiet(&m.quiet_classes), f.text.clone()),
        None => (false, String::new()),
    };
    LampSummary {
        id: id.to_owned(),
        pid,
        rss_kib,
        restarts,
        last_latency_us,
        quiet,
        text,
    }
}

fn spawn_lamp(
    id: Arc<str>,
    exec: String,
    quiet_classes: Vec<String>,
    restart_interval: Arc<AtomicU64>,
    on_event: EventCallback,
) -> ManagedLamp {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let child_handle = Arc::new(Mutex::new(None));
    let stats = Arc::new(Mutex::new(LampStats::default()));
    let done = Arc::new((Mutex::new(false), Condvar::new()));

    let t_id = id;
    let t_exec = exec.clone();
    let t_stop_flag = Arc::clone(&stop_flag);
    let t_stop = Arc::clone(&stop);
    let t_handle = Arc::clone(&child_handle);
    let t_stats = Arc::clone(&stats);
    let t_done = Arc::clone(&done);

    let thread = thread::spawn(move || {
        let mut first = true;
        // One line per run of failures: a lamp that is missing restarts every few seconds.
        let mut reported = false;
        let mut line_buf = Vec::with_capacity(512);
        let mut last_raw = String::new();
        while !t_stop_flag.load(Ordering::Acquire) {
            if !first {
                {
                    let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                    st.restarts = st.restarts.saturating_add(1);
                }
                let secs = restart_interval.load(Ordering::Relaxed);
                if wait_interruptible(Duration::from_secs(secs), &t_stop) {
                    break;
                }
            }
            first = false;
            // Reset dedup on restart so a lamp re-emitting its initial state after
            // an external override restores the bar.
            last_raw.clear();
            t_stats.lock().unwrap_or_else(|e| e.into_inner()).last_frame = None;

            let mut cmd = build_exec_command(&t_exec, true);
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                // Put each lamp in its own process group so shutdown reaps shell descendants too.
                cmd.process_group(0);
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    if !std::mem::replace(&mut reported, true) {
                        eprintln!("gantry-bar: lamp {t_id} did not start: {e}");
                    }
                    continue;
                }
            };
            let started = Instant::now();

            let child_pid = child.id();
            let handle = ChildHandle {
                pid: child_pid,
                #[cfg(target_os = "linux")]
                pidfd: open_pidfd(child_pid),
            };
            {
                let mut hguard = t_handle.lock().unwrap_or_else(|e| e.into_inner());
                if t_stop_flag.load(Ordering::SeqCst) {
                    send_signal_handle(&handle, libc::SIGTERM);
                }
                *hguard = Some(handle);
            }
            {
                let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                st.pid = Some(child_pid);
            }

            if let Some(stdout) = child.stdout.take() {
                let mut reader = BufReader::new(stdout);
                loop {
                    if t_stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let n = match read_line_capped(&mut reader, &mut line_buf, MAX_LAMP_LINE_BYTES)
                    {
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
                        Err(_) => break,
                    };
                    if n == 0 || t_stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(line_str) = std::str::from_utf8(&line_buf) else {
                        continue;
                    };
                    let trimmed = line_str.trim();
                    if trimmed.is_empty() || trimmed == last_raw {
                        if line_buf.capacity() > MAX_LAMP_LINE_BYTES {
                            line_buf.shrink_to(512);
                        }
                        continue;
                    }
                    let start = Instant::now();
                    if let Some(frame) = LampFrame::parse_line(trimmed) {
                        let latency_us = start.elapsed().as_micros() as u64;
                        last_raw.clear();
                        last_raw.push_str(trimmed);
                        let frame_arc = Arc::new(frame);
                        let changed = {
                            let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                            st.last_latency_us = latency_us;
                            if st.last_frame.as_deref() == Some(&*frame_arc) {
                                false
                            } else {
                                st.last_frame = Some(Arc::clone(&frame_arc));
                                true
                            }
                        };
                        if changed {
                            on_event(LampEvent {
                                id: Arc::clone(&t_id),
                                frame: frame_arc,
                                latency_us,
                            });
                        }
                    }
                    if line_buf.capacity() > MAX_LAMP_LINE_BYTES {
                        line_buf.shrink_to(512);
                    }
                }
            }

            // A lamp that closed its stdout can never show anything again: replace it
            // instead of keeping its last frame for good.
            #[cfg(target_os = "linux")]
            for sig in [libc::SIGTERM, libc::SIGKILL] {
                let pidfd = t_handle
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map_or(-1, |h| h.pidfd);
                if pidfd < 0
                    || t_stop_flag.load(Ordering::SeqCst)
                    || pidfd_exits_within(pidfd, EOF_GRACE)
                {
                    break;
                }
                if let Some(h) = t_handle.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    send_signal_handle(h, sig);
                }
            }

            // Keep ChildHandle populated until the child has exited (via waitid WNOWAIT
            // on pidfd) so signal_stop/shutdown_batch can kill a lamp that closed stdout
            // without exiting, while preventing PID/pgid reuse before child.wait().
            #[cfg(target_os = "linux")]
            let pidfd = {
                let hguard = t_handle.lock().unwrap_or_else(|e| e.into_inner());
                if t_stop_flag.load(Ordering::SeqCst)
                    && let Some(h) = hguard.as_ref()
                {
                    send_signal_handle(h, libc::SIGKILL);
                }
                hguard.as_ref().map_or(-1, |h| h.pidfd)
            };
            #[cfg(target_os = "linux")]
            let status = if pidfd >= 0 && wait_pidfd_unreaped(pidfd) {
                let old_handle = t_handle.lock().unwrap_or_else(|e| e.into_inner()).take();
                let status = child.wait();
                drop(old_handle);
                status
            } else {
                {
                    let hguard = t_handle.lock().unwrap_or_else(|e| e.into_inner());
                    if t_stop_flag.load(Ordering::SeqCst)
                        && let Some(h) = hguard.as_ref()
                    {
                        send_signal_handle(h, libc::SIGKILL);
                    }
                }
                let status = child.wait();
                let old_handle = t_handle.lock().unwrap_or_else(|e| e.into_inner()).take();
                drop(old_handle);
                status
            };
            #[cfg(not(target_os = "linux"))]
            let status = {
                {
                    let hguard = t_handle.lock().unwrap_or_else(|e| e.into_inner());
                    if t_stop_flag.load(Ordering::SeqCst)
                        && let Some(h) = hguard.as_ref()
                    {
                        send_signal_handle(h, libc::SIGKILL);
                    }
                }
                let status = child.wait();
                let old_handle = t_handle.lock().unwrap_or_else(|e| e.into_inner()).take();
                drop(old_handle);
                status
            };
            if started.elapsed() > LAMP_SETTLED {
                reported = false;
            }
            if !t_stop_flag.load(Ordering::SeqCst) && !std::mem::replace(&mut reported, true) {
                match status {
                    Ok(st) => eprintln!("gantry-bar: lamp {t_id} exited ({st}), restarting it"),
                    Err(e) => eprintln!("gantry-bar: lamp {t_id} was lost: {e}"),
                }
            }
            {
                let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                st.pid = None;
            }
        }
        let mut finished = t_done.0.lock().unwrap_or_else(|e| e.into_inner());
        *finished = true;
        t_done.1.notify_all();
    });

    ManagedLamp {
        exec,
        quiet_classes,
        stop_flag,
        stop,
        child_handle,
        stats,
        done,
        thread: Some(thread),
    }
}

fn is_shell_builtin_or_keyword(tok: &str) -> bool {
    matches!(
        tok,
        "cd" | "export"
            | "unset"
            | "eval"
            | "exec"
            | "source"
            | "."
            | "exit"
            | "return"
            | "shift"
            | "trap"
            | "read"
            | "wait"
            | "alias"
            | "unalias"
            | "ulimit"
            | "umask"
            | "set"
            | "type"
            | "command"
            | "builtin"
            | "if"
            | "for"
            | "while"
            | "case"
            | "until"
            | "time"
            | "coproc"
            | "select"
            | "function"
            | "hash"
            | "readonly"
            | "local"
            | "declare"
            | "typeset"
            | "shopt"
            | "getopts"
            | "times"
            | "enable"
            | "pushd"
            | "popd"
            | "dirs"
            | "break"
            | "continue"
            | ":"
            | "[["
            | "bg"
            | "fg"
            | "jobs"
    )
}

/// Parses a simple argv command without shell syntax so direct exec skips `/bin/sh` (`bash`).
fn parse_simple_argv(cmd: &str) -> Option<(&str, Vec<&str>)> {
    let mut trimmed = cmd.trim_matches([' ', '\t', '\r', '\n']);
    if let Some(rest) = trimmed.strip_prefix("exec ") {
        let after = rest.trim_start_matches([' ', '\t']);
        // `exec -a/-l/-c ...` uses shell builtin options, not a direct binary.
        if after.starts_with('-') {
            return None;
        }
        trimmed = after;
    }
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().any(|b| {
        matches!(
            b,
            b'|' | b'&'
                | b';'
                | b'<'
                | b'>'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b'!'
                | b'$'
                | b'`'
                | b'\\'
                | b'*'
                | b'?'
                | b'['
                | b']'
                | b'~'
                | b'\''
                | b'"'
                | b'#'
                | b'\n'
                | b'\r'
        )
    }) {
        return None;
    }
    let mut parts = trimmed.split([' ', '\t']).filter(|s| !s.is_empty());
    let prog = parts.next()?;
    if prog.contains('=') || is_shell_builtin_or_keyword(prog) {
        return None;
    }
    Some((prog, parts.collect()))
}

fn build_exec_command(raw: &str, prepend_exec: bool) -> Command {
    let mut cmd = if let Some((prog, args)) = parse_simple_argv(raw) {
        let mut c = Command::new(prog);
        c.args(args);
        c
    } else {
        let shell_cmd = if prepend_exec {
            shell_exec_cmd(raw)
        } else {
            raw.trim().to_owned()
        };
        let mut c = Command::new("sh");
        c.args(["-c", &shell_cmd]);
        c
    };
    if strip_gsk_renderer_enabled() {
        cmd.env_remove("GSK_RENDERER");
    }
    cmd
}

/// Uses `exec` directly for simple commands so the tracked PID is the real lamp
/// binary (no lingering `sh` wrapper). Keeps shell pipelines/operators intact.
fn shell_exec_cmd(cmd: &str) -> String {
    let trimmed = cmd.trim();
    if trimmed.starts_with('#') {
        return trimmed.to_owned();
    }
    let first_tok = trimmed.split_whitespace().next().unwrap_or("");
    if is_shell_builtin_or_keyword(first_tok)
        || first_tok.contains('=')
        || trimmed.contains(['(', ')', '{', '}', '!', '|', ';', '&', '\n', '\r'])
    {
        trimmed.to_owned()
    } else {
        format!("exec {trimmed}")
    }
}

fn wait_interruptible(dur: Duration, stop: &(Mutex<bool>, Condvar)) -> bool {
    let guard = stop.0.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = stop
        .1
        .wait_timeout_while(guard, dur, |stopped| !*stopped)
        .unwrap_or_else(|e| e.into_inner());
    *guard
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: i32) {
    let p = pid as i32;
    // SAFETY: libc::kill with a valid child process group / PID and standard POSIX signal.
    unsafe {
        libc::kill(-p, sig);
        libc::kill(p, sig);
    }
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, _sig: i32) {}

fn page_size_kib() -> u64 {
    static PAGE_KIB: OnceLock<u64> = OnceLock::new();
    *PAGE_KIB.get_or_init(|| {
        let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        ps / 1024
    })
}

/// Reads resident set size in KiB from `/proc/<pid>/statm`.
pub fn read_rss_kib(pid: u32) -> u64 {
    let Ok(raw) = std::fs::read_to_string(format!("/proc/{pid}/statm")) else {
        return 0;
    };
    let pages: u64 = raw
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages * page_size_kib()
}

/// Spawns a click/scroll action detached, handing Gantry's exact widget rect to
/// `bar-anchor` both via environment variables and `bar-click.json`.
/// Its stderr goes to Gantry's own (the journal), so a failing action says why.
/// Returns the spawned `Child` so callers can reap it without ignoring `SIGCHLD`.
pub fn run_action(
    cmd: &str,
    anchor: Option<&bar_anchor::Anchor>,
    bar_ns: &str,
) -> Result<Option<Child>> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut proc_cmd = build_exec_command(trimmed, false);
    proc_cmd.stdin(Stdio::null()).stdout(Stdio::null());
    if let Some(a) = anchor {
        let _ = bar_anchor::handoff::write_click(a, bar_ns);
        if let Ok(json) = serde_json::to_string(a) {
            proc_cmd.env(bar_anchor::handoff::ENV_ANCHOR, json);
        }
        proc_cmd.env(bar_anchor::handoff::ENV_BAR, bar_ns);
    }
    let child = proc_cmd
        .spawn()
        .with_context(|| format!("failed to launch action: {trimmed}"))?;
    Ok(Some(child))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn single_exec_streams_json_and_reconcile_keeps_unchanged_pid() {
        let (tx, rx) = mpsc::channel::<LampEvent>();
        let mut sup = Supervisor::new(
            1,
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
        );
        let mut cfg = BTreeMap::new();
        cfg.insert(
            "demo".into(),
            LampConfig {
                exec: r#"sh -c 'echo "{\"text\":\"hello\",\"class\":\"calm\"}"; sleep 30'"#.into(),
                ..Default::default()
            },
        );
        sup.reconcile(&cfg);

        let ev = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(ev.id.as_ref(), "demo");
        assert_eq!(ev.frame.text, "hello");
        assert!(ev.frame.has_class("calm"));

        let pid_before = sup.pid_of("demo").unwrap();
        // Add a second lamp; unchanged "demo" keeps the exact same PID (0 ms restart).
        cfg.insert(
            "second".into(),
            LampConfig {
                exec: r#"sh -c 'echo "{\"text\":\"two\",\"class\":\"ok\"}"; sleep 30'"#.into(),
                ..Default::default()
            },
        );
        sup.reconcile(&cfg);
        assert_eq!(sup.pid_of("demo"), Some(pid_before));
        let ev2 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(ev2.id.as_ref(), "second");
        assert_eq!(ev2.frame.text, "two");
        assert_eq!(sup.active_count(), 2);

        // Remove second lamp.
        cfg.remove("second");
        sup.reconcile(&cfg);
        assert_eq!(sup.active_count(), 1);
        assert_eq!(sup.pid_of("demo"), Some(pid_before));
        assert!(sup.pid_of("second").is_none());
    }

    #[test]
    fn shell_exec_avoids_wrapper_for_simple_commands() {
        assert_eq!(shell_exec_cmd("rh bar"), "exec rh bar");
        assert_eq!(shell_exec_cmd("a | b"), "a | b");
        assert_eq!(shell_exec_cmd("exec foo"), "exec foo");
        assert_eq!(shell_exec_cmd("foo & bar"), "foo & bar");
        assert_eq!(shell_exec_cmd("echo a\necho b"), "echo a\necho b");
        assert_eq!(shell_exec_cmd("(foo)"), "(foo)");
        assert_eq!(shell_exec_cmd("source ~/.env"), "source ~/.env");
        assert_eq!(shell_exec_cmd("! true"), "! true");
        assert_eq!(shell_exec_cmd("exec\tfoo"), "exec\tfoo");
        assert_eq!(shell_exec_cmd("type ls"), "type ls");
        assert_eq!(shell_exec_cmd(": noop"), ": noop");
        assert_eq!(shell_exec_cmd("[[ -f /tmp/x ]]"), "[[ -f /tmp/x ]]");
        assert_eq!(shell_exec_cmd("# comment"), "# comment");
        assert!(parse_simple_argv("exec -a myname foo bar").is_none());
        assert!(parse_simple_argv("echo {a,b}").is_none());
        assert!(parse_simple_argv("! true").is_none());
        assert!(parse_simple_argv("if true; then echo ok; fi").is_none());
        assert!(parse_simple_argv("readonly FOO=1").is_none());
        assert!(parse_simple_argv(": noop").is_none());
        assert!(parse_simple_argv("jobs").is_none());
        assert_eq!(
            parse_simple_argv("echo\u{00a0}hi"),
            Some(("echo\u{00a0}hi", vec![]))
        );
    }

    #[test]
    fn run_action_returns_reapable_child() {
        assert!(run_action("   ", None, "gantry").unwrap().is_none());
        let mut child = run_action("true", None, "gantry").unwrap().unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn supervisor_deduplicates_unchanged_frames() {
        let (tx, rx) = mpsc::channel::<LampEvent>();
        let mut sup = Supervisor::new(
            1,
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
        );
        let mut cfg = BTreeMap::new();
        cfg.insert(
            "dedup".into(),
            LampConfig {
                exec: r#"sh -c 'echo "{\"text\":\"same\",\"class\":\"ok\"}"; echo "{\"text\":\"same\",\"class\":\"ok\"}"; echo "{\"text\":\"next\",\"class\":\"ok\"}"; sleep 30'"#.into(),
                ..Default::default()
            },
        );
        sup.reconcile(&cfg);
        let ev1 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let ev2 = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(ev1.frame.text, "same");
        assert_eq!(ev2.frame.text, "next");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lamp_that_closes_stdout_is_replaced() {
        let (tx, rx) = mpsc::channel::<LampEvent>();
        let mut sup = Supervisor::new(
            1,
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
        );
        let mut cfg = BTreeMap::new();
        cfg.insert(
            "mute".into(),
            LampConfig {
                exec: r#"sh -c 'echo "{\"text\":\"$$\"}"; exec >&-; sleep 30'"#.into(),
                ..Default::default()
            },
        );
        sup.reconcile(&cfg);
        let first = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let second = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_ne!(first.frame.text, second.frame.text);
    }

    #[test]
    fn read_line_capped_preserves_following_frame_and_skips_bad_utf8() {
        let mut data = vec![b'x'; 20];
        data.push(b'\n');
        data.extend_from_slice(b"{\"text\":\"after_big\"}\n");
        data.extend_from_slice(&[0xff, 0xfe, b'\n']);
        data.extend_from_slice(b"{\"text\":\"after_utf8\"}\n");
        let mut reader = BufReader::new(std::io::Cursor::new(data));
        let mut buf = Vec::new();
        assert!(read_line_capped(&mut reader, &mut buf, 16).is_err());
        read_line_capped(&mut reader, &mut buf, 64).unwrap();
        assert_eq!(
            std::str::from_utf8(&buf).unwrap(),
            "{\"text\":\"after_big\"}\n"
        );
        read_line_capped(&mut reader, &mut buf, 64).unwrap();
        assert!(std::str::from_utf8(&buf).is_err());
        read_line_capped(&mut reader, &mut buf, 64).unwrap();
        assert_eq!(
            std::str::from_utf8(&buf).unwrap(),
            "{\"text\":\"after_utf8\"}\n"
        );
    }
}
