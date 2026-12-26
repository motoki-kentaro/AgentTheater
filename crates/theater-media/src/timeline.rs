//! The clock shared by browser, video and audio is the container PTS.
//!
//! Chromium reports it as `currentTime` without moving the first stream to zero, so nothing
//! is shifted here either. Files for which that is not certain are refused.
use super::{Error::Unsupported, File, Result, Value};
use std::os::unix::fs::FileExt;
use theater_domain::MediaMs;

/// Where a stream has content. Outside of it there is nothing, which is not silence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: MediaMs,
    /// Absent when the container does not declare a duration.
    pub end: Option<MediaMs>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    pub video: Span,
    pub audio: Vec<Span>,
}
impl Span {
    fn parse(stream: &Value) -> Result<Self> {
        let hz: u128 = stream["time_base"]
            .as_str()
            .and_then(|s| s.strip_prefix("1/"))
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&v| v > 0)
            .ok_or(Unsupported)?
            .into();
        // A negative or missing start has no defined place on the browser clock.
        let start = stream["start_pts"].as_u64().ok_or(Unsupported)?;
        let ms = |v: u128| u64::try_from(v).map(MediaMs).map_err(|_| Unsupported);
        let end = stream["duration_ts"]
            .as_u64()
            .map(|n| ms(((u128::from(start) + u128::from(n)) * 1000).div_ceil(hz)))
            .transpose()?;
        Ok(Self {
            start: ms(u128::from(start) * 1000 / hz)?,
            end,
        })
    }
    pub fn over(&self, time: MediaMs) -> bool {
        self.end.is_some_and(|end| time >= end)
    }
}
impl Timeline {
    pub(super) fn new(video: &Value, audio: &[Value]) -> Result<Self> {
        Ok(Self {
            video: Span::parse(video)?,
            audio: audio.iter().map(Span::parse).collect::<Result<_>>()?,
        })
    }
    /// The first content of any stream.
    pub fn start(&self) -> MediaMs {
        let audio = self.audio.iter().map(|s| s.start);
        audio.fold(self.video.start, MediaMs::min)
    }
    pub fn end(&self) -> Option<MediaMs> {
        let audio = self.audio.iter().map(|s| s.end);
        audio.fold(self.video.end, |a, b| Some(a?.max(b?)))
    }
}

/// One optional delay followed by one normal-speed segment keeps PTS and picture in a fixed
/// relation. Players disagree about anything beyond that.
pub(super) fn check_edits(file: &File) -> Result<()> {
    let size = file.metadata().map_err(|_| Unsupported)?.len();
    let mut found = 0;
    boxes(file, 0, size, &mut 0, &mut |kind, at, end, visit| {
        match kind {
            b"moov" => found += 1,
            b"trak" | b"edts" => {}
            b"elst" => return edits(file, at, end),
            _ => return Ok(()),
        }
        visit(at, end)
    })?;
    (found == 1).then_some(()).ok_or(Unsupported)
}
type Visit<'a> = &'a mut dyn FnMut(u64, u64) -> Result<()>;
type Handler<'a> = &'a mut dyn FnMut(&[u8; 4], u64, u64, Visit) -> Result<()>;
fn boxes(file: &File, mut at: u64, end: u64, count: &mut u32, f: Handler) -> Result<()> {
    while at < end {
        *count += 1;
        let mut head = [0; 16];
        let short = end - at < 16;
        let n = if short { 8 } else { 16 };
        if *count > 100_000 || end - at < 8 {
            return Err(Unsupported);
        }
        file.read_exact_at(&mut head[..n], at)
            .map_err(|_| Unsupported)?;
        let [a, b, c, d, k @ .., _, _, _, _, _, _, _, _] = head;
        let (body, len) = match u32::from_be_bytes([a, b, c, d]) {
            0 => (8, end - at),
            1 if !short => {
                let [.., a, b, c, d, e, f, g, h] = head;
                (16, u64::from_be_bytes([a, b, c, d, e, f, g, h]))
            }
            len => (8, u64::from(len)),
        };
        if len < body || len > end - at {
            return Err(Unsupported);
        }
        let mut inner = Vec::new();
        f(&k, at + body, at + len, &mut |a, b| {
            inner.push((a, b));
            Ok(())
        })?;
        for (a, b) in inner {
            boxes(file, a, b, count, f)?;
        }
        at += len;
    }
    Ok(())
}
fn edits(file: &File, at: u64, end: u64) -> Result<()> {
    let mut data = [0; 8 + 3 * 20];
    let n = usize::try_from(end - at)
        .unwrap_or(usize::MAX)
        .min(data.len());
    file.read_exact_at(&mut data[..n], at)
        .map_err(|_| Unsupported)?;
    let number = |at: usize, len: usize| -> Result<i64> {
        let bytes = data[..n].get(at..at + len).ok_or(Unsupported)?;
        let first = if bytes[0] & 0x80 == 0 { 0 } else { -1 };
        Ok(bytes.iter().fold(first, |v, b| v << 8 | i64::from(*b)))
    };
    let wide = match data[0] {
        0 => 4,
        1 => 8,
        _ => return Err(Unsupported),
    };
    let count = number(4, 4)?;
    if !(0..=2).contains(&count) {
        return Err(Unsupported);
    }
    for i in 0..count as usize {
        let entry = 8 + i * (2 * wide + 4);
        let start = number(entry + wide, wide)?;
        let rate = number(entry + 2 * wide, 4)?;
        let delay = start == -1 && i + 1 < count as usize;
        if rate != 0x1_0000 || !(delay || (start >= 0 && i + 1 == count as usize)) {
            return Err(Unsupported);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, io::Write};

    fn stream(tb: &str, start: i64, len: i64) -> Value {
        json!({"time_base":tb,"start_pts":start,"duration_ts":len})
    }
    #[test]
    fn spans_round_outwards_and_keep_their_origins() {
        let t = Timeline::new(
            &stream("1/30000", 60_001, 1001),
            &[stream("1/48000", 58_224, 241_024), stream("1/1000", 0, 1)],
        )
        .unwrap();
        assert_eq!(t.video.start, MediaMs(2000));
        assert_eq!(t.video.end, Some(MediaMs(2034)));
        assert_eq!(t.audio[0].start, MediaMs(1213));
        assert_eq!(t.start(), MediaMs(0));
        assert_eq!(t.end(), Some(MediaMs(6235)));
        assert!(!t.video.over(MediaMs(2033)) && t.video.over(MediaMs(2034)));
        for bad in [
            stream("1/1000", -1, 10),
            stream("1001/30000", 0, 10),
            stream("1/0", 0, 10),
            json!({"time_base":"1/1000"}),
        ] {
            assert!(Timeline::new(&bad, &[]).is_err());
        }
    }

    fn mp4(edits: &[(i32, i32)]) -> Vec<u8> {
        let atom = |kind: &[u8], body: Vec<u8>| {
            let mut out = (body.len() as u32 + 8).to_be_bytes().to_vec();
            out.extend(kind);
            out.extend(body);
            out
        };
        let mut list = vec![0; 4];
        list.extend((edits.len() as u32).to_be_bytes());
        for (start, rate) in edits {
            list.extend(500u32.to_be_bytes());
            list.extend(start.to_be_bytes());
            list.extend(rate.to_be_bytes());
        }
        let trak = atom(b"trak", atom(b"edts", atom(b"elst", list)));
        let mut out = atom(b"ftyp", vec![0; 8]);
        out.extend(atom(b"moov", [atom(b"mvhd", vec![0; 20]), trak].concat()));
        out
    }
    fn check(data: &[u8]) -> Result<()> {
        let path = std::env::temp_dir().join(crate::opaque::<16>().unwrap());
        fs::File::create(&path).unwrap().write_all(data).unwrap();
        let file = File::open(&path).unwrap();
        fs::remove_file(path).unwrap();
        check_edits(&file)
    }
    #[test]
    fn only_a_delay_and_one_segment() {
        const ONE: i32 = 0x1_0000;
        for good in [
            &[][..],
            &[(0, ONE)],
            &[(1024, ONE)],
            &[(-1, ONE), (2048, ONE)],
        ] {
            assert!(check(&mp4(good)).is_ok(), "{good:?}");
        }
        for bad in [
            &[(0, ONE), (5000, ONE)][..],
            &[(-1, ONE)],
            &[(0, ONE), (-1, ONE)],
            &[(-1, ONE), (-1, ONE), (0, ONE)],
            &[(0, 2 * ONE)],
            &[(0, 0)],
        ] {
            assert!(check(&mp4(bad)).is_err(), "{bad:?}");
        }
        let whole = mp4(&[(0, ONE)]);
        for n in 1..whole.len() {
            // Only a cut between the top-level boxes leaves well-formed data, without moov.
            assert!(check(&whole[..n]).is_err(), "{n}");
        }
    }
}
