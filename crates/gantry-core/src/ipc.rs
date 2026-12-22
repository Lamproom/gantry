//! Runtime paths and JSON-lines control socket protocol for Gantry.

use crate::protocol::LampFrame;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Returns `$GANTRY_RUNTIME_DIR` or `$XDG_RUNTIME_DIR/gantry`.
pub fn runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("GANTRY_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|d| PathBuf::from(d).join("gantry"))
}

pub fn socket_path() -> Option<PathBuf> {
    runtime_dir().map(|d| d.join("gantry.sock"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Ping,
    Status,
    Reload,
    SetTheme { name: String },
    ToggleVisible,
    LampPush { id: String, frame: Box<LampFrame> },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LampSummary {
    pub id: String,
    pub pid: Option<u32>,
    pub rss_kib: u64,
    pub restarts: u32,
    pub last_latency_us: u64,
    pub quiet: bool,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatusSnapshot {
    pub version: String,
    pub pid: u32,
    pub theme: String,
    pub monitors: Vec<String>,
    pub visible: bool,
    pub total_lamp_procs: usize,
    pub total_lamp_rss_kib: u64,
    pub lamps: Vec<LampSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    Pong,
    Status(StatusSnapshot),
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_and_reply_round_trip() {
        let cmd = Command::SetTheme {
            name: "gruvbox".into(),
        };
        let s = serde_json::to_string(&cmd).unwrap();
        assert_eq!(serde_json::from_str::<Command>(&s).unwrap(), cmd);
        let rep = Reply::Pong;
        let rs = serde_json::to_string(&rep).unwrap();
        assert_eq!(serde_json::from_str::<Reply>(&rs).unwrap(), rep);
    }
}
