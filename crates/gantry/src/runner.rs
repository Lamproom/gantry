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
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct LampEvent {
    pub id: String,
    pub frame: LampFrame,
    pub latency_us: u64,
}

#[derive(Debug, Default, Clone)]
struct LampStats {
    pid: Option<u32>,
    rss_kib: u64,
    restarts: u32,
    last_latency_us: u64,
    last_frame: Option<LampFrame>,
}

struct ManagedLamp {
    exec: String,
    quiet_classes: Vec<String>,
    stop: Arc<AtomicBool>,
    pid: Arc<Mutex<Option<u32>>>,
    stats: Arc<Mutex<LampStats>>,
    thread: Option<JoinHandle<()>>,
}

impl ManagedLamp {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(pid) = *self.pid.lock().unwrap_or_else(|e| e.into_inner()) {
            send_signal(pid, libc::SIGTERM);
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

pub type EventCallback = Arc<dyn Fn(LampEvent) + Send + Sync + 'static>;

pub struct Supervisor {
    lamps: HashMap<String, ManagedLamp>,
    restart_interval: Duration,
    on_event: EventCallback,
}

impl Supervisor {
    pub fn new(restart_interval_secs: u64, on_event: EventCallback) -> Self {
        Self {
            lamps: HashMap::new(),
            restart_interval: Duration::from_secs(restart_interval_secs.max(1)),
            on_event,
        }
    }

    /// Reconciles running lamps against `desired`. Lamps whose `exec` string is
    /// unchanged keep running untouched (0 ms downtime).
    pub fn reconcile(&mut self, desired: &BTreeMap<String, LampConfig>) {
        // Stop removed or changed lamps.
        let to_remove: Vec<String> = self
            .lamps
            .iter()
            .filter(|(id, managed)| {
                desired
                    .get(*id)
                    .is_none_or(|cfg| cfg.exec.trim().is_empty() || cfg.exec.trim() != managed.exec)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in to_remove {
            if let Some(mut m) = self.lamps.remove(&id) {
                m.shutdown();
            }
        }

        // Update quiet classes on kept lamps and start new ones.
        for (id, cfg) in desired {
            let exec = cfg.exec.trim();
            if exec.is_empty() {
                continue;
            }
            if let Some(existing) = self.lamps.get_mut(id) {
                existing.quiet_classes = cfg.quiet_classes.clone();
                continue;
            }
            let managed = spawn_lamp(
                id.clone(),
                exec.to_owned(),
                cfg.quiet_classes.clone(),
                self.restart_interval,
                Arc::clone(&self.on_event),
            );
            self.lamps.insert(id.clone(), managed);
        }
    }

    /// Returns the live OS PID for `id`, if running.
    pub fn pid_of(&self, id: &str) -> Option<u32> {
        let m = self.lamps.get(id)?;
        *m.pid.lock().unwrap_or_else(|e| e.into_inner())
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
        let ids: Vec<String> = self.lamps.keys().cloned().collect();
        for id in ids {
            if let Some(mut m) = self.lamps.remove(&id) {
                m.shutdown();
            }
        }
    }
}

fn build_summary(id: &str, m: &ManagedLamp) -> LampSummary {
    let mut st = m.stats.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(pid) = st.pid {
        st.rss_kib = read_rss_kib(pid);
    }
    let (quiet, text) = match &st.last_frame {
        Some(f) => (f.is_quiet(&m.quiet_classes), f.text.clone()),
        None => (false, String::new()),
    };
    LampSummary {
        id: id.to_owned(),
        pid: st.pid,
        rss_kib: st.rss_kib,
        restarts: st.restarts,
        last_latency_us: st.last_latency_us,
        quiet,
        text,
    }
}

fn spawn_lamp(
    id: String,
    exec: String,
    quiet_classes: Vec<String>,
    restart_interval: Duration,
    on_event: EventCallback,
) -> ManagedLamp {
    let stop = Arc::new(AtomicBool::new(false));
    let pid_slot = Arc::new(Mutex::new(None));
    let stats = Arc::new(Mutex::new(LampStats::default()));

    let t_id = id;
    let t_exec = exec.clone();
    let t_stop = Arc::clone(&stop);
    let t_pid = Arc::clone(&pid_slot);
    let t_stats = Arc::clone(&stats);

    let thread = thread::spawn(move || {
        let mut first = true;
        while !t_stop.load(Ordering::SeqCst) {
            if !first {
                let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                st.restarts = st.restarts.saturating_add(1);
                drop(st);
                if sleep_interruptible(restart_interval, &t_stop) {
                    break;
                }
            }
            first = false;

            let shell_cmd = shell_exec_cmd(&t_exec);
            let mut cmd = Command::new("sh");
            cmd.args(["-c", &shell_cmd])
                .stdin(Stdio::null())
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
                Err(_) => continue,
            };

            let child_pid = child.id();
            *t_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child_pid);
            {
                let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                st.pid = Some(child_pid);
            }

            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    if t_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(line) = line else { break };
                    let start = Instant::now();
                    if let Some(frame) = LampFrame::parse_line(&line) {
                        let latency_us = start.elapsed().as_micros() as u64;
                        let changed = {
                            let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                            st.last_latency_us = latency_us;
                            if st.last_frame.as_ref() == Some(&frame) {
                                false
                            } else {
                                st.last_frame = Some(frame.clone());
                                true
                            }
                        };
                        if changed {
                            on_event(LampEvent {
                                id: t_id.clone(),
                                frame,
                                latency_us,
                            });
                        }
                    }
                }
            }

            if t_stop.load(Ordering::SeqCst) {
                send_signal(child_pid, libc::SIGKILL);
                let _ = child.kill();
            }
            let _ = child.wait();
            *t_pid.lock().unwrap_or_else(|e| e.into_inner()) = None;
            {
                let mut st = t_stats.lock().unwrap_or_else(|e| e.into_inner());
                st.pid = None;
            }
        }
    });

    ManagedLamp {
        exec,
        quiet_classes,
        stop,
        pid: pid_slot,
        stats,
        thread: Some(thread),
    }
}

/// Uses `exec` directly for simple commands so the tracked PID is the real lamp
/// binary (no lingering `sh` wrapper). Keeps shell pipelines/operators intact.
fn shell_exec_cmd(cmd: &str) -> String {
    let trimmed = cmd.trim();
    if trimmed.starts_with("exec ")
        || trimmed.contains('|')
        || trimmed.contains(';')
        || trimmed.contains("&&")
        || trimmed.contains("||")
    {
        trimmed.to_owned()
    } else {
        format!("exec {trimmed}")
    }
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) -> bool {
    let step = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    while waited < dur {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let chunk = (dur - waited).min(step);
        thread::sleep(chunk);
        waited += chunk;
    }
    stop.load(Ordering::SeqCst)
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
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    pages * (page_size / 1024)
}

/// Spawns a click/scroll action detached, handing Gantry's exact widget rect to
/// `bar-anchor` both via environment variables and `bar-click.json`.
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
    let mut proc_cmd = Command::new("sh");
    proc_cmd
        .args(["-c", trimmed])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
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
        assert_eq!(ev.id, "demo");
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
        assert_eq!(ev2.id, "second");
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
}
