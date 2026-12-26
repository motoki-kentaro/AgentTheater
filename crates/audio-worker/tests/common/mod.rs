#![allow(dead_code)]
use audio_worker::{
    Failure, Result,
    engine::{Asr, Text, Vad},
};
use std::{fs, path::PathBuf, process::Command};
use theater_domain::{Epoch, Generation, MediaId, Scope, SessionId};
use theater_media::{Library, opaque};

/// Loud samples are speech.
pub struct LoudVad;
impl Vad for LoudVad {
    fn reset(&mut self) {}
    fn probability(&mut self, block: &[f32]) -> Result<f32> {
        Ok(f32::from(u8::from(block.iter().any(|x| x.abs() > 0.05))))
    }
}
/// Names the utterance after its length.
pub struct LengthAsr;
impl Asr for LengthAsr {
    fn recognize(&mut self, samples: &[f32]) -> Result<Text> {
        Ok(Text {
            text: format!("n{}", samples.len()),
            tokens: vec!["n".into(), "x".into()],
            seconds: vec![0., 0.08],
        })
    }
}
pub struct FailAsr;
impl Asr for FailAsr {
    fn recognize(&mut self, _: &[f32]) -> Result<Text> {
        Err(Failure("broken".into()))
    }
}

pub fn scope(media: &str, epoch: u64, generation: u64) -> Scope {
    Scope {
        media: MediaId::new(media).unwrap(),
        session: SessionId::new("s").unwrap(),
        epoch: Epoch(epoch),
        generation: Generation(generation),
    }
}

pub struct Fixture {
    pub dir: PathBuf,
    pub library: Library,
    pub media: String,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}
/// `sound` is an aevalsrc expression, starting 0.5 s after the video.
pub async fn fixture(sound: &str, seconds: u32) -> Fixture {
    custom(
        (0., f64::from(seconds)),
        Some((0.5, f64::from(seconds))),
        sound,
        "",
    )
    .await
}
/// Start and length of video and audio in seconds. The picture flips every four seconds.
pub async fn custom(
    video: (f64, f64),
    audio: Option<(f64, f64)>,
    sound: &str,
    filter: &str,
) -> Fixture {
    let dir = std::env::temp_dir().join(opaque::<16>().unwrap());
    fs::create_dir(&dir).unwrap();
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-nostdin",
        "-itsoffset",
        &video.0.to_string(),
    ]);
    cmd.args(["-f", "lavfi", "-i"]);
    cmd.arg(format!(
        "color=black:size=64x36:rate=5:duration={},negate=enable='lt(mod(t\\,8)\\,4)'",
        video.1
    ));
    if let Some((start, length)) = audio {
        cmd.args(["-itsoffset", &start.to_string(), "-f", "lavfi", "-i"]);
        cmd.arg(format!("aevalsrc={sound}:s=16000:d={length}{filter}"));
    }
    cmd.args([
        "-fps_mode",
        "passthrough",
        "-c:v",
        "libx264",
        "-threads",
        "1",
    ]);
    cmd.args(["-g", "10", "-c:a", "flac"]);
    cmd.arg(dir.join("fixture.mp4"));
    assert!(cmd.status().unwrap().success());
    open(dir, "fixture.mp4").await
}
async fn open(dir: PathBuf, name: &str) -> Fixture {
    let library = Library::new(&dir).unwrap();
    let meta = library.select(name.into()).await.unwrap();
    Fixture {
        media: meta["media_id"].as_str().unwrap().into(),
        library,
        dir,
    }
}

/// Children of every thread of this process. The kernel lists them per thread.
pub fn children() -> usize {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("children")).ok())
        .map(|list| list.split_whitespace().count())
        .sum()
}

/// User and system time of this process, of its waited children and of its living children.
pub fn cpu() -> f64 {
    let read = |path: String, fields: &[usize]| -> u64 {
        let text = fs::read_to_string(path).unwrap_or_default();
        let rest: Vec<&str> = text
            .rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        fields
            .iter()
            .filter_map(|i| rest.get(*i)?.parse::<u64>().ok())
            .sum()
    };
    let mut sum = read("/proc/self/stat".into(), &[11, 12, 13, 14]);
    for pid in child_pids() {
        // The browser is not part of the server.
        let name = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        if !name.starts_with("node") {
            sum += read(format!("/proc/{pid}/stat"), &[11, 12]);
        }
    }
    sum as f64 / 100.
}
pub fn child_pids() -> Vec<String> {
    fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|l| l.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
        .collect()
}
pub fn memory() -> String {
    let rss = |pid: &str| {
        let text = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let get = |k: &str| {
            let line = text.lines().find(|l| l.starts_with(k))?;
            line.split_whitespace().nth(1)?.parse::<u64>().ok()
        };
        let name = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        format!("{} {} MB", name.trim(), get("VmRSS").unwrap_or(0) / 1024)
    };
    let mut all = vec![rss("self")];
    all.extend(
        child_pids()
            .iter()
            .map(|p| rss(p))
            .filter(|s| !s.starts_with("node")),
    );
    all.join(", ")
}
