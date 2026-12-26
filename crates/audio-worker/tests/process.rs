//! Core against worker processes with fake models. The processes are this test binary:
//! each `fake_*` test below is one program and does nothing in a normal test run.
mod common;
use audio_worker::{
    Result,
    engine::{Asr, Text},
    serve::{End, serve},
};
use common::*;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::{
    io::Write,
    os::{fd::AsFd, unix::net::UnixStream},
    path::PathBuf,
    time::{Duration, Instant},
};
use theater_core::audio::*;
use theater_domain::{Content, MediaMs, Observed, Scope, Session, Track};
use theater_ipc::{Command, FaultKind, Positions, Reply, Utterance, VERSION, WINDOW};
use theater_media::audio::{Config, Stream};
use tokio::time::{sleep, timeout};

fn socket() -> Option<UnixStream> {
    let s = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().ok()?);
    s.peer_addr().is_ok().then_some(s)
}
fn run<A: Asr + Send + 'static>(asr: A) {
    let Some(socket) = socket() else { return };
    let end = serve(socket, || Ok((LoudVad, asr)));
    std::process::exit(i32::from(end != End::Shutdown));
}
#[test]
#[ignore = "program"]
fn fake_normal() {
    run(LengthAsr)
}
#[test]
#[ignore = "program"]
fn fake_failing() {
    run(FailAsr)
}
struct SlowAsr(u64);
impl Asr for SlowAsr {
    fn recognize(&mut self, x: &[f32]) -> Result<Text> {
        std::thread::sleep(Duration::from_millis(self.0));
        LengthAsr.recognize(x)
    }
}
#[test]
#[ignore = "program"]
fn fake_slow() {
    run(SlowAsr(1500))
}
#[test]
#[ignore = "program"]
fn fake_hung() {
    run(SlowAsr(600_000))
}
struct CrashAsr;
impl Asr for CrashAsr {
    fn recognize(&mut self, _: &[f32]) -> Result<Text> {
        eprintln!("native failure");
        std::process::abort()
    }
}
#[test]
#[ignore = "program"]
fn fake_crash() {
    audio_worker::no_core_dump();
    run(CrashAsr)
}
#[test]
#[ignore = "program"]
fn fake_unloadable() {
    if let Some(s) = socket() {
        serve(s, || {
            Err::<(LoudVad, LengthAsr), _>(audio_worker::Failure("no model".into()))
        });
        std::process::exit(1);
    }
}
#[test]
#[ignore = "program"]
fn fake_mute() {
    if socket().is_some() {
        std::thread::sleep(Duration::from_secs(600));
    }
}
/// Answers the handshake and the first Start, then sends whatever `f` returns.
fn liar(f: impl Fn(Scope, u64) -> Vec<Vec<u8>>) {
    let Some(mut s) = socket() else { return };
    let ready = Reply::Ready {
        version: VERSION,
        load_ms: 0,
    };
    while let Ok(Some((kind, data))) = theater_ipc::read(&mut s) {
        match Command::decode(kind, &data).unwrap() {
            Command::Hello { .. } => s.write_all(&ready.encode().unwrap()).unwrap(),
            Command::Start { scope, origin } => {
                for bytes in f(scope, origin) {
                    let _ = s.write_all(&bytes);
                }
                std::thread::sleep(Duration::from_secs(600));
            }
            _ => {}
        }
    }
}
fn progress(scope: Scope, origin: u64, mark: Option<u64>) -> Vec<u8> {
    Reply::Progress {
        scope,
        positions: Positions {
            received: origin,
            vad: origin,
            open: None,
            recognized: origin,
            watermark: mark,
        },
        credit: origin + WINDOW,
    }
    .encode()
    .unwrap()
}
#[test]
#[ignore = "program"]
fn fake_other_scope() {
    liar(|mut scope, at| {
        scope.generation.0 += 1;
        vec![progress(scope, at, None)]
    })
}
#[test]
#[ignore = "program"]
fn fake_early_watermark() {
    liar(|scope, at| vec![progress(scope, at, Some(at + 1))])
}
#[test]
#[ignore = "program"]
fn fake_oversize() {
    liar(|_, _| vec![vec![255, 255, 255, 255, 1]])
}
#[test]
#[ignore = "program"]
fn fake_early_speech() {
    liar(|scope, at| {
        let utterance = Utterance {
            from: at,
            start: at,
            end: at + 160_000,
            ready: at + 160_000,
            provisional: false,
            text: "未来".into(),
            tokens: vec!["未来".into()],
            token_ms: vec![at.div_ceil(16)],
        };
        vec![Reply::Speech { scope, utterance }.encode().unwrap()]
    })
}

fn settings(program: &str) -> Settings {
    let args = ["--exact", program, "--ignored", "--nocapture"];
    Settings {
        ready: Duration::from_secs(5),
        respond: Duration::from_secs(1),
        inference: Duration::from_secs(5),
        stop: Duration::from_secs(1),
        ..Settings::new(
            std::env::current_exe().unwrap(),
            args.map(Into::into).to_vec(),
        )
    }
}
async fn launch(program: &str) -> Worker {
    Worker::launch(settings(program)).await.unwrap()
}
/// Speech at 1..2 s and 3..4 s of the sound, which starts at 0.5 s.
const WORDS: &str = "0.5*sin(2500*t)*(between(t\\,1\\,2)+between(t\\,3\\,4))";
async fn source(f: &Fixture, generation: u64, start: u64) -> Stream {
    source_until(f, generation, start, 600_000).await
}
async fn source_until(f: &Fixture, generation: u64, start: u64, through: u64) -> Stream {
    let config = Config {
        track: 0,
        start: MediaMs(start),
        through: MediaMs(through),
        stall: Duration::from_secs(20),
    };
    let scope = scope(&f.media, 1, generation);
    f.library.audio(scope, config).await.unwrap()
}
async fn all(mut a: Analysis) -> (Vec<Update>, Report) {
    let mut out = vec![];
    while let Some(u) = a.next().await {
        out.push(u);
    }
    (out, a.finish().await)
}
fn gone(pid: u32) {
    assert!(!PathBuf::from(format!("/proc/{pid}")).exists(), "{pid}");
    assert!(test_kill_process_group(Pid::from_raw(pid as i32).unwrap()).is_err());
}
fn spoken(updates: &[Update]) -> Vec<&Speech> {
    let pick = |u: &'_ Update| matches!(u, Update::Speech(_));
    updates
        .iter()
        .filter(|u| pick(u))
        .map(|u| match u {
            Update::Speech(s) => s,
            _ => unreachable!(),
        })
        .collect()
}

#[tokio::test]
async fn events_reach_the_gate_and_the_worker_is_reused() {
    let f = fixture(WORDS, 6).await;
    let mut w = launch("fake_normal").await;
    let pid = w.pid();
    let mut ids = vec![];
    for (generation, start, count) in [(1, 0, 2), (2, 2800, 1), (3, 0, 2)] {
        let a = w.analyze(source(&f, generation, start).await).unwrap();
        let scope = a.scope().clone();
        let (updates, report) = all(a).await;
        let eof = report.outcome.unwrap();
        assert_eq!(report.scope, scope);
        assert_eq!((eof.first.0, eof.end.0), (start.max(500), 6500));
        assert_eq!((eof.watermark, eof.open), (Some(eof.end), None));
        let speech = spoken(&updates);
        assert_eq!(speech.len(), count);
        ids.push(speech.last().unwrap().event.id.clone());

        // Used the way the scheduler will: register speech, then report progress.
        let mut session = Session::new(scope.clone());
        let seen = Observed {
            start: eof.first,
            end: MediaMs(5100),
        };
        session.observe(&scope, seen).unwrap();
        let mut done = 0;
        for u in &updates {
            match u {
                Update::Speech(s) => {
                    let d = &s.event.dependency;
                    assert_eq!(s.event.scope, scope);
                    assert_eq!(d.from, eof.first);
                    assert!(d.start < d.end && d.end < d.required_until);
                    assert!(matches!(&s.event.content, Content::Speech { text, .. }
                        if *text == format!("n{}", s.detail.end - s.detail.start)));
                    session.register(s.event.clone()).unwrap();
                }
                Update::Progress(p) => {
                    let Some(mark) = p.watermark else { continue };
                    let mark = theater_domain::Progress::Through(mark);
                    session.report(&scope, Track::Audio, mark).unwrap();
                    done = speech
                        .iter()
                        .filter(|s| session.eligible(&s.event.id).is_some())
                        .count();
                }
                Update::Provisional(_) => panic!(),
            }
        }
        assert_eq!(done, count);
        let old = common::scope(&f.media, 1, generation - 1);
        assert!(
            session
                .report(
                    &old,
                    Track::Audio,
                    theater_domain::Progress::Through(MediaMs(9000))
                )
                .is_err()
        );
        assert_eq!(w.pid(), pid);
    }
    // The same speech has the same identity in every generation.
    assert_eq!(ids[0], ids[2]);
    let exit = w.stop().await;
    assert_eq!(exit.reason, Lost::Stopped);
    assert!(exit.status.unwrap().success());
    gone(pid);
}

#[tokio::test]
async fn cancel_and_switch_during_inference() {
    let f = fixture(WORDS, 6).await;
    let mut w = launch("fake_slow").await;
    for generation in 1..4 {
        let s = source(&f, generation, 0).await;
        let decoder = s.pid();
        let mut a = w.analyze(s).unwrap();
        while let Some(u) = a.next().await {
            // Past the first word, before its 1.5 s of inference can be over.
            if matches!(u, Update::Progress(p) if p.samples.open.is_some()) {
                break;
            }
        }
        sleep(Duration::from_millis(100)).await;
        let now = Instant::now();
        a.cancel();
        let report = a.finish().await;
        assert!(matches!(report.outcome, Err(Error::Cancelled)));
        assert!(now.elapsed() < Duration::from_millis(800));
        gone(decoder);
    }
    // Late results of the three cancelled generations must not appear here.
    let (updates, report) = all(w.analyze(source(&f, 4, 0).await).unwrap()).await;
    report.outcome.unwrap();
    assert_eq!(spoken(&updates).len(), 2);
    assert!(
        spoken(&updates)
            .iter()
            .all(|s| s.event.scope.generation.0 == 4)
    );

    // Stopping while native code runs is limited by the grace period.
    let mut a = w.analyze(source(&f, 5, 0).await).unwrap();
    a.next().await.unwrap();
    let (pid, now) = (w.pid(), Instant::now());
    let _ = w.stop().await;
    assert!(now.elapsed() < Duration::from_secs(3));
    gone(pid);
    while a.next().await.is_some() {}
    assert!(matches!(
        a.finish().await.outcome,
        Err(Error::Worker(Lost::Stopped))
    ));
}

#[tokio::test]
async fn a_slow_consumer_is_not_a_stall() {
    // Alternating words fill every queue between the worker and the consumer.
    let f = fixture("0.5*sin(2500*t)*lt(mod(t\\,1)\\,0.3)", 40).await;
    let mut w = launch("fake_normal").await;
    let (want, report) = all(w.analyze(source(&f, 1, 0).await).unwrap()).await;
    report.outcome.unwrap();
    let mut a = w.analyze(source(&f, 2, 0).await).unwrap();
    sleep(Duration::from_millis(2500)).await;
    assert_eq!(a.queued(), OUTPUT_CAPACITY);
    let mut got = vec![a.next().await.unwrap()];
    sleep(Duration::from_millis(1500)).await;
    while let Some(u) = a.next().await {
        got.push(u);
    }
    a.finish().await.outcome.unwrap();
    // Nothing was dropped on the way.
    let detail = |u: &[Update]| {
        let speech = spoken(u);
        speech.iter().map(|s| s.detail.clone()).collect::<Vec<_>>()
    };
    // The first word touches the start of the analysis and stays provisional.
    assert_eq!(detail(&want).len(), 39);
    assert_eq!(detail(&got), detail(&want));

    // Cancelling with full queues.
    let a = w.analyze(source(&f, 3, 0).await).unwrap();
    sleep(Duration::from_millis(700)).await;
    let report = timeout(Duration::from_secs(2), a.finish()).await.unwrap();
    assert!(matches!(report.outcome, Err(Error::Cancelled)));
    assert!(w.alive());
}

#[tokio::test]
async fn deliberate_pause_and_source_failure() {
    let f = fixture(WORDS, 6).await;
    let mut w = launch("fake_normal").await;
    let mut a = w.analyze(source_until(&f, 1, 0, 3000).await).unwrap();
    let mut last = 0;
    // Longer than the response limit: waiting for the viewer is not a stall.
    while let Ok(u) = timeout(Duration::from_millis(1800), a.next()).await {
        if let Some(Update::Progress(p)) = u {
            last = p.samples.received;
        }
    }
    assert!((40_000..=48_000).contains(&last), "{last}");
    assert!(w.alive());
    a.advance(MediaMs(60_000)).unwrap();
    assert!(a.advance(MediaMs(1)).is_err());
    let (updates, report) = all(a).await;
    report.outcome.unwrap();
    assert!(!updates.is_empty());

    // The decoder dies in the middle of a word: no result is invented for it. The word is
    // longer than everything the pipes can still hold at that moment.
    let long = fixture("0.5*sin(2500*t)*gt(t\\,1)", 15).await;
    let s = source_until(&long, 2, 0, 2200).await;
    let decoder = s.pid();
    let mut a = w.analyze(s).unwrap();
    while let Some(u) = a.next().await {
        if matches!(u, Update::Progress(p) if p.samples.open.is_some()) {
            break;
        }
    }
    kill_process_group(Pid::from_raw(decoder as i32).unwrap(), Signal::KILL).unwrap();
    a.advance(MediaMs(60_000)).unwrap();
    let (updates, report) = all(a).await;
    assert!(updates.iter().all(|u| matches!(u, Update::Progress(_))));
    assert!(matches!(report.outcome, Err(Error::Source)), "{report:?}");
    assert!(report.source.unwrap().outcome.is_err());
    gone(decoder);
    let (_, report) = all(w.analyze(source(&f, 3, 0).await).unwrap()).await;
    report.outcome.unwrap();
}

#[tokio::test]
async fn failed_inference_keeps_the_worker() {
    let f = fixture(WORDS, 6).await;
    let mut w = launch("fake_failing").await;
    for generation in 1..3 {
        let (updates, report) = all(w.analyze(source(&f, generation, 0).await).unwrap()).await;
        assert!(matches!(report.outcome, Err(Error::Inference(_))));
        assert!(spoken(&updates).is_empty());
        // The failed word is never declared analysed.
        for u in updates {
            if let Update::Progress(p) = u {
                assert!(p.watermark.is_none_or(|w| w.0 < 1500));
            }
        }
    }
    assert!(w.alive());
}

#[tokio::test]
async fn broken_workers_are_killed_and_reported() {
    let f = fixture(WORDS, 6).await;
    let contract = |l: &Lost| matches!(l, Lost::Contract(_));
    type Expected = fn(&Lost) -> bool;
    let cases: [(&str, Expected); 6] = [
        ("fake_crash", |l| *l == Lost::Closed),
        ("fake_hung", |l| *l == Lost::Overrun),
        ("fake_other_scope", contract),
        ("fake_early_watermark", contract),
        ("fake_early_speech", contract),
        ("fake_oversize", contract),
    ];
    for (program, expected) in cases {
        let mut s = settings(program);
        s.inference = Duration::from_millis(700);
        let mut w = Worker::launch(s).await.unwrap();
        let (pid, source) = (w.pid(), source(&f, 1, 0).await);
        let decoder = source.pid();
        let now = Instant::now();
        let (updates, report) = all(w.analyze(source).unwrap()).await;
        let Err(Error::Worker(lost)) = &report.outcome else {
            panic!("{program}: {report:?}")
        };
        assert!(expected(lost), "{program}: {lost:?}");
        assert!(spoken(&updates).is_empty());
        assert!(now.elapsed() < Duration::from_secs(5));
        gone(pid);
        gone(decoder);
        assert!(!w.alive());
        assert!(w.analyze(self::source(&f, 2, 0).await).is_err());
        let exit = w.stop().await;
        if program == "fake_crash" {
            assert!(String::from_utf8_lossy(&exit.stderr_tail).contains("native failure"));
        }
    }
}

#[tokio::test]
async fn stopped_process_and_failed_starts() {
    let f = fixture(WORDS, 6).await;
    // Frozen while idle and frozen while analysing.
    for busy in [false, true] {
        let mut w = launch("fake_normal").await;
        let pid = w.pid();
        let a = if busy {
            let s = source_until(&f, 1, 0, 1000).await;
            let mut a = w.analyze(s).unwrap();
            a.next().await.unwrap();
            Some(a)
        } else {
            None
        };
        kill_process_group(Pid::from_raw(pid as i32).unwrap(), Signal::STOP).unwrap();
        if let Some(a) = a {
            let (_, report) = all(a).await;
            assert!(matches!(
                report.outcome,
                Err(Error::Worker(Lost::Unresponsive))
            ));
        }
        timeout(Duration::from_secs(4), async {
            while w.alive() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(w.stop().await.reason, Lost::Unresponsive);
        gone(pid);
    }
    let mut mute = settings("fake_mute");
    mute.ready = Duration::from_millis(500);
    let exit = Worker::launch(mute).await.err().unwrap();
    assert_eq!(exit.reason, Lost::Unresponsive);
    assert!(exit.status.is_some());
    let exit = Worker::launch(settings("fake_unloadable"))
        .await
        .err()
        .unwrap();
    assert!(matches!(exit.reason, Lost::Fault(FaultKind::Load, _)));
    let missing = Settings::new("/nonexistent/worker".into(), vec![]);
    let exit = Worker::launch(missing).await.err().unwrap();
    assert!(!matches!(exit.reason, Lost::Stopped));
}

#[tokio::test]
async fn restarts_are_limited() {
    let mut s = Supervisor::new(settings("fake_normal"), 2, Duration::from_secs(4));
    let first = s.worker().await.unwrap().pid();
    assert_eq!(s.worker().await.unwrap().pid(), first);
    let kill = |pid: u32| kill_process_group(Pid::from_raw(pid as i32).unwrap(), Signal::KILL);
    for n in 0..2 {
        let w = s.worker().await.unwrap();
        assert_eq!(w.pid() == first, n == 0);
        kill(w.pid()).unwrap();
        while w.alive() {
            sleep(Duration::from_millis(5)).await;
        }
    }
    let Err(Error::Exhausted(wait)) = s.worker().await else {
        panic!()
    };
    assert!(wait <= Duration::from_secs(4));
    assert_eq!(s.last_exit().unwrap().reason, Lost::Closed);
    sleep(wait + Duration::from_millis(50)).await;
    s.worker().await.unwrap();
    assert!(s.stop().await.unwrap().status.unwrap().success());
}

/// What the real binary refuses. No model is needed for this.
#[tokio::test]
async fn real_binary_without_models() {
    let program = env!("CARGO_BIN_EXE_audio-worker");
    let args = ["--model", "/nonexistent", "--vad", "/nonexistent"];
    let s = Settings::new(program.into(), args.map(Into::into).to_vec());
    let exit = Worker::launch(s).await.err().unwrap();
    assert!(
        matches!(&exit.reason, Lost::Fault(FaultKind::Load, m) if m.contains("model.int8.onnx")),
        "{exit:?}"
    );
    let status = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
}

/// Counts everything in this process, so it runs alone in its own process.
#[tokio::test]
#[ignore = "started by repeated_use_leaks_nothing"]
async fn leak_probe() {
    let f = fixture(WORDS, 6).await;
    let count = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let mut before = 0;
    for n in 0..8 {
        let mut w = launch("fake_normal").await;
        let (_, report) = all(w.analyze(source(&f, 1, 0).await).unwrap()).await;
        assert!(report.outcome.is_ok(), "{report:?}");
        let a = w.analyze(source(&f, 2, 0).await).unwrap();
        // The count itself has to be able to see a worker and a decoder.
        assert_eq!(children(), 2);
        a.finish().await;
        w.stop().await;
        if n == 1 {
            before = count();
        }
    }
    sleep(Duration::from_millis(100)).await;
    assert_eq!(count(), before);
    assert_eq!(children(), 0);
}
#[test]
fn repeated_use_leaks_nothing() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "leak_probe", "--ignored"])
        .output()
        .unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
}
