//! Waybar JSON lamp protocol parser plus optional Gantry micro-instrument fields.

use serde::{Deserialize, Serialize};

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
    pub fn as_vec(&self) -> Vec<String> {
        match self {
            Self::One(s) => s.split_whitespace().map(str::to_owned).collect(),
            Self::Many(v) => v
                .iter()
                .flat_map(|s| s.split_whitespace())
                .map(str::to_owned)
                .collect(),
        }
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
        self.classes().iter().any(|c| c == name)
    }

    /// Exact parity with `dot-files/packages/waybar/.config/waybar/scripts/lamp.sh`:
    /// a lamp counts as quiet only when one of its classes is listed in
    /// `quiet_classes` AND its visible `text` has no alphanumeric characters
    /// (so e.g. Layover's 5-minute countdown promotes itself out of the drawer).
    pub fn is_quiet(&self, quiet_classes: &[String]) -> bool {
        if quiet_classes.is_empty() {
            return false;
        }
        let classes = self.classes();
        let class_is_quiet = classes.iter().any(|c| quiet_classes.iter().any(|q| q == c));
        let has_alnum = self.text.chars().any(char::is_alphanumeric);
        class_is_quiet && !has_alnum
    }

    /// Returns true if the frame requests hiding the pill completely (empty text).
    pub fn is_hidden(&self) -> bool {
        self.text.is_empty() && self.tooltip.is_empty() && self.classes().is_empty()
    }

    /// Returns a clamped display label honoring `max_length` at a Unicode scalar boundary.
    pub fn display_text(&self, max_length: Option<usize>) -> String {
        match max_length {
            Some(max) if max > 1 && self.text.chars().count() > max => {
                let mut out: String = self.text.chars().take(max - 1).collect();
                out.push('…');
                out
            }
            _ => self.text.clone(),
        }
    }

    /// Primary semantic tone derived from Lamproom CSS class conventions.
    pub fn tone(&self) -> LampTone {
        let cls = self.classes();
        let any = |names: &[&str]| cls.iter().any(|c| names.contains(&c.as_str()));
        if any(&[
            "act",
            "failed",
            "alarm",
            "error",
            "broken",
            "dropped",
            "red",
            "critical",
            "recording",
            "dictating",
            "api-critical",
            "credits-out",
            "now",
            "open",
        ]) {
            LampTone::Red
        } else if any(&["stale", "api-active"]) {
            LampTone::Orange
        } else if any(&[
            "heads-up",
            "building",
            "queued",
            "needs-you",
            "asking",
            "ending",
            "degraded",
            "connecting",
            "signin",
            "amber",
            "dnd",
            "warn",
            "pinned",
            "low",
            "cooldown",
            "credits-wait",
            "transcribing",
            "processing",
            "soon",
            "hidden",
            "paused",
            "night",
            "missed",
        ]) {
            LampTone::Yellow
        } else if any(&["ok", "calm", "credits-ready", "focus", "own"]) {
            LampTone::Green
        } else if any(&[
            "running", "held", "frost", "mic", "saver", "playing", "next", "in", "picking",
        ]) {
            LampTone::Frost
        } else if any(&["locked"]) {
            LampTone::Blue
        } else if any(&["free"]) {
            LampTone::Purple
        } else {
            LampTone::Dim
        }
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
    }
}
