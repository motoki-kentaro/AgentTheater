//! FFmpeg only. No models, no archived media.
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::{fs, path::PathBuf, process::Command, time::Duration};
use theater_domain::{Epoch, Generation, MediaId, MediaMs, Scope, SessionId};
use theater_media::{
    Library,
    audio::{CHUNK, Config, Error, OUTPUT_CAPACITY},
    opaque,
};
use tokio::time::{sleep, timeout};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
/// Video starts at 0 and tone 0 at 0.5 s. Tone 1 has a different rate and pitch.
async fn fixture(filter: &str) -> (Fixture, Library, Scope) {
    let dir = std::env::temp_dir().join(opaque::<16>().unwrap());
    fs::create_dir(&dir).unwrap();
    let temp = Fixture(dir.clone());
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"]);
    cmd.args(["color=black:size=64x36:rate=10:duration=6", "-f", "lavfi"]);
    cmd.args(["-i", "sine=400:r=48000:d=5", "-f", "lavfi"]);
    cmd.args(["-i", "sine=1000:r=44100:d=6", "-filter_complex", filter]);
    cmd.args(["-map", "0:v", "-map", "[a]", "-map", "2:a"]);
    cmd.args(["-c:v", "libx264", "-threads", "1", "-g", "10", "-c:a"]);
    cmd.arg("aac").arg(dir.join("fixture.mp4"));
    assert!(cmd.status().unwrap().success());
    let lib = Library::new(&dir).unwrap();
    let meta = lib.select("fixture.mp4".into()).await.unwrap();
    assert_eq!(meta["audio_tracks"], 2);
    let scope = Scope {
        media: MediaId::new(meta["media_id"].as_str().unwrap()).unwrap(),
        session: SessionId::new("s").unwrap(),
        epoch: Epoch(0),
        generation: Generation(0),
    };
    (temp, lib, scope)
}
const PLAIN: &str = "[1:a]asetpts=PTS+0.5/TB[a]";
fn config() -> Config {
    Config {
        track: 0,
        start: MediaMs(0),
        through: MediaMs(60_000),
        stall: Duration::from_secs(5),
    }
}
fn gone(pid: u32) {
    assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
    assert!(test_kill_process_group(Pid::from_raw(pid as i32).unwrap()).is_err());
}
fn crossings(x: &[f32]) -> usize {
    x.windows(2).filter(|w| w[0] < 0. && w[1] >= 0.).count()
}

#[tokio::test]
async fn timing_tracks_window_and_restart() {
    let (_tmp, lib, scope) = fixture(PLAIN).await;
    let mut job = lib
        .audio(
            scope.clone(),
            Config {
                through: MediaMs(1000),
                ..config()
            },
        )
        .await
        .unwrap();
    let window = job.window();
    let first = job.next().await.unwrap();
    // The audio clock keeps its own origin instead of being shifted to zero.
    // FFmpeg keeps the encoder priming in front, so the tone itself must begin at 0.5 s.
    let source = job.source().clone();
    assert_eq!(first.start, source.start_pts.unwrap() as u64 / 3);
    let onset = first.samples.iter().position(|x| x.abs() > 0.02).unwrap() as u64;
    assert!((first.start + onset).abs_diff(8000) <= 32, "{onset}");
    let mut end = first.end();
    while let Ok(chunk) = timeout(Duration::from_millis(400), job.next()).await {
        let chunk = chunk.unwrap();
        assert_eq!((chunk.start, chunk.samples.len()), (end, CHUNK));
        end = chunk.end();
    }
    assert!(end <= 16_000, "{end}");
    assert!(window.advance(MediaMs(999)).is_err());
    window.advance(MediaMs(60_000)).unwrap();
    let mut tone = vec![];
    while let Some(chunk) = job.next().await {
        assert_eq!(chunk.start, end);
        end = chunk.end();
        tone.extend(chunk.samples);
    }
    let origin = first.start;
    let eof = job.finish().await.unwrap().outcome.unwrap();
    assert_eq!((eof.first, eof.end), (origin, end));
    assert!(end.abs_diff(88_000) < 2000, "{end}");
    assert!(crossings(&tone[..16_000]).abs_diff(400) <= 1);

    // Restart lands on the exact sample of the same clock and picks the other track.
    let mut job = lib
        .audio(
            scope.clone(),
            Config {
                track: 1,
                start: MediaMs(3210),
                ..config()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        (job.source().stream_index, job.source().ticks_per_second),
        (2, 44_100)
    );
    let first = job.next().await.unwrap();
    assert_eq!(first.start, 51_360);
    let mut tone = first.samples;
    while tone.len() < 16_000 {
        tone.extend(job.next().await.unwrap().samples);
    }
    assert!(crossings(&tone[..16_000]).abs_diff(1000) <= 1);
    job.cancel();
    assert!(matches!(
        job.finish().await.unwrap().outcome,
        Err(Error::Cancelled)
    ));
    let missing = Config {
        track: 2,
        ..config()
    };
    assert!(matches!(lib.audio(scope, missing).await, Err(Error::Track)));
}

#[tokio::test]
async fn a_gap_is_not_silence() {
    let (_tmp, lib, scope) = fixture("[1:a]asetpts=PTS+if(gte(T\\,2)\\,0.7/TB\\,0)[a]").await;
    let mut job = lib.audio(scope, config()).await.unwrap();
    let mut end = 0;
    while let Some(chunk) = job.next().await {
        end = chunk.end();
    }
    let report = job.finish().await.unwrap();
    assert!(
        matches!(report.outcome, Err(Error::Timing)),
        "{:?}",
        report.outcome
    );
    assert!(end <= 34_000, "{end}");
}

#[tokio::test]
async fn full_queue_cancel_and_failures() {
    let (tmp, lib, scope) = fixture(PLAIN).await;
    for _ in 0..5 {
        let mut job = lib.audio(scope.clone(), config()).await.unwrap();
        let pid = job.pid();
        assert!(job.next().await.is_some());
        timeout(Duration::from_secs(5), async {
            while job.queued() < OUTPUT_CAPACITY {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        sleep(Duration::from_millis(50)).await;
        assert_eq!(job.queued(), OUTPUT_CAPACITY);
        job.cancel();
        let report = timeout(Duration::from_secs(3), job.finish())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(report.outcome, Err(Error::Cancelled)));
        gone(pid);
    }
    for (signal, stall) in [(Signal::KILL, 5000), (Signal::STOP, 200)] {
        let mut job = lib
            .audio(
                scope.clone(),
                Config {
                    stall: Duration::from_millis(stall),
                    ..config()
                },
            )
            .await
            .unwrap();
        let pid = job.pid();
        kill_process_group(Pid::from_raw(pid as i32).unwrap(), signal).unwrap();
        while job.next().await.is_some() {}
        let outcome = job.finish().await.unwrap().outcome;
        if signal == Signal::KILL {
            assert!(matches!(outcome, Err(Error::Exit(_))), "{outcome:?}");
        } else {
            assert!(matches!(outcome, Err(Error::Timeout)), "{outcome:?}");
        }
        gone(pid);
    }
    fs::write(tmp.0.join("fixture.mp4"), b"replaced").unwrap();
    assert!(matches!(
        lib.audio(scope, config()).await,
        Err(Error::Media)
    ));
    drop(lib);
    let leaked = fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|e| fs::read_link(e.path()).ok())
        .any(|p| p.starts_with(&tmp.0));
    assert!(!leaked);
}
