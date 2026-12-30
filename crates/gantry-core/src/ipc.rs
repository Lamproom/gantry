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

/// Day 2 daemon push bus socket (`$XDG_RUNTIME_DIR/gantry/lamps.sock`).
pub fn lamps_socket_path() -> Option<PathBuf> {
    runtime_dir().map(|d| d.join("lamps.sock"))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Ping,
    Status,
    Reload,
    SetTheme { name: String },
    SetWorkspaceStyle { style: String },
    SetLampStyle { style: String },
    ToggleEdit,
    ToggleVisible,
    LampPush { id: String, frame: Box<LampFrame> },
    DemoPulse { id: Option<String> },
    SubscribeLamps,
}

/// Formats one NDJSON line emitted to `SubscribeLamps` consumers.
pub fn format_lamp_update_line(id: &str, frame: &LampFrame) -> serde_json::Result<String> {
    #[derive(Serialize)]
    struct LampUpdate<'a> {
        id: &'a str,
        frame: &'a LampFrame,
    }
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, &LampUpdate { id, frame })?;
    buf.push(b'\n');
    // SAFETY: serde_json::to_writer emits valid UTF-8 and '\n' is ASCII.
    Ok(unsafe { String::from_utf8_unchecked(buf) })
}

/// Parses one JSON line sent over `lamps.sock`.
/// Accepts either `{"id":"roundhouse","frame":{...}}` or flat
/// `{"id":"roundhouse","text":"...","class":"..."}`.
pub fn parse_push_line(line: &str) -> Option<(String, LampFrame)> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        id: Option<String>,
        /// Outer `None`: no `frame` key, so the message is flat.
        #[serde(default, deserialize_with = "present")]
        frame: Option<Option<LampFrame>>,
    }
    fn present<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Option<LampFrame>>, D::Error> {
        Option::deserialize(d).map(Some)
    }

    let msg: Envelope = serde_json::from_str(line.trim()).ok()?;
    let id = msg.id?;
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let frame = match msg.frame {
        Some(wrapped) => wrapped?,
        // `LampFrame` skips keys it does not know, `id` included.
        None => LampFrame::parse_line(line)?,
    };
    Some((id.to_owned(), frame))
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

        let demo_all = Command::DemoPulse { id: None };
        let da = serde_json::to_string(&demo_all).unwrap();
        assert_eq!(serde_json::from_str::<Command>(&da).unwrap(), demo_all);

        let demo_one = Command::DemoPulse {
            id: Some("switchyard".into()),
        };
        let d1 = serde_json::to_string(&demo_one).unwrap();
        assert_eq!(serde_json::from_str::<Command>(&d1).unwrap(), demo_one);

        let sub = Command::SubscribeLamps;
        let ss = serde_json::to_string(&sub).unwrap();
        assert_eq!(ss, r#"{"cmd":"subscribe_lamps"}"#);
        assert_eq!(serde_json::from_str::<Command>(&ss).unwrap(), sub);
    }

    #[test]
    fn formats_subscribe_lamps_ndjson_line() {
        let frame = LampFrame {
            text: "ok".into(),
            ..Default::default()
        };
        let line = format_lamp_update_line("roundhouse", &frame).unwrap();
        assert!(line.ends_with('\n'));
        let parsed: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["id"], "roundhouse");
        assert_eq!(parsed["frame"]["text"], "ok");
    }

    #[test]
    fn parses_wrapped_and_flat_lamps_sock_push_messages() {
        let (id1, f1) = parse_push_line(
            r#"{"id":"roundhouse","frame":{"text":"ok","class":"calm","rings":[0.2,0.4,0.6]}}"#,
        )
        .unwrap();
        assert_eq!(id1, "roundhouse");
        assert_eq!(f1.rings.len(), 3);

        // Reversed field order (frame before id)
        let (id_rev, f_rev) =
            parse_push_line(r#"{"frame":{"text":"rev","vol":0.75},"id":" points "}"#).unwrap();
        assert_eq!(id_rev, "points");
        assert_eq!(f_rev.text, "rev");
        assert_eq!(f_rev.vol, Some(0.75));

        // Flat message whose tooltip literally contains "\"frame\""
        let (id2, f2) = parse_push_line(
            r#"{"id":"tablet","text":"up","tooltip":"say \"frame\"","class":"held"}"#,
        )
        .unwrap();
        assert_eq!(id2, "tablet");
        assert_eq!(f2.text, "up");
        assert_eq!(f2.tooltip, r#"say "frame""#);
        assert!(f2.has_class("held"));

        // Fields a hand-kept list used to drop from flat pushes.
        let (_, f3) = parse_push_line(
            r#"{"id":"points","text":"x","muted_workspaces":["10"],"lights_on":false}"#,
        )
        .unwrap();
        assert_eq!(f3.muted_workspaces, vec!["10".to_owned()]);
        assert_eq!(f3.lights_on, Some(false));

        assert!(parse_push_line(r#"{"text":"missing id"}"#).is_none());
        assert!(parse_push_line(r#"{"id":"x","frame":null}"#).is_none());
        assert!(parse_push_line(r#"{"id":"   ","text":"empty"}"#).is_none());
    }
}
