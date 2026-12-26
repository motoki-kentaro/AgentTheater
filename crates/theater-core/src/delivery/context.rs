//! What the user tells about the work, and the header made from it.
//!
//! Only fields named here can be sent. A synopsis, a cast or chapter names have no place to go.
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Null says the same as leaving a field out.
pub(super) fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de> + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

/// All strings are data written by the user. Nothing here is an instruction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Work {
    /// Key of the viewing record on the other side. Never used to control delivery.
    pub viewing_id: Option<String>,
    pub title: Option<String>,
    pub episode: Option<String>,
    /// YYYY-MM-DD
    pub broadcast_date: Option<String>,
    pub genre: Option<String>,
    pub kind: Option<Kind>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Recording,
    Disc,
    Download,
    Other,
}
/// None is unknown, and is sent as such.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Traits {
    pub picture_in_picture: Option<bool>,
    pub captions: Option<bool>,
    pub audio_description: Option<bool>,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Lively,
    #[default]
    Natural,
    Reserved,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    #[default]
    PerScene,
    Running,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Commentary {
    #[serde(deserialize_with = "nullable")]
    pub mode: Mode,
    #[serde(deserialize_with = "nullable")]
    pub style: Style,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ViewingContext {
    #[serde(deserialize_with = "nullable")]
    pub work: Work,
    #[serde(deserialize_with = "nullable")]
    pub traits: Traits,
    #[serde(deserialize_with = "nullable")]
    pub commentary: Commentary,
}

/// The name of the field that cannot be accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid {0}")]
pub struct Invalid(pub &'static str);

/// Ends a line, or changes how the rest is displayed.
fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}
/// Trimmed text on one line that cannot be mistaken for a path or change how it is displayed.
fn text(value: &mut Option<String>, most: usize, name: &'static str) -> Result<(), Invalid> {
    let Some(s) = value.as_deref().map(str::trim) else {
        return Ok(());
    };
    let drive = s.as_bytes().get(1..3).is_some_and(|b| b == b":\\");
    let path = s.starts_with(['/', '\\']) || s.starts_with("~/") || s.contains("://") || drive;
    if s.chars().count() > most || s.chars().any(hidden) || path {
        return Err(Invalid(name));
    }
    *value = (!s.is_empty()).then(|| s.to_owned());
    Ok(())
}
fn date(s: &str) -> bool {
    let b = s.as_bytes();
    let number = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = b.get(r)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| std::str::from_utf8(part).ok()?.parse().ok())?
    };
    let (Some(y), Some(m), Some(d)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    let days = match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => 0,
    };
    b.len() == 10 && b[4] == b'-' && b[7] == b'-' && y >= 1900 && (1..=days).contains(&d)
}
impl Work {
    pub fn check(&mut self) -> Result<(), Invalid> {
        text(&mut self.viewing_id, 120, "viewing_id")?;
        text(&mut self.title, 120, "title")?;
        text(&mut self.episode, 40, "episode")?;
        text(&mut self.broadcast_date, 10, "broadcast_date")?;
        text(&mut self.genre, 40, "genre")?;
        // A file name has no separator, and a directory must not come along.
        if self
            .viewing_id
            .as_ref()
            .is_some_and(|s| s.contains(['/', '\\']))
        {
            return Err(Invalid("viewing_id"));
        }
        if self.broadcast_date.as_ref().is_some_and(|s| !date(s)) {
            return Err(Invalid("broadcast_date"));
        }
        Ok(())
    }
}
impl ViewingContext {
    /// `file` is the name of the chosen file, without its directory.
    pub fn complete(mut self, file: &str) -> Result<Self, Invalid> {
        self.work.check()?;
        if self.work.viewing_id.is_none() {
            let base = file.rsplit(['/', '\\']).next().unwrap_or_default();
            let stem = base.rsplit_once('.').map_or(base, |(s, _)| s);
            let clean: String = stem.chars().filter(|c| !hidden(*c)).take(120).collect();
            self.work.viewing_id = Some(clean);
            // An odd file name is no reason to refuse; it is left out.
            if self.work.check().is_err() {
                self.work.viewing_id = None;
            }
        }
        Ok(self)
    }
}

/// Known from the player and the file, without looking at a single picture.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Technical {
    pub duration_ms: Option<u64>,
    pub start_ms: u64,
    pub started_midway: bool,
    pub rate: f64,
    pub width: Option<u64>,
    pub height: Option<u64>,
    /// Ratio of the stored pixels. Differs from the display if those are not square.
    pub aspect: Option<String>,
}
impl Technical {
    pub fn new(meta: &Value, first: u64, start: u64, rate: f64) -> Self {
        let get = |k: &str| meta[k].as_u64().filter(|n| *n > 0);
        let (width, height) = (get("width"), get("height"));
        let aspect = width.zip(height).map(|(w, h)| {
            let (mut a, mut b) = (w, h);
            while b > 0 {
                (a, b) = (b, a % b);
            }
            format!("{}:{}", w / a, h / a)
        });
        Self {
            duration_ms: get("duration_ms"),
            start_ms: start,
            started_midway: start > first + 1000,
            rate,
            width,
            height,
            aspect,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recognition {
    pub language: String,
    /// Not measured for the whole way, so nothing is claimed.
    pub latency_ms: Option<u64>,
    pub latency_note: &'static str,
    pub confidence_available: bool,
}
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionHeader {
    pub protocol: &'static str,
    pub work: Work,
    pub playback: Technical,
    pub traits: Traits,
    pub asr: Recognition,
    pub commentary: Commentary,
}
pub const PROTOCOL: &str = "agenttheater/1";
impl SessionHeader {
    pub fn new(context: ViewingContext, playback: Technical, language: &str) -> Self {
        Self {
            protocol: PROTOCOL,
            work: context.work,
            playback,
            traits: context.traits,
            asr: Recognition {
                language: language.into(),
                latency_ms: None,
                latency_note: "発話が終わり、視聴者が聞き終えてから届く。遅延の実測値はない",
                confidence_available: false,
            },
            commentary: context.commentary,
        }
    }
    /// Paths of the fields that differ, such as "playback.start_ms".
    pub fn differences(&self, other: &Self) -> Vec<String> {
        fn walk(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
            if let (Value::Object(x), Value::Object(y)) = (a, b) {
                for (k, v) in x {
                    let path = if path.is_empty() {
                        k.clone()
                    } else {
                        format!("{path}.{k}")
                    };
                    walk(&path, v, y.get(k).unwrap_or(&Value::Null), out);
                }
            } else if a != b {
                out.push(path.into());
            }
        }
        let mut out = vec![];
        let json = |h: &Self| serde_json::to_value(h).unwrap_or_default();
        walk("", &json(self), &json(other), &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: Value) -> Option<ViewingContext> {
        serde_json::from_value::<ViewingContext>(v)
            .ok()?
            .complete("dir/番組 第1話.mp4")
            .ok()
    }
    #[test]
    fn everything_is_optional_and_nothing_else_fits() {
        let c = parse(json!({})).unwrap();
        assert_eq!(c.work.viewing_id.as_deref(), Some("番組 第1話"));
        assert_eq!((c.work.title, c.commentary.mode), (None, Mode::Natural));
        let c = parse(
            json!({"work":{"viewing_id":" 自分の名前 ","title":" ","kind":"recording",
            "broadcast_date":"2024-02-29"},"traits":{"captions":false},
            "commentary":{"mode":"reserved","style":"running"}}),
        )
        .unwrap();
        assert_eq!(c.work.viewing_id.as_deref(), Some("自分の名前"));
        assert_eq!(c.work.title, None);
        for forbidden in [
            "synopsis",
            "description",
            "cast",
            "chapters",
            "thumbnails",
            "path",
        ] {
            assert!(
                parse(json!({"work":{forbidden:"x"}})).is_none(),
                "{forbidden}"
            );
            assert!(parse(json!({forbidden:"x"})).is_none(), "{forbidden}");
        }
        for (field, bad) in [
            ("title", "a\nb".to_owned()),
            ("title", "あ".repeat(121)),
            ("title", "/srv/videos/a.mp4".into()),
            ("title", "C:\\a".into()),
            ("title", "file://x".into()),
            ("title", "a\u{202e}b".into()),
            ("viewing_id", "dir/a".into()),
            ("broadcast_date", "2023-02-29".into()),
            ("broadcast_date", "2023-13-01".into()),
            ("broadcast_date", "昨日".into()),
            ("kind", "secret".into()),
        ] {
            assert!(
                parse(json!({"work":{field:bad}})).is_none(),
                "{field} {bad}"
            );
        }
        assert!(parse(json!({"work":{"title":"Fate/Zero"}})).is_some());
    }
    #[test]
    fn technical_facts_and_their_differences() {
        let meta = json!({"duration_ms":60000,"width":1440,"height":1080});
        let a = Technical::new(&meta, 500, 1400, 1.);
        assert_eq!(
            (a.aspect.as_deref(), a.started_midway),
            (Some("4:3"), false)
        );
        let header = |t| SessionHeader::new(parse(json!({})).unwrap(), t, "ja");
        let (a, b) = (header(a), header(Technical::new(&meta, 500, 9000, 2.)));
        let changed = [
            "playback.rate",
            "playback.start_ms",
            "playback.started_midway",
        ];
        let mut found = a.differences(&b);
        found.sort();
        assert_eq!(found, changed);
        assert!(a.differences(&a).is_empty());
        assert_eq!(Technical::new(&json!({}), 0, 0, 1.).aspect, None);
    }
}
