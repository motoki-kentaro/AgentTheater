//! Real models, Chromium and the unchanged page.
//!   AT_R5_DATA=DIR_WITH_ONLY_r5a.mp4 AT_ASR=... AT_VAD=... NODE_PATH=... \
//!     cargo test --release -p audio-worker --test browser -- --ignored --nocapture
mod common;
use common::{cpu, memory};
use serde_json::Value;
use std::{fs, path::PathBuf, process::Stdio, time::Duration};
use theater_core::{
    audio,
    joint::{Candidate, Detail, Settings, State, Status, Theater, TrackState},
};
use theater_domain::Track;
use theater_media::{Library, visual::Backend};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    time::sleep,
};

struct Page {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
    theater: Theater,
    session: String,
}
impl Page {
    async fn read(&mut self) -> Value {
        let line = self.output.next_line().await.unwrap().expect("browser");
        serde_json::from_str(&line).unwrap()
    }
    async fn tell(&mut self, command: &str) -> Value {
        let line = format!("{command}\n");
        self.input.write_all(line.as_bytes()).await.unwrap();
        self.read().await
    }
    async fn status(&self) -> Status {
        self.theater.status(&self.session).await.unwrap()
    }
    /// What is public now, and never anything the browser has not reached.
    async fn verify(&mut self) -> (u64, Vec<Candidate>) {
        let list = self.theater.candidates(&self.session).await.unwrap();
        let state = self.tell("state").await;
        let at = state["at"].as_u64().unwrap();
        for c in &list {
            let until = c.event.dependency.required_until.0;
            assert!(until <= at + 1, "{until} is public at {at}");
        }
        (at, list)
    }
    async fn until(&mut self, at: u64) -> Vec<Candidate> {
        loop {
            let (now, list) = self.verify().await;
            if now >= at {
                return list;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}
fn var(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("{name} is not set"))
        .into()
}
fn speech(list: &[Candidate]) -> Vec<(u64, u64, String)> {
    let mut out = vec![];
    for c in list {
        if let Detail::Speech(u) = &c.detail {
            let d = c.event.dependency;
            out.push((d.start.0, d.end.0, u.text.clone()));
        }
    }
    out
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs models and Chromium"]
async fn chromium_and_analysis_share_one_clock() {
    let args = [
        "--model".into(),
        var("AT_ASR").into(),
        "--vad".into(),
        var("AT_VAD").into(),
        "--threads".into(),
        "2".into(),
    ];
    let worker = audio::Settings::new(env!("CARGO_BIN_EXE_audio-worker").into(), args.to_vec());
    let mut settings = Settings::new(worker);
    if std::env::var_os("AT_CPU").is_some() {
        settings.backend = Backend::Cpu;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let library = Library::new(&var("AT_R5_DATA")).unwrap();
    let (router, theater) =
        theater_core::router_with_joint(library, host.clone(), settings).unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/r5a_browser.cjs");
    let mut browser = Command::new("node")
        .args([script, &format!("http://{host}/")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut page = Page {
        input: browser.stdin.take().unwrap(),
        output: BufReader::new(browser.stdout.take().unwrap()).lines(),
        theater,
        session: String::new(),
    };
    let first = page.read().await;
    page.session = first["session"].as_str().unwrap().into();
    println!("loaded: {first}");
    // The page starts at the first PTS of the file, not at zero.
    assert_eq!(first["at"], 2000);

    page.tell("play").await;
    sleep(Duration::from_millis(700)).await;
    page.theater.start(&page.session, 0).await.unwrap();
    let from = page.status().await.watched.last().map_or(0, |w| w.start.0);
    let (zero, begun) = (cpu(), std::time::Instant::now());
    let list = page.until(11_000).await;
    let s = page.status().await;
    println!(
        "position {:?}, limit {:?}, {:?} {:?}",
        s.position, s.limit, s.video, s.audio
    );
    println!("backend {:?}, watched from {from}, {}", s.backend, memory());
    assert_eq!(s.scope.generation.0, 1);
    assert!(!speech(&list).is_empty(), "{s:?}");

    // Pause and resume in the real player must not look like lost telemetry.
    for _ in 0..3 {
        page.tell("pause").await;
        sleep(Duration::from_millis(1200)).await;
        let before = page.verify().await.1.len();
        sleep(Duration::from_millis(600)).await;
        assert_eq!(page.verify().await.1.len(), before);
        page.tell("play").await;
        sleep(Duration::from_millis(1300)).await;
    }
    let s = page.status().await;
    println!(
        "after pauses: generation {:?}, {:?}",
        s.scope.generation, s.watched
    );
    assert_eq!((s.scope.generation.0, s.counts.restarts), (1, 0));
    let used = cpu() - zero;
    println!(
        "CPU {used:.1} s in {:.1} s of joint viewing",
        begun.elapsed().as_secs_f64()
    );

    // Lost notifications: a new generation from where they return.
    page.tell("offline").await;
    sleep(Duration::from_millis(1800)).await;
    let back = page.tell("online").await["at"].as_u64().unwrap();
    page.until(back + 2500).await;
    let s = page.status().await;
    println!("after loss: {:?} {:?}", s.scope.generation, s.watched);
    assert_eq!((s.state, s.counts.restarts), (State::Active, 1));
    for c in page.verify().await.1 {
        assert!(c.event.dependency.from.0 + 700 >= back);
    }

    // First two seeks after which nobody starts the joint viewing again. While playing:
    let restarts = page.status().await.counts.restarts;
    let end = page.tell("rush 22000").await;
    println!("after rapid seeks: {end}");
    let list = page.until(25_500).await;
    let s = page.status().await;
    println!("  {:?} {:?} {:?}", s.state, s.scope, s.watched);
    assert_eq!((s.state, s.counts.restarts), (State::Active, restarts));
    assert_eq!(s.watched.len(), 1);
    assert!(s.watched[0].start.0.abs_diff(22_000) < 100);
    assert!(!list.is_empty(), "{s:?}");
    assert!(list.iter().all(|c| c.event.dependency.from.0 >= 21_900));
    // While paused, analysis goes ahead but nothing is public until playback returns.
    page.tell("pause").await;
    page.tell("seek 30000").await;
    sleep(Duration::from_millis(2500)).await;
    let list = page.verify().await.1;
    let s = page.status().await;
    println!("paused seek: {:?}, held {}, {:?}", s.state, s.held, s.video);
    assert_eq!((s.state, s.playback.as_str()), (State::Active, "pause"));
    assert!(s.held > 0 && list.is_empty() && s.watched.is_empty());
    page.tell("play").await;
    page.until(45_500).await;
    let mut last = Value::Null;
    for _ in 0..100 {
        last = page.tell("state").await;
        if page.status().await.state == State::Completed {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let s = page.status().await;
    println!("end: {last} {:?} {:?} {:?}", s.state, s.video, s.audio);
    assert_eq!(s.state, State::Completed);
    assert_eq!(
        (&s.video, &s.audio),
        (&TrackState::Ended, &TrackState::Ended)
    );
    assert_eq!(s.counts.restarts, restarts, "{s:?}");
    let list = page.verify().await.1;
    for (start, end, text) in speech(&list) {
        println!("  {start}..{end} {text}");
    }
    assert!(speech(&list).len() >= 3);
    println!("{:?}, {}", s.counts, memory());
    // A frame the analysis publishes is the frame the browser shows at that time.
    page.tell("pause").await;
    let mut compared = 0;
    for c in list
        .iter()
        .filter(|c| c.event.track() == Track::Video)
        .take(4)
    {
        let Detail::Frame { jpeg, .. } = &c.detail else {
            continue;
        };
        let at = c.event.dependency.start.0;
        let seen = page.tell(&format!("seek {}", at + 100)).await["luma"]
            .as_f64()
            .unwrap();
        let path = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
        fs::write(&path, &**jpeg).unwrap();
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-i"]).arg(&path);
        cmd.args([
            "-vf",
            "crop=1:1:320:180,format=rgb24",
            "-f",
            "rawvideo",
            "-",
        ]);
        let out = cmd.output().await.unwrap().stdout;
        fs::remove_file(path).unwrap();
        println!("frame at {at}: browser {seen}, analysis {}", out[0]);
        // Neighbouring frames differ by 8.
        assert!((seen - f64::from(out[0])).abs() < 4.);
        compared += 1;
    }
    assert!(compared >= 3);
    drop(page);
    let _ = browser.wait().await;
}
