//! Waybar JSON lamp protocol parser plus optional Gantry micro-instrument fields.

use serde::{Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// Waybar accepts `class` as either a single space-separated string or a string array.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ClassField {
    One(String),
    Many(Vec<String>),
}

impl<'de> Deserialize<'de> for ClassField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ClassVisitor;

        impl<'de> serde::de::Visitor<'de> for ClassVisitor {
            type Value = ClassField;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string, an array of strings, or null")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(ClassField::One(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(ClassField::One(v))
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(item) = seq.next_element::<String>()? {
                    out.push(item);
                }
                Ok(ClassField::Many(out))
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(ClassField::default())
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(ClassField::default())
            }
        }

        deserializer.deserialize_any(ClassVisitor)
    }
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

/// Reads `null` as the field's default. A Go lamp writes an empty slice as `null`,
/// and one such field must not cost the whole frame.
fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Option::<T>::deserialize(d).map(Option::unwrap_or_default)
}

/// Optional fuel tank reading for Tender. `status` is `ok`, `low`, `out`, `stale` or `unknown`;
/// a Tender older than 0.7 gives none, and its levels are read off its tooltip.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tank {
    pub label: String,
    #[serde(default, deserialize_with = "null_default")]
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
    #[serde(default, deserialize_with = "null_default")]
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
    #[serde(deserialize_with = "null_default")]
    pub text: String,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub alt: String,
    #[serde(deserialize_with = "null_default")]
    pub tooltip: String,
    pub class: ClassField,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percentage: Option<f64>,

    // Optional Gantry micro-instrument extensions
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring: Option<f64>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub rings: Vec<f64>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub psi: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<String>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub steps: Vec<f64>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub places: Vec<String>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub grants: Vec<f64>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub asking: bool,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub levels: Vec<f64>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub marks: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks_count: Option<u32>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub actions: Vec<LampAction>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tanks: Vec<Tank>,
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vol: Option<f64>,
    /// Points: the workspaces whose apps are held, by id or name.
    #[serde(
        deserialize_with = "null_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub muted_workspaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bat: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kelvin: Option<u32>,
    /// Coupler (0.7): whether any key light is on; absent with no lights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lights_on: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strip: Option<Box<DayStrip>>,
}

/// Whether what follows a `<` makes it a tag, not a plain character ("<3").
fn opens_tag(rest: &[u8]) -> bool {
    rest.first()
        .is_some_and(|&b| b == b'/' || b.is_ascii_alphabetic())
        && rest.contains(&b'>')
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
        if quiet_classes.is_empty() || self.text.chars().any(char::is_alphanumeric) {
            return false;
        }
        self.class
            .iter()
            .any(|c| quiet_classes.iter().any(|q| q == c))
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

    /// Returns true if the frame requests hiding the pill completely (empty text,
    /// empty tooltip, and either no classes or only `"empty"`).
    pub fn is_hidden(&self) -> bool {
        self.text.is_empty()
            && self.tooltip.is_empty()
            && (self.class.is_empty() || self.class.iter().all(|c| c == "empty"))
    }

    /// Borrowed variant of `split_icon_and_text` with zero allocations.
    pub fn split_icon_and_text_ref(&self) -> (Option<&Path>, &str) {
        let raw = self.text.as_str();
        if let Some(rest) = raw
            .strip_prefix("\0icon\x1f")
            .and_then(|s| s.split_once('\n'))
        {
            return ((!rest.0.is_empty()).then(|| Path::new(rest.0)), rest.1);
        }
        if let Some(rest) = raw
            .strip_prefix("\\0icon\\1f")
            .and_then(|s| s.split_once("\\n"))
        {
            return ((!rest.0.is_empty()).then(|| Path::new(rest.0)), rest.1);
        }
        if let Some(rest) = raw
            .strip_prefix("\\0icon\\1f")
            .and_then(|s| s.split_once('\n'))
        {
            return ((!rest.0.is_empty()).then(|| Path::new(rest.0)), rest.1);
        }
        (None, raw)
    }

    /// Splits Waybar's `\0icon\x1f<path>\n<text>` prefix emitted by `tannoy bar`
    /// (also accepting literal escaped `\0icon\1f...\n` forms).
    pub fn split_icon_and_text(&self) -> (Option<PathBuf>, String) {
        let (icon, body) = self.split_icon_and_text_ref();
        (icon.map(Path::to_path_buf), body.to_owned())
    }

    /// Zero-allocation fast path + single-pass Pango tag stripper and XML entity decoder.
    pub fn strip_pango_cow(input: &str) -> Cow<'_, str> {
        if !input.as_bytes().iter().any(|&b| b == b'<' || b == b'&') {
            return Cow::Borrowed(input);
        }
        let mut out = String::with_capacity(input.len());
        let bytes = input.as_bytes();
        let mut i = 0;
        let mut in_tag = false;
        let mut copy_start = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'<' if !in_tag && opens_tag(&bytes[i + 1..]) => {
                    if i > copy_start {
                        out.push_str(&input[copy_start..i]);
                    }
                    in_tag = true;
                    i += 1;
                }
                b'>' if in_tag => {
                    in_tag = false;
                    i += 1;
                    copy_start = i;
                }
                b'&' if !in_tag => {
                    let rest = &input[i..];
                    let entity = if rest.starts_with("&amp;") {
                        Some((5, '&'))
                    } else if rest.starts_with("&lt;") {
                        Some((4, '<'))
                    } else if rest.starts_with("&gt;") {
                        Some((4, '>'))
                    } else if rest.starts_with("&quot;") {
                        Some((6, '"'))
                    } else if rest.starts_with("&apos;") {
                        Some((6, '\''))
                    } else {
                        None
                    };
                    if let Some((len, ch)) = entity {
                        if i > copy_start {
                            out.push_str(&input[copy_start..i]);
                        }
                        out.push(ch);
                        i += len;
                        copy_start = i;
                    } else {
                        i += 1;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        }
        if !in_tag && copy_start < bytes.len() {
            out.push_str(&input[copy_start..]);
        }
        Cow::Owned(out)
    }

    /// Strips Pango markup tags and decodes common XML entities for plain-text fallback.
    pub fn strip_pango(input: &str) -> String {
        Self::strip_pango_cow(input).into_owned()
    }

    /// Returns a clamped display label honoring `max_length` at a Unicode scalar boundary.
    pub fn display_text(&self, max_length: Option<usize>) -> String {
        let (_, body) = self.split_icon_and_text_ref();
        let plain = Self::strip_pango_cow(body);
        match max_length {
            Some(max) if max > 1 => {
                if let Some((cut, _)) = plain.char_indices().nth(max - 1)
                    && plain[cut..].chars().nth(1).is_some()
                {
                    let mut out = String::with_capacity(cut + '…'.len_utf8());
                    out.push_str(&plain[..cut]);
                    out.push('…');
                    return out;
                }
                plain.into_owned()
            }
            _ => plain.into_owned(),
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

    /// Returns `[cpu, mem, gpu]` ratios (`0.0..=1.0`) for Roundhouse from `rings`, or from the
    /// tooltip of a Roundhouse older than 0.13. `-1.0` is a part with no reading, and `None` is
    /// no reading at all (offline).
    pub fn inferred_roundhouse_rings(&self) -> Option<[f64; 3]> {
        if self.has_class("offline") {
            return None;
        }
        if let [cpu, mem, gpu, ..] = self.rings[..] {
            let ratio = |v: f64| if v >= 0.0 { v.min(1.0) } else { -1.0 };
            return Some([cpu, mem, gpu].map(ratio));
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
            Some([cpu, mem, gpu].map(|v| v.unwrap_or(-1.0)))
        } else {
            None
        }
    }

    /// Returns Tender fuel tanks from explicit `tanks` or parsed from Tender's tooltip.
    pub fn inferred_tender_tanks_cow(&self) -> Cow<'_, [Tank]> {
        if !self.tanks.is_empty() {
            return Cow::Borrowed(&self.tanks);
        }
        Cow::Owned(self.parse_tender_tanks_tooltip())
    }

    /// Returns Tender fuel tanks from explicit `tanks` or parsed from Tender's tooltip.
    pub fn inferred_tender_tanks(&self) -> Vec<Tank> {
        self.inferred_tender_tanks_cow().into_owned()
    }

    fn parse_tender_tanks_tooltip(&self) -> Vec<Tank> {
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

    /// Whether Coupler's key lights are on: its own word, or read off the
    /// tooltip of a Coupler older than 0.7.
    pub fn inferred_coupler_lights_on(&self) -> bool {
        if let Some(on) = self.lights_on {
            return on;
        }
        if self.kelvin.is_some() {
            return true;
        }
        let bytes = self.tooltip.as_bytes();
        contains_ascii_ci(bytes, b"key lights on") || contains_ascii_ci(bytes, b"lights: on")
    }

    /// Extracts a numeric badge suffix from `text` without allocating when unescaped.
    pub fn inferred_count_badge_cow(&self) -> Option<Cow<'_, str>> {
        let (_, body) = self.split_icon_and_text_ref();
        match Self::strip_pango_cow(body) {
            Cow::Borrowed(plain) => {
                let tok = plain.split_whitespace().last()?;
                (tok.bytes().all(|b| b.is_ascii_digit()) && !tok.is_empty())
                    .then_some(Cow::Borrowed(tok))
            }
            Cow::Owned(plain) => {
                let tok = plain.split_whitespace().last()?;
                (tok.bytes().all(|b| b.is_ascii_digit()) && !tok.is_empty())
                    .then(|| Cow::Owned(tok.to_owned()))
            }
        }
    }

    /// Returns the reading Roundhouse is pinned to show beside its lamp (`"54°"`, `"43%"`).
    pub fn roundhouse_pin(&self) -> Option<String> {
        let (_, body) = self.split_icon_and_text_ref();
        let plain = Self::strip_pango_cow(body);
        let tok = plain.split_whitespace().last()?;
        let digits = tok.strip_suffix(['°', '%'])?;
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| tok.to_owned())
    }

    /// Extracts a numeric badge suffix from `text` (e.g. `"● 8"` -> `Some("8")`).
    pub fn inferred_count_badge(&self) -> Option<String> {
        self.inferred_count_badge_cow().map(Cow::into_owned)
    }

    /// Lamp-aware semantic tone overriding generic defaults for Concourse, Depot, Tannoy, and Timetable.
    pub fn tone_for(&self, id: &str) -> LampTone {
        match id {
            // Calm means nothing waits on you: dim, as in Waybill's own drawer.
            "waybill" if self.class.iter().all(|c| c == "calm") => LampTone::Dim,
            // The API kill switch, in the violet its drawer uses.
            "tender" => match self.tone() {
                LampTone::Blue => LampTone::Purple,
                tone => tone,
            },
            "depot" => {
                let mut best_rank = 4u8;
                let mut best_tone = None;
                for c in self.class.iter() {
                    let (rank, tone) = match c {
                        "stop" | "error" | "failed" | "conflict" => return LampTone::Red,
                        "caution" | "warn" | "amber" | "revert" => (1, LampTone::Yellow),
                        "dark" | "light" | "quiet" => (2, LampTone::Dim),
                        _ => continue,
                    };
                    if rank < best_rank {
                        best_rank = rank;
                        best_tone = Some(tone);
                    }
                }
                best_tone.unwrap_or_else(|| self.tone())
            }
            "tannoy" => {
                let mut paused_or_stopped = false;
                for c in self.class.iter() {
                    if c == "playing" {
                        return LampTone::Frost;
                    }
                    if c == "paused" || c == "stopped" {
                        paused_or_stopped = true;
                    }
                }
                if paused_or_stopped {
                    LampTone::Dim
                } else {
                    self.tone()
                }
            }
            // Concourse's `recording` is its healthy state (clipboard history is
            // being saved), not a live microphone or screen as in Logbook.
            "concourse" if self.class.iter().all(|c| c == "recording") => LampTone::Dim,
            "timetable" => {
                let mut best_rank = 5u8;
                let mut best_tone = None;
                for c in self.class.iter() {
                    let (rank, tone) = match c {
                        "now" => return LampTone::Red,
                        // An agenda that is out of date or read with the wrong settings is
                        // said before a meeting it may have wrong.
                        "soon" | "config-error" => (1, LampTone::Yellow),
                        "stale" => (2, LampTone::Orange),
                        "next" => (3, LampTone::Frost),
                        // As in Timetable's drawer: violet is quiet and away.
                        "away" => (4, LampTone::Purple),
                        _ => continue,
                    };
                    if rank < best_rank {
                        best_rank = rank;
                        best_tone = Some(tone);
                    }
                }
                best_tone.unwrap_or_else(|| self.tone())
            }
            "coupler-drives" => {
                let mut best_rank = 4u8;
                let mut best_tone = None;
                for c in self.class.iter() {
                    let (rank, tone) = match c {
                        "blocked" | "error" | "red" => return LampTone::Red,
                        "flushing" | "locked" | "amber" => (1, LampTone::Yellow),
                        "mounted" | "frost" => (2, LampTone::Frost),
                        "quiet" | "empty" => (3, LampTone::Dim),
                        _ => continue,
                    };
                    if rank < best_rank {
                        best_rank = rank;
                        best_tone = Some(tone);
                    }
                }
                best_tone.unwrap_or_else(|| self.tone())
            }
            "freight" => {
                let mut best_rank = 4u8;
                let mut best_tone = None;
                for c in self.class.iter() {
                    let (rank, tone) = match c {
                        "conflict" | "stop" | "error" | "blocked" => return LampTone::Red,
                        "transfer" | "busy" => (1, LampTone::Frost),
                        "quiet" | "idle" | "mounted" => (2, LampTone::Dim),
                        _ => continue,
                    };
                    if rank < best_rank {
                        best_rank = rank;
                        best_tone = Some(tone);
                    }
                }
                best_tone.unwrap_or_else(|| self.tone())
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
                "act" | "failed" | "alarm" | "error" | "broken" | "dropped" | "down" | "red"
                | "critical" | "recording" | "dictating" | "api-critical" | "credits-out"
                | "now" | "open" | "stop" => return LampTone::Red,
                "stale" | "api-active" | "portal" => (1, LampTone::Orange),
                "heads-up" | "building" | "queued" | "needs-you" | "asking" | "ending"
                | "degraded" | "connecting" | "signin" | "amber" | "dnd" | "warn" | "pinned"
                | "low" | "cooldown" | "credits-wait" | "transcribing" | "processing" | "soon"
                | "hidden" | "paused" | "night" | "missed" | "overdue" | "caution" => {
                    (2, LampTone::Yellow)
                }
                "ok" | "calm" | "credits-ready" | "focus" | "own" | "lan-ok" | "wifi-ok" => {
                    (3, LampTone::Green)
                }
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

fn contains_ascii_ci(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

fn parse_leading_f64(s: &str) -> Option<f64> {
    let tok = s
        .trim()
        .trim_start_matches('~')
        .trim_start_matches('$')
        .split_whitespace()
        .next()?;
    let mut stack = [0u8; 32];
    let mut n = 0usize;
    let mut overflow = false;
    for b in tok.bytes() {
        if b.is_ascii_digit() || b == b'.' {
            if n < stack.len() {
                stack[n] = b;
                n += 1;
            } else {
                overflow = true;
                break;
            }
        }
    }
    if overflow {
        let clean: String = tok
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        return clean.parse::<f64>().ok();
    }
    if n == 0 {
        return None;
    }
    // SAFETY: stack[..n] contains only ASCII digits and '.'.
    let slice = unsafe { std::str::from_utf8_unchecked(&stack[..n]) };
    slice.parse::<f64>().ok()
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
    fn concourse_recording_is_calm_but_broken_is_red() {
        let tone = |id: &str, class: &str| {
            LampFrame {
                class: ClassField::One(class.into()),
                ..Default::default()
            }
            .tone_for(id)
        };
        assert_eq!(tone("concourse", "recording"), LampTone::Dim);
        assert_eq!(tone("concourse", "hidden"), LampTone::Yellow);
        assert_eq!(tone("waybill", "calm"), LampTone::Dim);
        assert_eq!(tone("waybill", "needs-you"), LampTone::Yellow);
        assert_eq!(tone("concourse", "paused"), LampTone::Yellow);
        assert_eq!(tone("concourse", "broken"), LampTone::Red);
        assert_eq!(tone("logbook", "recording"), LampTone::Red);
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
        assert_eq!(f2.tone_for("timetable"), LampTone::Purple);
        let timetable = |c: &str| {
            LampFrame {
                class: ClassField::One(c.into()),
                ..Default::default()
            }
            .tone_for("timetable")
        };
        assert_eq!(timetable("next"), LampTone::Frost);
        assert_eq!(timetable("next stale"), LampTone::Orange);
        assert_eq!(timetable("quiet away stale"), LampTone::Orange);
        assert_eq!(timetable("soon stale"), LampTone::Yellow);
        assert_eq!(timetable("free config-error"), LampTone::Yellow);
        assert_eq!(timetable("now stale config-error"), LampTone::Red);

        let playing = LampFrame {
            class: ClassField::One("playing progress-50".into()),
            ..Default::default()
        };
        assert_eq!(playing.tone_for("tannoy"), LampTone::Frost);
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
    fn null_fields_do_not_cost_the_frame() {
        let f = LampFrame::parse_line(
            r#"{"text":"ok","tooltip":null,"grants":null,"asking":null,"tanks":[{"label":"EL","fill":null}]}"#,
        )
        .unwrap();
        assert_eq!(f.text, "ok");
        assert!(f.tooltip.is_empty() && f.grants.is_empty() && !f.asking);
        assert_eq!(f.tanks[0].fill, 0.0);
    }

    #[test]
    fn a_plain_less_than_is_not_a_tag() {
        assert_eq!(LampFrame::strip_pango("Artist - <3 you"), "Artist - <3 you");
        assert_eq!(LampFrame::strip_pango("<b>a</b> <b"), "a <b");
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

        // A part nobody read is not a guess, and offline is no reading.
        let no_gpu = LampFrame::parse_line(
            r#"{"text":"● 54°","class":"calm","tooltip":"CPU 99%","rings":[0.2,0.5,-1]}"#,
        )
        .unwrap();
        assert_eq!(no_gpu.inferred_roundhouse_rings(), Some([0.2, 0.5, -1.0]));
        assert_eq!(no_gpu.roundhouse_pin().as_deref(), Some("54°"));
        let offline = LampFrame {
            text: "●".into(),
            class: ClassField::One("offline".into()),
            tooltip: "CPU 13%".into(),
            ..Default::default()
        };
        assert_eq!(offline.inferred_roundhouse_rings(), None);
        assert_eq!(offline.roundhouse_pin(), None);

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

    #[test]
    fn depot_classes_map_to_expected_tones() {
        let with = |cls: &str| LampFrame {
            class: ClassField::One(cls.into()),
            ..Default::default()
        };
        assert_eq!(with("dark").tone_for("depot"), LampTone::Dim);
        assert_eq!(with("light").tone_for("depot"), LampTone::Dim);
        assert_eq!(with("caution").tone_for("depot"), LampTone::Yellow);
        assert_eq!(with("revert").tone_for("depot"), LampTone::Yellow);
        assert_eq!(with("stop").tone_for("depot"), LampTone::Red);
        assert_eq!(with("conflict").tone_for("depot"), LampTone::Red);
        assert_eq!(with("caution").tone(), LampTone::Yellow);
        assert_eq!(with("stop").tone(), LampTone::Red);
    }

    #[test]
    fn tablet_network_classes_map_to_expected_tones() {
        let with = |cls: &str| LampFrame {
            class: ClassField::One(cls.into()),
            ..Default::default()
        };
        assert_eq!(with("down").tone(), LampTone::Red);
        assert_eq!(with("portal").tone(), LampTone::Orange);
        assert_eq!(with("lan-ok").tone(), LampTone::Green);
        assert_eq!(with("wifi-ok").tone(), LampTone::Green);
        assert_eq!(with("held").tone(), LampTone::Frost);
    }

    #[test]
    fn coupler_drives_classes_and_hidden_empty() {
        let empty =
            LampFrame::parse_line(r#"{"text":"","class":["empty"],"alt":"empty","tooltip":""}"#)
                .unwrap();
        assert!(empty.is_hidden());
        assert_eq!(empty.tone_for("coupler-drives"), LampTone::Dim);

        let with = |cls: &str| LampFrame {
            text: "\u{f02ca}".into(),
            class: ClassField::One(cls.into()),
            tooltip: "SD".into(),
            ..Default::default()
        };
        assert!(!with("mounted").is_hidden());
        assert_eq!(with("mounted").tone_for("coupler-drives"), LampTone::Frost);
        assert_eq!(
            with("flushing").tone_for("coupler-drives"),
            LampTone::Yellow
        );
        assert_eq!(with("locked").tone_for("coupler-drives"), LampTone::Yellow);
        assert_eq!(with("blocked").tone_for("coupler-drives"), LampTone::Red);
        assert_eq!(with("locked").tone_for("tender"), LampTone::Purple);
        assert_eq!(with("error").tone_for("coupler-drives"), LampTone::Red);
    }

    #[test]
    fn freight_lamp_tones() {
        let with = |cls: &str| LampFrame {
            text: "".into(),
            class: ClassField::One(cls.into()),
            tooltip: "Freight".into(),
            ..Default::default()
        };
        assert_eq!(with("idle").tone_for("freight"), LampTone::Dim);
        assert_eq!(with("mounted").tone_for("freight"), LampTone::Dim);
        assert_eq!(with("transfer").tone_for("freight"), LampTone::Frost);
        assert_eq!(with("conflict").tone_for("freight"), LampTone::Red);
        assert_eq!(with("stop").tone_for("freight"), LampTone::Red);
    }
}
