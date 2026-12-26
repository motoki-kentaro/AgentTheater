//! A viewer without a browser, for tests in real time. Not every test uses all of it.
#![allow(dead_code)]
use super::*;
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use theater_core::{
    audio, delivery,
    governor::{self, Probe, Sample},
    joint::{Candidate, Refusal, Settings, State, Status, Theater, TrackState},
};
use theater_domain::Content;
use theater_media::{Library, visual::Backend};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::sleep,
};

/// The load of this machine must not decide what these tests see.
pub fn calm() -> Sample {
    Sample {
        cpu: Some(0.1),
        load: Some(0.1),
        memory_kib: Some(20_000_000),
        celsius: Some(50.),
        gpu: None,
        services: vec![],
    }
}
pub fn host(f: impl Fn() -> Sample + Send + Sync + 'static) -> Probe {
    Probe(Arc::new(f))
}
pub fn settings(program: &str) -> Settings {
    let args = ["--exact", program, "--ignored", "--nocapture"].map(Into::into);
    let worker = audio::Settings::new(std::env::current_exe().unwrap(), args.to_vec());
    let mut governor = governor::Settings::new(host(calm));
    governor.every = Duration::from_millis(100);
    Settings {
        governor,
        backend: Backend::Cpu,
        check: Duration::from_millis(100),
        ..Settings::new(worker)
    }
}
pub struct Viewer {
    /// The latest position on its way to the server, which never knows more.
    pub shown: Arc<AtomicU64>,
    /// Address of the HTTP side, for the tests that use it.
    pub host: String,
    server: tokio::task::JoinHandle<()>,
    pub theater: Theater,
    pub session: String,
    pub media: String,
    pub dir: Fixture,
    pub seq: u64,
    pub epoch: u64,
    pub paused: bool,
    /// Position in milliseconds.
    pub at: u64,
    pub rate: u64,
    pub duration: u64,
    pub zero: Instant,
    /// Everything in front of this was shown to the viewer in this epoch.
    pub from: u64,
}
impl Viewer {
    pub async fn new(fixture: Fixture, s: Settings) -> Self {
        Self::with(fixture, s, delivery::Settings::default()).await
    }
    pub async fn with(fixture: Fixture, s: Settings, delivery: delivery::Settings) -> Self {
        let library = Library::new(&fixture.dir).unwrap();
        let meta = library.select("fixture.mp4".into()).await.unwrap();
        let media: String = meta["media_id"].as_str().unwrap().into();
        let duration = meta["duration_ms"].as_u64().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let (router, theater) =
            theater_core::router_with_delivery(library, host.clone(), s, delivery).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let session = theater.open(&media).await.unwrap();
        Self {
            shown: Arc::default(),
            host,
            server,
            theater,
            session,
            media,
            dir: fixture,
            seq: 0,
            epoch: 0,
            paused: false,
            at: 0,
            rate: 1,
            duration,
            zero: Instant::now(),
            from: 0,
        }
    }
    pub async fn send(&mut self, event: &str) {
        self.seq += 1;
        match event {
            "pause" | "ended" => self.paused = true,
            "play" | "playing" => self.paused = false,
            _ => {}
        }
        let packet = json!({
            "session_id": self.session, "media_id": self.media,
            "sequence_number": self.seq, "playback_epoch": self.epoch,
            "event_type": event, "current_time_ms": self.at,
            "duration_ms": self.duration, "playback_rate": self.rate,
            "paused": self.paused || matches!(event, "pause" | "ended" | "loaded"),
            "seeking": event == "seeking",
            "client_monotonic_time_ms": self.zero.elapsed().as_millis() as u64,
            "played_from_ms": 0,
        });
        self.shown.store(self.at, Ordering::SeqCst);
        self.theater.playback(&self.session, packet).await.unwrap();
    }
    /// Runs forward to `to` in real time multiplied by the rate, checking everything that
    /// becomes public on the way.
    pub async fn play(&mut self, to: u64) -> Status {
        self.send("playing").await;
        while self.at < to {
            let before = Instant::now();
            sleep(Duration::from_millis(100)).await;
            let gone = before.elapsed().as_millis() as u64 * self.rate;
            self.at = (self.at + gone).min(to);
            let end = self.at == self.duration;
            self.send(if end { "ended" } else { "heartbeat" }).await;
            self.verify().await;
        }
        self.status().await
    }
    /// The end. The last 500 ms of real time stay closed.
    pub async fn completed(&mut self) -> Status {
        let s = self.until(|s| s.state == State::Completed).await;
        assert!(s.released.unwrap().0 <= self.at.saturating_sub(500 * self.rate));
        s
    }
    pub async fn verify(&self) -> Vec<Candidate> {
        let list = self.candidates().await;
        for c in &list {
            let d = c.event.dependency;
            assert!(d.required_until.0 <= self.at, "{d:?} at {}", self.at);
            assert!(d.from.0 >= self.from, "{d:?} from {}", self.from);
            assert_eq!(c.event.scope.epoch.0, self.epoch);
            assert!(!matches!(
                &c.event.content,
                Content::Speech {
                    provisional: true,
                    ..
                }
            ));
        }
        let s = self.status().await;
        let open = s.released.unwrap();
        assert!(open.0 <= self.at);
        assert!(
            list.iter()
                .all(|c| c.event.dependency.required_until <= open)
        );
        assert!(s.limit.0 <= (self.at + 15_000).max(15_000));
        list
    }
    pub async fn seeking(&mut self, to: u64) {
        self.epoch += 1;
        self.at = to;
        self.from = to;
        self.send("seeking").await;
    }
    pub async fn seek(&mut self, to: u64) {
        self.seeking(to).await;
        self.send("seeked").await;
    }
    pub async fn status(&self) -> Status {
        self.theater.status(&self.session).await.unwrap()
    }
    pub async fn candidates(&self) -> Vec<Candidate> {
        match self.theater.candidates(&self.session).await {
            Ok(list) => list,
            Err(e) => panic!("{e}"),
        }
    }
    pub async fn start(&mut self) -> std::result::Result<(), Refusal> {
        self.from = self.at;
        self.theater.start(&self.session, 0).await
    }
    /// Keeps the connection alive without moving until `f` holds.
    pub async fn until(&mut self, f: impl Fn(&Status) -> bool) -> Status {
        let now = Instant::now();
        loop {
            let s = self.status().await;
            if f(&s) {
                return s;
            }
            assert!(now.elapsed() < Duration::from_secs(30), "{s:?}");
            self.send("heartbeat").await;
            sleep(Duration::from_millis(50)).await;
        }
    }
    /// Pauses and waits for the analysis, which must not depend on the speed of this machine.
    pub async fn caught_up(&mut self) -> Status {
        let at = self.at;
        self.send("pause").await;
        let done = |t: &TrackState| {
            matches!(
                t,
                TrackState::Absent | TrackState::Ended | TrackState::Failed(_)
            ) || examined(t) > at
        };
        self.until(|s| s.state != State::Active || done(&s.video) && done(&s.audio))
            .await
    }
}
pub fn examined(t: &TrackState) -> u64 {
    match t {
        TrackState::Running {
            examined: Some(t), ..
        } => t.0,
        _ => 0,
    }
}
/// Speech of one second every four seconds: 1..2, 5..6, ...
pub const WORDS: &str = "0.5*sin(2500*t)*between(mod(t\\,4)\\,1\\,2)";

impl Drop for Viewer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// One HTTP request, the way a browser on the same host makes it.
pub async fn request(host: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut socket = TcpStream::connect(host).await.unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    let mut all = String::new();
    socket.read_to_string(&mut all).await.unwrap();
    let (head, body) = all.split_once("\r\n\r\n").unwrap();
    let code = head[9..12].parse().unwrap();
    (code, serde_json::from_str(body).unwrap_or(Value::Null))
}
