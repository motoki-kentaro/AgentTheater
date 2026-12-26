use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::{fs, path::PathBuf, process::Command, time::Duration};
use theater_domain::{Epoch, Generation, MediaId, MediaMs, Scope, Session, SessionId};
use theater_media::{
    Library, opaque,
    visual::{Backend, Config, DEVICE, Error, OUTPUT_CAPACITY},
};
use tokio::time::{sleep, timeout};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
async fn fixture() -> (Fixture, Library, Scope) {
    let dir = std::env::temp_dir().join(opaque::<16>().unwrap());
    fs::create_dir(&dir).unwrap();
    let temp = Fixture(dir.clone());
    let status = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "color=black:size=160x90:rate=20:duration=3",
            "-vf",
            "setpts=PTS+if(gte(N\\,10)\\,4\\,0)+40",
            "-fps_mode",
            "passthrough",
            "-video_track_timescale",
            "1000",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-g",
            "10",
        ])
        .arg(dir.join("fixture.mp4"))
        .status()
        .unwrap();
    assert!(status.success());
    let lib = Library::new(&dir).unwrap();
    let meta = lib.select("fixture.mp4".into()).await.unwrap();
    let scope = Scope {
        media: MediaId::new(meta["media_id"].as_str().unwrap()).unwrap(),
        session: SessionId::new("s").unwrap(),
        epoch: Epoch(0),
        generation: Generation(0),
    };
    (temp, lib, scope)
}
fn config() -> Config {
    Config {
        backend: Backend::Cpu,
        device: DEVICE.into(),
        start: MediaMs(0),
        through: MediaMs(6000),
        stall: Duration::from_secs(5),
    }
}
fn gone(pid: u32) {
    assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
    assert!(test_kill_process_group(Pid::from_raw(pid as i32).unwrap()).is_err());
}

#[tokio::test]
async fn vfr_window_scope_and_eof() {
    let (_tmp, lib, mut scope) = fixture().await;
    let mut session = Session::new(scope.clone());
    let mut job = lib
        .visual(
            scope.clone(),
            Config {
                through: MediaMs(2000),
                ..config()
            },
        )
        .await
        .unwrap();
    let first = job.next().await.unwrap();
    let old = first.selected.unwrap().event;
    assert_eq!(old.dependency.from, MediaMs(2000));
    assert_eq!(first.pts, 2000);
    assert!(
        timeout(Duration::from_millis(150), job.next())
            .await
            .is_err()
    );
    assert!(job.advance(MediaMs(1999)).is_err());
    job.advance(MediaMs(6000)).unwrap();
    let mut pts = vec![first.pts];
    while let Some(u) = job.next().await {
        assert!(u.selected.is_none());
        assert_eq!(u.scope, scope);
        assert_eq!(u.watermark.0, u.pts as u64);
        pts.push(u.pts);
    }
    assert_eq!(&pts[9..12], &[2450, 2700, 2750]);
    let eof = job.finish().await.unwrap().outcome.unwrap();
    assert_eq!((eof.frames, eof.watermark), (60, MediaMs(5150)));
    session.restart_analysis(Generation(1)).unwrap();
    assert!(session.register(old.clone()).is_err());
    session.seek(Epoch(1)).unwrap();
    assert!(session.register(old).is_err());
    scope.generation = Generation(1);
    scope.epoch = Epoch(1);
    let mut second = lib
        .visual(
            scope.clone(),
            Config {
                start: MediaMs(3000),
                ..config()
            },
        )
        .await
        .unwrap();
    let u = second.next().await.unwrap();
    let s = u.selected.unwrap();
    assert_eq!(u.pts, 3000);
    assert_eq!(s.event.scope, scope);
    assert_eq!(s.event.dependency.from, MediaMs(3000));
    assert_eq!(s.reason, "initial");
    session.register(s.event).unwrap();
    second.cancel();
    assert!(matches!(
        second.finish().await.unwrap().outcome,
        Err(Error::Cancelled)
    ));
}

#[tokio::test]
async fn repeated_cancel_full_queue_and_failure() {
    let (tmp, lib, scope) = fixture().await;
    for _ in 0..5 {
        let mut job = lib.visual(scope.clone(), config()).await.unwrap();
        let pid = job.pid();
        assert!(job.next().await.is_some());
        timeout(Duration::from_secs(5), async {
            while job.queued() < OUTPUT_CAPACITY {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        sleep(Duration::from_millis(100)).await;
        assert_eq!(job.queued(), OUTPUT_CAPACITY);
        job.cancel();
        let result = timeout(Duration::from_secs(3), job.finish())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result.outcome, Err(Error::Cancelled)));
        gone(pid);
    }
    let mut job = lib.visual(scope.clone(), config()).await.unwrap();
    let pid = job.pid();
    kill_process_group(Pid::from_raw(pid as i32).unwrap(), Signal::KILL).unwrap();
    while job.next().await.is_some() {}
    assert!(matches!(
        job.finish().await.unwrap().outcome,
        Err(Error::Exit(_))
    ));
    gone(pid);
    let mut job = lib
        .visual(
            scope.clone(),
            Config {
                stall: Duration::from_millis(150),
                ..config()
            },
        )
        .await
        .unwrap();
    let pid = job.pid();
    kill_process_group(Pid::from_raw(pid as i32).unwrap(), Signal::STOP).unwrap();
    while job.next().await.is_some() {}
    assert!(matches!(
        job.finish().await.unwrap().outcome,
        Err(Error::Timeout)
    ));
    gone(pid);
    fs::write(tmp.0.join("fixture.mp4"), b"bad input").unwrap();
    assert!(lib.select("fixture.mp4".into()).await.is_err());
    assert!(matches!(
        lib.visual(scope, config()).await,
        Err(Error::Media)
    ));
    // Library intentionally holds the root directory FD for its entire lifetime.
    drop(lib);
    let leaked = fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .filter_map(|e| fs::read_link(e.path()).ok())
        .any(|p| p.starts_with(&tmp.0));
    assert!(!leaked);
}
