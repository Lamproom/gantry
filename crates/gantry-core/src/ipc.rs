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
/// `{"id":"roundhouse","text":"...","class":"..."}` in a single pass with no
/// intermediate `serde_json::Value` DOM allocation.
pub fn parse_push_line(line: &str) -> Option<(String, LampFrame)> {
    use serde::de::{self, IgnoredAny, MapAccess, Visitor};
    use std::fmt;

    enum Field {
        Id,
        Frame,
        Text,
        Alt,
        Tooltip,
        Class,
        Percentage,
        Progress,
        Ring,
        Rings,
        Psi,
        Aspect,
        Steps,
        Places,
        Grants,
        Asking,
        Levels,
        Marks,
        Elapsed,
        MarksCount,
        Actions,
        Tanks,
        Locked,
        Vol,
        Bat,
        Kelvin,
        Strip,
        Ignore,
    }

    impl<'de> Deserialize<'de> for Field {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct FieldVisitor;
            impl Visitor<'_> for FieldVisitor {
                type Value = Field;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a push message field name")
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<Field, E> {
                    Ok(match v {
                        "id" => Field::Id,
                        "frame" => Field::Frame,
                        "text" => Field::Text,
                        "alt" => Field::Alt,
                        "tooltip" => Field::Tooltip,
                        "class" => Field::Class,
                        "percentage" => Field::Percentage,
                        "progress" => Field::Progress,
                        "ring" => Field::Ring,
                        "rings" => Field::Rings,
                        "psi" => Field::Psi,
                        "aspect" => Field::Aspect,
                        "steps" => Field::Steps,
                        "places" => Field::Places,
                        "grants" => Field::Grants,
                        "asking" => Field::Asking,
                        "levels" => Field::Levels,
                        "marks" => Field::Marks,
                        "elapsed" => Field::Elapsed,
                        "marks_count" => Field::MarksCount,
                        "actions" => Field::Actions,
                        "tanks" => Field::Tanks,
                        "locked" => Field::Locked,
                        "vol" => Field::Vol,
                        "bat" => Field::Bat,
                        "kelvin" => Field::Kelvin,
                        "strip" => Field::Strip,
                        _ => Field::Ignore,
                    })
                }
            }
            d.deserialize_identifier(FieldVisitor)
        }
    }

    struct PushMsg(Option<(String, LampFrame)>);

    impl<'de> Deserialize<'de> for PushMsg {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct PushVisitor;
            impl<'de> Visitor<'de> for PushVisitor {
                type Value = PushMsg;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON object push message")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PushMsg, A::Error> {
                    let mut id: Option<String> = None;
                    let mut saw_frame = false;
                    let mut wrapped: Option<LampFrame> = None;
                    let mut flat = LampFrame::default();
                    while let Some(key) = map.next_key::<Field>()? {
                        match key {
                            Field::Id => id = map.next_value()?,
                            Field::Frame => {
                                saw_frame = true;
                                wrapped = map.next_value()?;
                            }
                            Field::Text => flat.text = map.next_value()?,
                            Field::Alt => flat.alt = map.next_value()?,
                            Field::Tooltip => flat.tooltip = map.next_value()?,
                            Field::Class => flat.class = map.next_value()?,
                            Field::Percentage => flat.percentage = map.next_value()?,
                            Field::Progress => flat.progress = map.next_value()?,
                            Field::Ring => flat.ring = map.next_value()?,
                            Field::Rings => flat.rings = map.next_value()?,
                            Field::Psi => flat.psi = map.next_value()?,
                            Field::Aspect => flat.aspect = map.next_value()?,
                            Field::Steps => flat.steps = map.next_value()?,
                            Field::Places => flat.places = map.next_value()?,
                            Field::Grants => flat.grants = map.next_value()?,
                            Field::Asking => flat.asking = map.next_value()?,
                            Field::Levels => flat.levels = map.next_value()?,
                            Field::Marks => flat.marks = map.next_value()?,
                            Field::Elapsed => flat.elapsed = map.next_value()?,
                            Field::MarksCount => flat.marks_count = map.next_value()?,
                            Field::Actions => flat.actions = map.next_value()?,
                            Field::Tanks => flat.tanks = map.next_value()?,
                            Field::Locked => flat.locked = map.next_value()?,
                            Field::Vol => flat.vol = map.next_value()?,
                            Field::Bat => flat.bat = map.next_value()?,
                            Field::Kelvin => flat.kelvin = map.next_value()?,
                            Field::Strip => flat.strip = map.next_value()?,
                            Field::Ignore => {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }
                    let Some(raw_id) = id else {
                        return Ok(PushMsg(None));
                    };
                    let trimmed_id = raw_id.trim();
                    if trimmed_id.is_empty() {
                        return Ok(PushMsg(None));
                    }
                    let clean_id = if trimmed_id.len() == raw_id.len() {
                        raw_id
                    } else {
                        trimmed_id.to_owned()
                    };
                    let frame = if saw_frame {
                        match wrapped {
                            Some(f) => f,
                            None => return Ok(PushMsg(None)),
                        }
                    } else {
                        flat
                    };
                    Ok(PushMsg(Some((clean_id, frame))))
                }
            }
            d.deserialize_map(PushVisitor)
        }
    }

    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<PushMsg>(trimmed).ok()?.0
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

        assert!(parse_push_line(r#"{"text":"missing id"}"#).is_none());
        assert!(parse_push_line(r#"{"id":"x","frame":null}"#).is_none());
        assert!(parse_push_line(r#"{"id":"   ","text":"empty"}"#).is_none());
    }
}
