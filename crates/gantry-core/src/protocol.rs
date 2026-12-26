//! Waybar JSON lamp protocol parser plus optional Gantry micro-instrument fields.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Waybar accepts `class` as either a single space-separated string or a string array.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ClassField {
    One(String),
    Many(Vec<String>),
}

impl Default for ClassField {
    fn default() -> Self {
        Self::Many(vec![])
    }
}

impl ClassField {
    /// Iterates over whitespace-separated CSS class tokens without allocating.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        let (one, many): (Option<&str>, &[String]) = match self {
            Self::One(s) => (Some(s.as_str()), &[]),
            Self::Many(v) => (None, v.as_slice()),
        };
        one.into_iter()
            .flat_map(str::split_whitespace)
            .chain(many.iter().flat_map(|s| s.split_whitespace()))
    }

    /// Returns true if no non-whitespace CSS class tokens are present.
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    pub fn as_vec(&self) -> Vec<String> {
        self.iter().map(str::to_owned).collect()
    }
}

/// Optional fuel tank reading for Tender.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tank {
    pub label: String,
    pub fill: f64,
    #[serde(default)]
    pub status: Option<String>,
}

/// Optional inline action button exposed inside a lamp's recording capsule.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LampAction {
    pub id: String,
    pub icon: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<String>,
}

/// Optional micro day-strip ribbon for Timetable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DayStrip {
    pub now: f64,
    #[serde(default)]
    pub events: Vec<[f64; 2]>,
    #[serde(default)]
    pub next: Option<[f64; 2]>,
    #[serde(default)]
    pub focus: Option<[f64; 2]>,
}

/// One parsed JSON line emitted by `<app> bar`.
///
/// Every Waybar field works as-is; optional Gantry fields unlock native GSK
/// micro-instruments without breaking Waybar consumers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct LampFrame {
    pub text: String,
    pub alt: String,
    pub tooltip: String,
    pub class: ClassField,
    pub percentage: Option<f64>,

    // Optional Gantry micro-instrument extensions
    pub progress: Option<f64>,
    pub ring: Option<f64>,
    #[serde(default)]
    pub rings: Vec<f64>,
    #[serde(default)]
    pub psi: Vec<f64>,
    pub aspect: Option<String>,
    #[serde(default)]
    pub steps: Vec<f64>,
    #[serde(default)]
    pub places: Vec<String>,
    #[serde(default)]
    pub grants: Vec<f64>,
    #[serde(default)]
    pub asking: bool,
    #[serde(default)]
    pub levels: Vec<f64>,
    #[serde(default)]
    pub marks: Vec<f64>,
    pub elapsed: Option<u64>,
    pub marks_count: Option<u32>,
    #[serde(default)]
    pub actions: Vec<LampAction>,
    #[serde(default)]
    pub tanks: Vec<Tank>,
    #[serde(default)]
    pub locked: bool,
    pub vol: Option<f64>,
    pub bat: Option<f64>,
    pub kelvin: Option<u32>,
    pub strip: Option<DayStrip>,
}

impl LampFrame {
    /// Parses one JSON line emitted on stdout by a lamp command.
    pub fn parse_line(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        serde_json::from_str(trimmed).ok()
    }

    /// Returns flattened CSS classes from the frame.
    pub fn classes(&self) -> Vec<String> {
        self.class.as_vec()
    }

    /// Returns true if any class matches `name`.
    pub fn has_class(&self, name: &str) -> bool {
        self.class.iter().any(|c| c == name)
    }

    /// Exact parity with `dot-files/packages/waybar/.config/waybar/scripts/lamp.sh`:
    /// a lamp counts as quiet only when one of its classes is listed in
    /// `quiet_classes` AND its visible `text` has no alphanumeric characters
    /// (so e.g. Layover's 5-minute countdown promotes itself out of the drawer).
    pub fn is_quiet(&self, quiet_classes: &[String]) -> bool {
        if quiet_classes.is_empty() {
            return false;
        }
        let class_is_quiet = self
            .class
            .iter()
            .any(|c| quiet_classes.iter().any(|q| q == c));
        let has_alnum = self.text.chars().any(char::is_alphanumeric);
        class_is_quiet && !has_alnum
    }

    /// Formats `elapsed` seconds as `MM:SS` (under 1 hour) or `H:MM:SS`.
    pub fn format_elapsed(&self) -> Option<String> {
        let s = self.elapsed?;
        if s < 3600 {
            Some(format!("{:02}:{:02}", s / 60, s % 60))
        } else {
            Some(format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60))
        }
    }

    /// Returns true if the frame requests hiding the pill completely (empty text).
    pub fn is_hidden(&self) -> bool {
        self.text.is_empty() && self.tooltip.is_empty() && self.class.is_empty()
    }

    /// Splits Waybar's `\0icon\x1f<path>\n<text>` prefix emitted by `tannoy bar`
    /// (also accepting literal escaped `\0icon\1f...\n` forms).
    pub fn split_icon_and_text(&self) -> (Option<PathBuf>, String) {
        let raw = self.text.as_str();
        if let Some(rest) = raw
            .strip_prefix("\0icon\x1f")
            .and_then(|s| s.split_once('\n'))
        {
            return (
                (!rest.0.is_empty()).then(|| PathBuf::from(rest.0)),
                rest.1.to_owned(),
            );
        }
        if let Some(rest) = raw
            .strip_prefix("\\0icon\\1f")
            .and_then(|s| s.split_once("\\n"))
        {
            return (
                (!rest.0.is_empty()).then(|| PathBuf::from(rest.0)),
                rest.1.to_owned(),
            );
        }
        if let Some(rest) = raw
            .strip_prefix("\\0icon\\1f")
            .and_then(|s| s.split_once('\n'))
        {
            return (
                (!rest.0.is_empty()).then(|| PathBuf::from(rest.0)),
                rest.1.to_owned(),
            );
        }
        (None, raw.to_owned())
    }

    /// Strips Pango markup tags and decodes common XML entities for plain-text fallback.
    pub fn strip_pango(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut in_tag = false;
        for ch in input.chars() {
            match ch {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => out.push(ch),
                _ => {}
            }
        }
        out.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
    }

    /// Returns a clamped display label honoring `max_length` at a Unicode scalar boundary.
    pub fn display_text(&self, max_length: Option<usize>) -> String {
        let (_, body) = self.split_icon_and_text();
        let plain = Self::strip_pango(&body);
        match max_length {
            Some(max) if max > 1 && plain.chars().count() > max => {
                let mut out: String = plain.chars().take(max - 1).collect();
                out.push('…');
                out
            }
            _ => plain,
        }
    }

    /// Returns normalized progress (`0.0..=1.0`) from `progress`, `progress-NN` CSS class,
    /// or `percentage`.
    pub fn inferred_progress(&self) -> Option<f64> {
        if let Some(p) = self.progress {
            return Some(p.clamp(0.0, 1.0));
        }
        for cls in self.class.iter() {
            if let Some(n) = cls.strip_prefix("progress-")
                && let Ok(v) = n.parse::<f64>()
            {
                return Some((v / 100.0).clamp(0.0, 1.0));
            }
        }
        self.percentage.map(|p| (p / 100.0).clamp(0.0, 1.0))
    }

    /// Returns `[cpu, mem, gpu]` ratios (`0.0..=1.0`) for Roundhouse from `rings` or tooltip.
    pub fn inferred_roundhouse_rings(&self) -> Option<[f64; 3]> {
        if self.rings.len() >= 3 {
            return Some([
                self.rings[0].clamp(0.0, 1.0),
                self.rings[1].clamp(0.0, 1.0),
                self.rings[2].clamp(0.0, 1.0),
            ]);
        }
        let mut cpu = None;
        let mut mem = None;
        let mut gpu = None;
        for line in self.tooltip.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("CPU ") {
                cpu = parse_leading_pct(rest);
            } else if let Some(rest) = t.strip_prefix("Memory ") {
                if let Some((used_s, total_s)) = rest.split_once('/') {
                    let used = parse_leading_f64(used_s);
                    let total = parse_leading_f64(total_s);
                    if let (Some(u), Some(tot)) = (used, total)
                        && tot > 0.0
                    {
                        mem = Some((u / tot).clamp(0.0, 1.0));
                    }
                }
            } else if (t.contains("RTX") || t.starts_with("GPU "))
                && let Some(pct) = t.split_whitespace().find_map(parse_exact_pct)
            {
                gpu = Some(pct);
            }
        }
        if cpu.is_some() || mem.is_some() || gpu.is_some() {
            Some([cpu.unwrap_or(0.15), mem.unwrap_or(0.3), gpu.unwrap_or(0.1)])
        } else {
            None
        }
    }

    /// Returns Tender fuel tanks from explicit `tanks` or parsed from Tender's tooltip.
    pub fn inferred_tender_tanks(&self) -> Vec<Tank> {
        if !self.tanks.is_empty() {
            return self.tanks.clone();
        }
        let mut out = Vec::new();
        let mut ag = None;
        let mut el = None;
        let mut su = None;
        let mut me = None;
        for line in self.tooltip.lines() {
            let t = line.trim();
            if t.starts_with("Antigravity")
                && let Some(ratio) = parse_ratio_after(t, ":")
            {
                ag = Some(ratio);
            } else if t.starts_with("ElevenLabs:")
                && let Some(ratio) = parse_ratio_after(t, ":")
            {
                el = Some(ratio);
            } else if t.starts_with("Suno:")
                && let Some(ratio) = parse_ratio_after(t, ":")
            {
                su = Some(ratio);
            } else if t.starts_with("Meshy:")
                && let Some(ratio) = parse_ratio_after(t, ":")
            {
                me = Some(ratio);
            }
        }
        for (lbl, v) in [("AG", ag), ("EL", el), ("SU", su), ("ME", me)] {
            if let Some(fill) = v {
                out.push(Tank {
                    label: lbl.into(),
                    fill: fill.clamp(0.0, 1.0),
                    status: (fill < 0.05).then(|| "out".into()),
                });
            }
        }
        out
    }

    /// Returns Points volume (`0.0..=1.0`) from `vol`, `percentage`, or trailing number in `text`.
    pub fn inferred_points_vol(&self) -> Option<f64> {
        if let Some(v) = self.vol {
            return Some(v.clamp(0.0, 1.0));
        }
        if let Some(p) = self.percentage {
            return Some((p / 100.0).clamp(0.0, 1.0));
        }
        self.text
            .split_whitespace()
            .rev()
            .find_map(|tok| tok.trim_end_matches('%').parse::<f64>().ok())
            .map(|n| (n / 100.0).clamp(0.0, 1.0))
    }

    /// Returns Coupler battery (`0.0..=1.0`) from `bat`, `percentage`, or `NN%` in `text`.
    pub fn inferred_coupler_bat(&self) -> Option<f64> {
        if let Some(b) = self.bat {
            return Some(b.clamp(0.0, 1.0));
        }
        if let Some(p) = self.percentage {
            return Some((p / 100.0).clamp(0.0, 1.0));
        }
        self.text.split_whitespace().find_map(parse_exact_pct)
    }

    /// Returns true if Coupler key lights appear on.
    pub fn inferred_coupler_lights_on(&self) -> bool {
        if self.kelvin.is_some() {
            return true;
        }
        let low = self.tooltip.to_ascii_lowercase();
        low.contains("key lights on") || low.contains("lights: on")
    }

    /// Extracts a numeric badge suffix from `text` (e.g. `"● 8"` -> `Some("8")`).
    pub fn inferred_count_badge(&self) -> Option<String> {
        let (_, body) = self.split_icon_and_text();
        let plain = Self::strip_pango(&body);
        let tok = plain.split_whitespace().last()?;
        if tok.chars().all(|c| c.is_ascii_digit()) && !tok.is_empty() {
            Some(tok.to_owned())
        } else {
            None
        }
    }

    /// Lamp-aware semantic tone overriding generic defaults for Tannoy and Timetable.
    pub fn tone_for(&self, id: &str) -> LampTone {
        match id {
            "tannoy" => {
                if self.has_class("playing") {
                    LampTone::Yellow
                } else if self.has_class("paused") || self.has_class("stopped") {
                    LampTone::Dim
                } else {
                    self.tone()
                }
            }
            "timetable" => {
                if self.has_class("now") {
                    LampTone::Red
                } else if self.has_class("soon") {
                    LampTone::Yellow
                } else if self.has_class("next") {
                    LampTone::Frost
                } else if self.has_class("away") {
                    LampTone::Green
                } else {
                    self.tone()
                }
            }
            _ => self.tone(),
        }
    }

    /// Primary semantic tone derived from Lamproom CSS class conventions.
    pub fn tone(&self) -> LampTone {
        let mut best_rank = u8::MAX;
        let mut best_tone = LampTone::Dim;
        for c in self.class.iter() {
            let (rank, tone) = match c {
                "act" | "failed" | "alarm" | "error" | "broken" | "dropped" | "red"
                | "critical" | "recording" | "dictating" | "api-critical" | "credits-out"
                | "now" | "open" => return LampTone::Red,
                "stale" | "api-active" => (1, LampTone::Orange),
                "heads-up" | "building" | "queued" | "needs-you" | "asking" | "ending"
                | "degraded" | "connecting" | "signin" | "amber" | "dnd" | "warn" | "pinned"
                | "low" | "cooldown" | "credits-wait" | "transcribing" | "processing" | "soon"
                | "hidden" | "paused" | "night" | "missed" | "overdue" => (2, LampTone::Yellow),
                "ok" | "calm" | "credits-ready" | "focus" | "own" => (3, LampTone::Green),
                "running" | "held" | "frost" | "mic" | "saver" | "playing" | "next" | "in"
                | "picking" => (4, LampTone::Frost),
                "locked" => (5, LampTone::Blue),
                "free" => (6, LampTone::Purple),
                _ => continue,
            };
            if rank < best_rank {
                best_rank = rank;
                best_tone = tone;
            }
        }
        best_tone
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LampTone {
    Dim,
    Frost,
    Blue,
    Green,
    Yellow,
    Orange,
    Red,
    Purple,
}

fn parse_leading_f64(s: &str) -> Option<f64> {
    let tok = s
        .trim()
        .trim_start_matches('~')
        .trim_start_matches('$')
        .split_whitespace()
        .next()?;
    let clean: String = tok
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if clean.is_empty() {
        None
    } else {
        clean.parse::<f64>().ok()
    }
}

fn parse_exact_pct(tok: &str) -> Option<f64> {
    let num = tok.trim().strip_suffix('%')?;
    let v = num.parse::<f64>().ok()?;
    Some((v / 100.0).clamp(0.0, 1.0))
}

fn parse_leading_pct(s: &str) -> Option<f64> {
    s.split_whitespace().find_map(parse_exact_pct)
}

fn parse_ratio_after(line: &str, sep: &str) -> Option<f64> {
    let after = line.split_once(sep)?.1;
    let (left, right) = after.split_once('/')?;
    let num = left.split_whitespace().rev().find_map(parse_leading_f64)?;
    let den = right.split_whitespace().find_map(parse_leading_f64)?;
    (den > 0.0).then(|| (num / den).clamp(0.0, 1.0))
}

impl LampTone {
    pub fn css_class(self) -> &'static str {
        match self {
            Self::Dim => "tone-dim",
            Self::Frost => "tone-frost",
            Self::Blue => "tone-blue",
            Self::Green => "tone-green",
            Self::Yellow => "tone-yellow",
            Self::Orange => "tone-orange",
            Self::Red => "tone-red",
            Self::Purple => "tone-purple",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_string_and_array_classes() {
        let a = LampFrame::parse_line(r#"{"text":"ok","class":"playing with-art"}"#).unwrap();
        assert_eq!(a.classes(), vec!["playing", "with-art"]);
        let b = LampFrame::parse_line(r#"{"text":"ok","class":["quiet","away"]}"#).unwrap();
        assert_eq!(b.classes(), vec!["quiet", "away"]);
        assert!(b.has_class("away"));
    }

    #[test]
    fn quiet_promotion_matches_lamp_sh_rules() {
        let quiet = vec!["armed".into(), "dark".into()];
        let f_glyph = LampFrame::parse_line(r#"{"text":"*","class":"armed"}"#).unwrap();
        assert!(f_glyph.is_quiet(&quiet));

        // Alphanumeric text forces promotion (e.g. Layover 5m countdown).
        let f_countdown = LampFrame::parse_line(r#"{"text":"* 4m","class":"armed"}"#).unwrap();
        assert!(!f_countdown.is_quiet(&quiet));

        // Non-quiet class promotes even with glyph only.
        let f_warn = LampFrame::parse_line(r#"{"text":"*","class":"warn"}"#).unwrap();
        assert!(!f_warn.is_quiet(&quiet));

        // Unknown class is never hidden.
        let f_unknown = LampFrame::parse_line(r#"{"text":"*","class":"mystery"}"#).unwrap();
        assert!(!f_unknown.is_quiet(&quiet));
    }

    #[test]
    fn parses_optional_micro_instrument_fields() {
        let raw = r#"{
            "text":"Lanterns",
            "class":"playing",
            "progress":0.49,
            "ring":0.72,
            "rings":[0.2,0.5,0.8],
            "psi":[1.0,2.5,3.0],
            "levels":[0.4,0.9,0.6],
            "marks":[0.3,0.72],
            "tanks":[{"label":"AG","fill":0.64}],
            "strip":{"now":0.52,"events":[[0.1,0.2]],"next":[0.56,0.68]}
        }"#;
        let f = LampFrame::parse_line(raw).unwrap();
        assert_eq!(f.progress, Some(0.49));
        assert_eq!(f.rings.len(), 3);
        assert_eq!(f.tanks[0].label, "AG");
        assert_eq!(f.strip.unwrap().now, 0.52);
    }

    #[test]
    fn display_text_truncates_safely() {
        let f = LampFrame {
            text: "Marlow Fen - Paper Lanterns".into(),
            ..Default::default()
        };
        assert_eq!(f.display_text(Some(8)), "Marlow …");
        assert_eq!(f.display_text(Some(50)), f.text);
    }

    #[test]
    fn tone_prioritizes_red_over_other_classes() {
        let f = LampFrame {
            class: ClassField::One("playing error".into()),
            ..Default::default()
        };
        assert_eq!(f.tone(), LampTone::Red);
        let f2 = LampFrame {
            class: ClassField::One("quiet away".into()),
            ..Default::default()
        };
        assert_eq!(f2.tone(), LampTone::Dim);
        assert_eq!(f2.tone_for("timetable"), LampTone::Green);

        let playing = LampFrame {
            class: ClassField::One("playing progress-50".into()),
            ..Default::default()
        };
        assert_eq!(playing.tone_for("tannoy"), LampTone::Yellow);
        let paused = LampFrame {
            class: ClassField::One("paused progress-50".into()),
            ..Default::default()
        };
        assert_eq!(paused.tone_for("tannoy"), LampTone::Dim);
        let overdue = LampFrame {
            class: ClassField::One("overdue".into()),
            ..Default::default()
        };
        assert_eq!(overdue.tone_for("switchyard"), LampTone::Yellow);
    }

    #[test]
    fn parses_live_lamproom_frames_and_inferred_metrics() {
        let tannoy = LampFrame::parse_line(
            r#"{"text":"\\0icon\\1f/tmp/art.png\\nTheo - T3","class":["paused","with-art","progress-66"]}"#,
        )
        .unwrap();
        let (icon, body) = tannoy.split_icon_and_text();
        assert_eq!(icon, Some(PathBuf::from("/tmp/art.png")));
        assert_eq!(body, "Theo - T3");
        assert_eq!(tannoy.inferred_progress(), Some(0.66));

        let rh = LampFrame {
            tooltip: "All calm\nCPU 13% · 70 / 95°C\nMemory 18 G / 60 G\nRTX 3080 33% · 58 / 95°C"
                .into(),
            ..Default::default()
        };
        let rings = rh.inferred_roundhouse_rings().unwrap();
        assert!((rings[0] - 0.13).abs() < 0.001);
        assert!((rings[1] - 0.30).abs() < 0.001);
        assert!((rings[2] - 0.33).abs() < 0.001);

        let tender = LampFrame {
            tooltip: "Antigravity 5h (NB2): ~92 / ~107 left\nElevenLabs: 23 / 121,146\nSuno: 8,720 / 10,000\nMeshy: 25 / 3,000".into(),
            ..Default::default()
        };
        let tanks = tender.inferred_tender_tanks();
        assert_eq!(tanks.len(), 4);
        assert!((tanks[2].fill - 0.872).abs() < 0.001);

        assert_eq!(
            LampFrame::strip_pango("Nate PTO  <span color='#B48EAD'>Mon Dec 21</span>"),
            "Nate PTO  Mon Dec 21"
        );
        let waybill = LampFrame {
            text: "● 8".into(),
            ..Default::default()
        };
        assert_eq!(waybill.inferred_count_badge().as_deref(), Some("8"));
    }

    #[test]
    fn class_field_iter_and_zero_alloc_tone_match_variants() {
        let one = LampFrame {
            class: ClassField::One("  free\tlocked   ok ".into()),
            ..Default::default()
        };
        assert!(one.has_class("free"));
        assert!(one.has_class("locked"));
        assert!(one.has_class("ok"));
        assert!(!one.has_class("red"));
        assert_eq!(one.tone(), LampTone::Green);
        assert!(!one.is_hidden());

        let many = LampFrame {
            class: ClassField::Many(vec!["held soon".into(), "  ".into(), "api-active".into()]),
            ..Default::default()
        };
        assert_eq!(
            many.class.iter().collect::<Vec<_>>(),
            vec!["held", "soon", "api-active"]
        );
        assert!(many.has_class("soon"));
        assert_eq!(many.tone(), LampTone::Orange);

        let empty = LampFrame {
            class: ClassField::Many(vec!["   ".into(), String::new()]),
            ..Default::default()
        };
        assert!(empty.class.is_empty());
        assert!(empty.is_hidden());
        assert_eq!(empty.tone(), LampTone::Dim);
    }

    #[test]
    fn parses_actions_and_formats_elapsed() {
        let raw = r#"{
            "text":"REC 00:14:22",
            "class":["recording","meeting"],
            "elapsed":862,
            "marks_count":2,
            "marks":[0.28,0.72],
            "actions":[
                {"id":"mark","icon":"flag","label":"2","tooltip":"Quick mark","cmd":"logbook mark"},
                {"id":"stop","icon":"stop","cmd":"logbook stop meeting","tone":"red"}
            ]
        }"#;
        let f = LampFrame::parse_line(raw).unwrap();
        assert_eq!(f.format_elapsed().as_deref(), Some("14:22"));
        assert_eq!(f.marks_count, Some(2));
        assert_eq!(f.actions.len(), 2);
        assert_eq!(f.actions[0].label.as_deref(), Some("2"));
        assert_eq!(f.actions[1].tone.as_deref(), Some("red"));
        let long = LampFrame {
            elapsed: Some(3725),
            ..Default::default()
        };
        assert_eq!(long.format_elapsed().as_deref(), Some("1:02:05"));
    }
}
