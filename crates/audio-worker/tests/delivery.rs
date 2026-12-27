//! From the picture to the companion and back, with a simulated viewer, real FFmpeg on the
//! CPU, a fake audio worker, and either the mock or a program that stands in for the SDK.
mod common;
#[path = "common/viewer.rs"]
mod viewer;
use audio_worker::serve::{End as Finish, serve};
use common::*;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::{fd::AsFd, unix::fs::symlink, unix::net::UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use theater_core::{
    delivery::{
        self, AgentAdapter, End, Join, Journal, Live, MockAdapter, MuseAdapter, Outcome, Pacing,
        Parcel, Prepared, Running, Sending, ViewingContext, Work,
    },
    governor::{Cause, Sample},
    joint::{Reason, Refusal, State},
};
use theater_domain::Delivery;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::sleep,
};
use viewer::*;

#[test]
#[ignore = "program"]
fn fake_normal() {
    let socket = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
    let socket = UnixStream::from(socket);
    if socket.peer_addr().is_ok() {
        audio_worker::no_core_dump();
        let end = serve(socket, || Ok((LoudVad, LengthAsr)));
        std::process::exit(i32::from(end != Finish::Shutdown));
    }
}
const TARGET: &str = "01234567-89ab-cdef-0123-456789abcdef";
const OTHER: &str = "11111111-89ab-cdef-0123-456789abcdef";

/// The film runs at eight times the speed, so everything else is faster too.
fn quick() -> Pacing {
    let ms = Duration::from_millis;
    Pacing {
        least: ms(200),
        target: ms(400),
        most: ms(600),
        poll: ms(20),
    }
}
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<(Instant, Parcel)>>>);
impl Log {
    fn all(&self) -> Vec<(Instant, Parcel)> {
        self.0.lock().unwrap().clone()
    }
    fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}
/// Answers after `delay` with the acknowledgement and a remark, and notes every call.
fn mock(delay: u64) -> (delivery::Settings, Log) {
    let log = Log::default();
    let l = log.clone();
    let mock = MockAdapter::scripted(move |p| {
        let mut calls = l.0.lock().unwrap();
        calls.push((Instant::now(), p.clone()));
        let remark = format!("{}\n感想{}", p.ack.as_ref().unwrap(), calls.len());
        (Duration::from_millis(delay), Outcome::Reply(remark))
    });
    let settings = delivery::Settings {
        mock,
        pacing: quick(),
        ..delivery::Settings::default()
    };
    (settings, log)
}
/// The JSON lines of a message.
fn data(p: &Parcel) -> Vec<Value> {
    let lines = p.message.lines().filter(|l| l.starts_with('{'));
    lines.map(|l| serde_json::from_str(l).unwrap()).collect()
}
fn kinds(p: &Parcel) -> Vec<String> {
    let first = p.message.lines().next().unwrap();
    let (_, names) = first.rsplit_once(' ').unwrap();
    names.split('+').map(Into::into).collect()
}
fn find<'a>(list: &'a [Value], kind: &str) -> Vec<&'a Value> {
    list.iter().filter(|v| v["type"] == kind).collect()
}
async fn film() -> Fixture {
    custom((0., 48.), Some((0., 48.)), WORDS, "").await
}
async fn viewer(delivery: delivery::Settings) -> Viewer {
    let mut v = Viewer::with(film().await, settings("fake_normal"), delivery).await;
    v.rate = 8;
    v.send("loaded").await;
    v.send("playing").await;
    v
}
impl Viewer {
    async fn join(&mut self, join: Join) -> Result<(), Refusal> {
        self.from = self.at;
        self.theater.join(&self.session, join).await
    }
    async fn wait(&mut self, what: &str, f: impl Fn() -> bool) {
        let now = Instant::now();
        while !f() {
            assert!(now.elapsed() < Duration::from_secs(20), "{what}");
            self.send("heartbeat").await;
            sleep(Duration::from_millis(50)).await;
        }
    }
    async fn http(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        request(&self.host, method, path, body).await
    }
    /// Goes on with another session on the same film.
    async fn switch(&mut self, session: &str, epoch: u64) {
        (self.session, self.epoch) = (session.into(), epoch);
        self.send("playing").await;
    }
    async fn report(&self) -> Value {
        let path = format!("/api/joint/{}", self.session);
        self.http("GET", &path, None).await.1
    }
}

#[tokio::test]
async fn the_header_goes_first_and_the_film_follows_to_its_end() {
    let (delivery, log) = mock(700);
    let mut v = viewer(delivery).await;
    let work = Work {
        title: Some("題名\"}".into()),
        ..Work::default()
    };
    let context = ViewingContext {
        work,
        ..ViewingContext::default()
    };
    let join = Join {
        context,
        ..Join::default()
    };
    v.play(2000).await;
    v.join(join.clone()).await.unwrap();
    assert_eq!(v.join(join).await, Err(Refusal::Busy));
    // The way out for tests is closed while deliveries run.
    let manual = v.theater.dispatch(&v.session).await;
    assert_eq!(manual.err(), Some(Refusal::Busy));
    v.play(48_000).await;
    v.completed().await;
    let ended = || {
        let calls = log.all();
        calls
            .last()
            .is_some_and(|(_, p)| kinds(p).contains(&"SESSION_END".into()))
    };
    v.wait("the end", ended).await;
    sleep(Duration::from_millis(900)).await;

    let calls = log.all();
    let (begun, header) = &calls[0];
    assert_eq!(kinds(header), ["SESSION_START"]);
    assert!(header.sheet.is_none() && header.target.is_none());
    let h = &data(header)[0];
    assert_eq!(
        (&h["work"]["viewing_id"], &h["work"]["title"]),
        (&json!("fixture"), &json!("題名\"}"))
    );
    assert_eq!(
        (&h["work"]["genre"], &h["traits"]["captions"]),
        (&Value::Null, &Value::Null)
    );
    let p = &h["playback"];
    assert_eq!(
        (&p["start_ms"], &p["started_midway"], &p["rate"]),
        (&json!(2000), &json!(true), &json!(8.))
    );
    assert_eq!(
        (&p["width"], &p["height"], &p["aspect"]),
        (&json!(64), &json!(36), &json!("16:9"))
    );
    assert_eq!(
        (&h["asr"]["confidence_available"], &h["asr"]["latency_ms"]),
        (&json!(false), &Value::Null)
    );
    // One after the other: each waited for the answer to the one before.
    assert!(calls.len() >= 4, "{calls:?}");
    for pair in calls.windows(2) {
        assert!(pair[1].0 - pair[0].0 >= Duration::from_millis(700));
    }
    assert!(calls[1].0 - *begun >= Duration::from_millis(700));
    let (mut next, mut shown, mut heard) = (1, 0, 0);
    for (i, (_, p)) in calls.iter().enumerate() {
        assert!(!p.message.contains(v.dir.dir.to_str().unwrap()) && !p.message.contains(".mp4"));
        let ack = p.ack.as_deref().unwrap();
        assert_eq!(p.message.lines().last(), Some(ack));
        let all = data(p);
        for seq in all.iter().filter_map(|v| v["seq"].as_u64()) {
            assert_eq!(seq, next);
            next += 1;
        }
        assert!(ack.ends_with(&format!(" {}", next - 1)));
        let frames = all.iter().filter(|v| v["event"] == "frame").count();
        assert_eq!(
            (frames > 0, i == 0 && frames > 0),
            (p.sheet.is_some(), false)
        );
        assert!(frames <= 8 && p.sheet.as_ref().is_none_or(|s| s.len() <= 2 << 20));
        let times: Vec<_> = all.iter().filter_map(|v| v["t_ms"].as_u64()).collect();
        assert!(times.is_sorted() && times.iter().all(|t| *t >= 2000));
        assert!(!all.iter().any(|v| v["again"] == true));
        shown += frames;
        heard += all.iter().filter(|v| v["event"] == "speech").count();
    }
    assert!(shown >= 10 && heard >= 10, "{shown} {heard}");
    assert_eq!(
        kinds(&calls.last().unwrap().1).last().unwrap(),
        "SESSION_END"
    );
    // Nothing more, however long the page stays open.
    for _ in 0..10 {
        v.send("heartbeat").await;
        sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(log.len(), calls.len());
    let comments = v.theater.comments(&v.session).await.unwrap();
    assert_eq!(comments.len(), calls.len());
    assert!(
        comments
            .iter()
            .all(|c| c.session == v.session && !c.text.contains("ACK"))
    );
    assert_eq!(
        (comments[0].span, comments[0].text.as_str()),
        (None, "感想1")
    );
    assert!(comments[1].span.unwrap().0 >= 2000);
}

#[tokio::test]
async fn a_seek_is_told_once_and_before_what_follows_it() {
    let (delivery, log) = mock(500);
    let mut v = viewer(delivery).await;
    v.join(Join::default()).await.unwrap();
    v.play(20_000).await;
    v.wait("a batch", || log.len() >= 2).await;
    let before = log.len();
    v.wait("a delivery under way", || log.len() > before).await;
    // During the wait for an answer. Only the last place counts, and nothing goes out while
    // the viewer is still seeking.
    let left = v.at;
    let calls = log.len();
    // Back to a picture that was delivered, whichever those were.
    let old = log.all();
    let old = old.iter().flat_map(|(_, p)| data(p));
    let old: Vec<_> = old.filter_map(|v| v["t_ms"].as_u64()).collect();
    let place = old[0];
    v.seek(40_000).await;
    v.seek(30_000).await;
    v.seeking(place).await;
    // Without a word from the player, because the next one would end the seek.
    sleep(Duration::from_millis(1200)).await;
    assert_eq!(log.len(), calls);
    let answered = v.theater.comments(&v.session).await.unwrap().len();
    assert_eq!(answered, calls, "the answer under way still counts");
    v.send("seeked").await;
    v.play(place + 11_000).await;
    let pictures = || log.all()[calls..].iter().any(|(_, p)| p.sheet.is_some());
    v.wait("pictures of the new place", pictures).await;
    let all = log.all();
    let new = data(&all[calls].1);
    let notice = find(&new, "SEEK");
    assert_eq!(
        (notice.len(), &notice[0]["from_ms"], &notice[0]["to_ms"]),
        (1, &json!(left), &json!(place))
    );
    let first = new.iter().position(|v| v.get("event").is_some());
    let seek = new.iter().position(|v| v["type"] == "SEEK").unwrap();
    assert!(first.is_none_or(|f| seek < f));
    let told = all[calls + 1..].iter().flat_map(|(_, p)| data(p));
    assert!(told.clone().all(|v| v["type"] != "SEEK"));
    // What was delivered before is marked, and nothing else. A picture stands for 2.5 s of
    // film around it.
    let events: Vec<_> = new
        .into_iter()
        .chain(told)
        .filter(|v| v["event"] == "frame")
        .collect();
    assert!(events.iter().any(|v| v["again"] == true), "{events:?}");
    for v in events {
        let t = v["t_ms"].as_u64().unwrap();
        let seen = old.iter().any(|o| o.abs_diff(t) <= 2500);
        assert_eq!(v["again"] == true, seen, "{t} {old:?}");
    }
    assert_eq!(v.status().await.state, State::Active);
    assert_eq!(
        all.iter()
            .filter(|(_, p)| kinds(p)[0] == "SESSION_START")
            .count(),
        1
    );
}

#[tokio::test]
async fn changes_are_told_together_and_a_restart_only_resumes() {
    let (delivery, log) = mock(100);
    let mut v = viewer(delivery).await;
    let work = |title: &str| Work {
        title: Some(title.into()),
        ..Work::default()
    };
    let early = v.theater.describe(&v.session, work("x")).await;
    assert_eq!(early, Err(Refusal::NotLinked));
    v.join(Join::default()).await.unwrap();
    v.play(6000).await;
    // Twice changed, told once. Pause and rate come along.
    v.theater
        .describe(&v.session, work("次の番組?"))
        .await
        .unwrap();
    v.theater
        .describe(&v.session, work("次の番組"))
        .await
        .unwrap();
    let bad = v.theater.describe(&v.session, work("/mnt/x")).await;
    assert_eq!(bad, Err(Refusal::Context("title")));
    v.rate = 4;
    v.send("ratechange").await;
    v.play(16_000).await;
    let told: Vec<_> = log.all().iter().flat_map(|(_, p)| data(p)).collect();
    let content = find(&told, "CONTENT_CHANGED");
    assert_eq!(
        (content.len(), &content[0]["work"]["title"]),
        (1, &json!("次の番組"))
    );
    let playback = find(&told, "PLAYBACK_CHANGED");
    assert_eq!((playback.len(), &playback[0]["rate"]), (1, &json!(4.)));

    v.theater.stop(&v.session).await.unwrap();
    let calls = log.len();
    v.play(18_000).await;
    assert_eq!(log.len(), calls, "nothing after a stop");
    let join = Join {
        target: Some(TARGET.into()),
        approved: true,
        ..Join::default()
    };
    assert_eq!(v.join(join).await, Err(Refusal::NoAdapter));
    let context = ViewingContext {
        work: work("次の番組"),
        ..ViewingContext::default()
    };
    v.join(Join {
        context,
        ..Join::default()
    })
    .await
    .unwrap();
    v.play(24_000).await;
    let new: Vec<_> = log.all()[calls..]
        .iter()
        .flat_map(|(_, p)| data(p))
        .collect();
    assert_eq!(
        new.iter().filter(|v| v["type"] == "SESSION_START").count(),
        0
    );
    let resumed = find(&new, "SESSION_RESUME");
    assert_eq!((resumed.len(), &resumed[0]["at_ms"]), (1, &json!(18_000)));
    assert!(find(&new, "CONTENT_CHANGED").is_empty());
}

/// A directory with the stand-in for the SDK and its journal.
struct Sdk(PathBuf);
impl Sdk {
    fn new(mode: &str) -> Self {
        let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
        fs::create_dir(&dir).unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let program = root.join("../theater-core/tests/data/fake-musegadget");
        symlink(program, dir.join("sdk")).unwrap();
        fs::write(dir.join("mode"), mode).unwrap();
        Self(dir)
    }
    fn mode(&self, mode: &str) {
        // Replaced at once, because the program may be reading it.
        fs::write(self.0.join("next"), mode).unwrap();
        fs::rename(self.0.join("next"), self.0.join("mode")).unwrap();
    }
    /// Whoever had it before may need a moment to end. So does a program that another test
    /// starts, which holds the lock between its fork and its exec.
    fn journal(&self) -> Journal {
        for _ in 0..500 {
            if let Ok(journal) = Journal::open(&self.0, "muse") {
                return journal;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the journal stays locked")
    }
    fn settings(&self) -> delivery::Settings {
        let mut muse = MuseAdapter::new(self.0.join("sdk"), self.0.join("outbox")).unwrap();
        (muse.wait, muse.grace) = (1, Duration::from_millis(500));
        self.with(muse)
    }
    fn with(&self, adapter: impl AgentAdapter + 'static) -> delivery::Settings {
        delivery::Settings {
            live: Some(Live::new(adapter, self.journal())),
            pacing: quick(),
            ..delivery::Settings::default()
        }
    }
    fn calls(&self) -> usize {
        fs::read_to_string(self.0.join("calls")).map_or(0, |s| s.lines().count())
    }
    fn records(&self, file: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.0.join(file)).unwrap();
        let json = |l: &str| serde_json::from_str(l.split_once(' ').unwrap().1).unwrap();
        text.lines().map(json).collect()
    }
}
impl Drop for Sdk {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn live(target: &str) -> Join {
    Join {
        target: Some(target.into()),
        approved: true,
        ..Join::default()
    }
}

#[tokio::test]
async fn an_approved_target_is_recorded_before_every_call() {
    let sdk = Sdk::new("comment");
    let mut v = viewer(sdk.settings()).await;
    // Nothing is sent, and nothing falls back to the mock or to a default chat.
    for (join, refusal) in [
        (live("main"), Refusal::Target),
        (live(""), Refusal::Target),
        (
            live("01234567-89AB-CDEF-0123-456789ABCDEF"),
            Refusal::Target,
        ),
        (
            Join {
                approved: false,
                ..live(TARGET)
            },
            Refusal::Approval,
        ),
        (
            Join {
                epoch: Some(7),
                ..live(TARGET)
            },
            Refusal::Epoch,
        ),
    ] {
        assert_eq!(v.join(join).await, Err(refusal));
    }
    v.play(1000).await;
    assert_eq!((sdk.calls(), v.status().await.state), (0, State::Off));

    v.join(live(TARGET)).await.unwrap();
    v.play(24_000).await;
    v.wait("deliveries", || sdk.calls() >= 3).await;
    // Seen by the program itself, before it answered.
    let seen = sdk.records("seen");
    let last = seen.last().unwrap();
    assert_eq!(
        (&last["kind"], &last["target"]),
        (&json!("sending"), &json!(TARGET))
    );
    let args = fs::read_to_string(sdk.0.join("args")).unwrap();
    assert!(args.starts_with(&format!(
        "send-user-msg\n--session-id\n{TARGET}\n--wait\n1\n"
    )));
    v.theater.stop(&v.session).await.unwrap();
    v.theater.quit().await;
    let all = sdk.records("muse.journal");
    let count = |kind: &str| all.iter().filter(|r| r["kind"] == kind).count();
    assert_eq!((count("approved"), count("sending")), (2, count("done")));
    let done = all.iter().filter(|r| r["kind"] == "done");
    let acknowledged = done.filter(|r| r["end"] == "acknowledged").count();
    assert_eq!(acknowledged, sdk.calls());
    // Neither words nor names nor paths.
    let text = fs::read_to_string(sdk.0.join("muse.journal")).unwrap();
    for word in ["fixture", "音", "きれい", "/tmp", "ACK"] {
        assert!(!text.contains(word), "{word}");
    }
    assert_eq!(fs::read_dir(sdk.0.join("outbox")).unwrap().count(), 0);
    let comments = v.theater.comments(&v.session).await.unwrap();
    assert_eq!(comments[0].text, "きれいな場面。\n2行目");
    // The target belongs to the session.
    v.send("playing").await;
    assert_eq!(v.join(live(OTHER)).await, Err(Refusal::TargetFixed));
    assert_eq!(v.join(Join::default()).await, Err(Refusal::TargetFixed));
}

async fn unknown(mode: &str, fault: &str) {
    let sdk = Sdk::new("ack");
    let mut v = viewer(sdk.settings()).await;
    v.join(live(TARGET)).await.unwrap();
    v.wait("the header", || sdk.calls() == 1).await;
    v.until(|s| s.backlog.last == Some(Delivery::Acknowledged))
        .await;
    sdk.mode(mode);
    v.play(20_000).await;
    let s = v.until(|s| s.backlog.blocked).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryUnknown), "{mode}");
    let calls = sdk.calls();
    let r = v.report().await;
    let last = r["delivery"]["last"].clone();
    assert_eq!(
        (&r["delivery"]["state"], &last["state"], &last["fault"]),
        (&json!("blocked"), &json!("unknown"), &json!(fault)),
        "{mode}"
    );
    assert!(v.theater.comments(&v.session).await.unwrap().is_empty());
    // Neither time, nor a seek, nor a start, nor another session leads around it.
    sdk.mode("ack");
    v.seek(1000).await;
    v.play(4000).await;
    assert_eq!(v.join(live(TARGET)).await, Err(Refusal::Quarantined));
    let second = v.theater.open(&v.media).await.unwrap();
    let first = std::mem::replace(&mut v.session, second);
    v.epoch = 0;
    v.send("playing").await;
    assert_eq!(v.join(live(TARGET)).await, Err(Refusal::Quarantined));
    assert_eq!(sdk.calls(), calls);
    assert_ne!(first, v.session);
    // Another target is not affected.
    let second = v.session.clone();
    let third = v.theater.open(&v.media).await.unwrap();
    v.switch(&third, 0).await;
    v.join(live(OTHER)).await.unwrap();
    v.wait("the other", || sdk.calls() > calls).await;
    v.theater.quit().await;

    let path = format!("/api/joint/targets/{TARGET}");
    let (_, t) = v.http("GET", &path, None).await;
    let q = &t["quarantine"];
    let first_part = [&t["state"], &t["releasable"], &q["may_have_arrived"]];
    assert_eq!(
        first_part,
        [&json!("quarantined"), &json!(true), &json!(true)]
    );
    assert_eq!(
        (&q["batch_id"], &q["session_id"]),
        (&last["batch_id"], &json!(first))
    );
    let ask = |batch: &Value, known: bool| {
        Some(json!({"target":TARGET,"batch_id":batch,"acknowledged":known}))
    };
    for (body, code, name) in [
        (ask(&q["batch_id"], false), 403, "acknowledgement"),
        (ask(&json!("x"), true), 409, "not_quarantined"),
        (
            Some(json!({"target":TARGET,"batch_id":"x"})),
            400,
            "malformed",
        ),
        (
            Some(json!({"target":"x","batch_id":"x","acknowledged":true})),
            400,
            "target",
        ),
        (
            Some(json!({"target":OTHER,"batch_id":"x","acknowledged":true})),
            409,
            "not_quarantined",
        ),
    ] {
        let (got, body) = v.http("POST", "/api/joint/targets/release", body).await;
        assert_eq!((got, &body["code"]), (code, &json!(name)));
    }
    assert_eq!(v.http("GET", &path, None).await.1, t, "nothing has changed");
    let batch = &q["batch_id"];
    let (code, open) = v
        .http("POST", "/api/joint/targets/release", ask(batch, true))
        .await;
    assert_eq!(
        (code, &open["state"], &open["quarantine"]),
        (200, &json!("open"), &Value::Null)
    );
    // Nothing goes on by itself, and the session of the lost delivery is over for good.
    let calls = sdk.calls();
    v.switch(&first, 1).await;
    sleep(Duration::from_millis(700)).await;
    assert_eq!(sdk.calls(), calls);
    assert_eq!(v.join(live(TARGET)).await, Err(Refusal::Blocked));
    // Another one needs a new approval, and then begins from the start.
    v.switch(&second, 0).await;
    let silent = Join {
        approved: false,
        ..live(TARGET)
    };
    assert_eq!(v.join(silent).await, Err(Refusal::Approval));
    v.join(live(TARGET)).await.unwrap();
    v.wait("the new session", || sdk.calls() > calls).await;
    v.theater.quit().await;
    let acks = fs::read_to_string(sdk.0.join("acks")).unwrap();
    let lost = acks
        .lines()
        .filter(|l| l.contains(batch.as_str().unwrap()))
        .count();
    assert_eq!(lost, 1, "never sent again");
    assert!(acks.lines().last().unwrap().contains(&second));
    let journal = sdk.records("muse.journal");
    let about: Vec<_> = journal.iter().filter(|r| r["batch"] == *batch).collect();
    let story: Vec<_> = about.iter().map(|r| r["kind"].as_str().unwrap()).collect();
    assert_eq!(
        (story, &about[1]["end"]),
        (vec!["sending", "done", "released"], &json!("unknown"))
    );
    drop(v);
    // The tasks of the viewer end while this one waits.
    let begun = Instant::now();
    let journal = loop {
        match Journal::open(&sdk.0, "muse") {
            Ok(j) => break j,
            Err(e) => assert!(begun.elapsed() < Duration::from_secs(10), "{e}"),
        }
        sleep(Duration::from_millis(20)).await;
    };
    assert!(journal.quarantine(TARGET).is_none() && journal.quarantine(OTHER).is_none());
}
#[tokio::test]
async fn a_wrong_answer_ends_it_for_good() {
    let cases = [
        ("batch", "ack_mismatch"),
        ("sequence", "ack_mismatch"),
        ("twice", "ack_mismatch"),
    ];
    let [a, b, c] = cases.map(|(m, f)| unknown(m, f));
    tokio::join!(a, b, c);
}
#[tokio::test]
async fn a_missing_answer_ends_it_for_good() {
    let cases = [
        ("bare", "ack_mismatch"),
        ("late", "ack_mismatch"),
        ("fail", "exit"),
        ("hang", "timeout"),
    ];
    let [a, b, c, d] = cases.map(|(m, f)| unknown(m, f));
    tokio::join!(a, b, c, d);
}

/// Holds every delivery with pictures between its composition and its start.
#[derive(Clone)]
struct Gate {
    state: Arc<(Mutex<bool>, Condvar)>,
    reached: Arc<AtomicBool>,
    launched: Arc<AtomicU64>,
}
struct Held(Parcel, Arc<AtomicU64>);
impl Gate {
    fn new() -> Self {
        Self {
            state: Arc::default(),
            reached: Arc::default(),
            launched: Arc::default(),
        }
    }
    fn open(&self) {
        *self.state.0.lock().unwrap() = true;
        self.state.1.notify_all();
    }
}
/// A failed check must not leave a thread waiting for ever.
struct Opened(Gate);
impl Drop for Opened {
    fn drop(&mut self) {
        self.0.open();
    }
}
impl AgentAdapter for Gate {
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>> {
        if parcel.sheet.is_some() {
            self.reached.store(true, Ordering::SeqCst);
            let open = self.state.0.lock().unwrap();
            drop(self.state.1.wait_while(open, |open| !*open).unwrap());
        }
        Ok(Box::new(Held(parcel.clone(), self.launched.clone())))
    }
}
impl Prepared for Held {
    fn launch(self: Box<Self>) -> io::Result<Running> {
        self.1.fetch_add(1, Ordering::SeqCst);
        let ack = self.0.ack.unwrap();
        Ok(Box::pin(async move { Outcome::Reply(ack) }))
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    Seek,
    Stop,
    Disconnect,
    File,
    Content,
}
async fn withdrawn(what: Meanwhile) {
    let sdk = Sdk::new("ack");
    let gate = Gate::new();
    let _open = Opened(gate.clone());
    let mut v = viewer(sdk.with(gate.clone())).await;
    v.join(live(TARGET)).await.unwrap();
    v.play(8000).await;
    v.wait("a composed batch", || gate.reached.load(Ordering::SeqCst))
        .await;
    // The header, and perhaps speech without a picture.
    let before = gate.launched.load(Ordering::SeqCst);
    let not_sent = || {
        let journal = sdk.records("muse.journal");
        journal.iter().filter(|r| r["end"] == "not_sent").count()
    };
    let earlier = not_sent();
    match what {
        Meanwhile::Seek => v.seeking(30_000).await,
        Meanwhile::Stop => v.theater.stop(&v.session).await.unwrap(),
        Meanwhile::Disconnect => v.send("disconnected").await,
        Meanwhile::File => {
            let file = v.dir.dir.join("fixture.mp4");
            fs::copy(&file, v.dir.dir.join("copy")).unwrap();
            fs::rename(v.dir.dir.join("copy"), file).unwrap();
        }
        Meanwhile::Content => {
            let work = Work {
                title: Some("x".into()),
                ..Work::default()
            };
            v.theater.describe(&v.session, work).await.unwrap();
        }
    }
    gate.open();
    if what == Meanwhile::Content {
        // Composed anew, this time with the notice.
        let launched = gate.launched.clone();
        v.wait("the next one", || launched.load(Ordering::SeqCst) > before)
            .await;
    } else {
        sleep(Duration::from_millis(1000)).await;
        assert_eq!(gate.launched.load(Ordering::SeqCst), before, "{what:?}");
    }
    let s = v.status().await;
    assert!(!s.backlog.blocked);
    // A changed file is found before anything is recorded. While the film runs on, even the
    // next batch may be outrun.
    let withdrawn = not_sent() - earlier;
    match what {
        Meanwhile::File => assert_eq!(withdrawn, 0),
        Meanwhile::Content => assert!(withdrawn >= 1),
        _ => assert_eq!(withdrawn, 1, "{what:?}"),
    }
    if what == Meanwhile::Content {
        let journal = sdk.records("muse.journal");
        let kinds = &journal.iter().rfind(|r| r["kind"] == "sending").unwrap()["kinds"];
        assert_eq!(kinds[0], "CONTENT_CHANGED");
    }
}
#[tokio::test]
async fn what_changed_while_composing_is_not_sent() {
    use Meanwhile::*;
    let [a, b, c, d, e] = [Seek, Stop, Disconnect, File, Content].map(withdrawn);
    tokio::join!(a, b, c, d, e);
}

#[tokio::test]
async fn without_a_record_nothing_is_sent() {
    let sdk = Sdk::new("ack");
    let mut journal = sdk.journal();
    for n in 0..256 {
        let batch = format!("b{n}");
        let sending = Sending {
            at: 0,
            session: "s".into(),
            batch: batch.clone(),
            first: 1,
            last: 1,
            target: OTHER.replace('1', &format!("{:x}", n % 16)) + &n.to_string(),
            media: "m".into(),
            epoch: 0,
            generation: 0,
            kinds: vec![],
            hash: String::new(),
        };
        journal.begin(sending).unwrap();
        journal.done(&batch, End::Unknown).unwrap();
    }
    drop(journal);
    let mut v = viewer(sdk.settings()).await;
    v.join(live(TARGET)).await.unwrap();
    let s = v.until(|s| s.state != State::Active).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryFailed("journal")));
    assert_eq!((sdk.calls(), s.backlog.blocked), (0, false));
    // A program that is missing sends nothing either, and that is certain.
    let sdk = Sdk::new("ack");
    let missing = MuseAdapter::new(sdk.0.join("nothing"), sdk.0.join("outbox")).unwrap();
    let mut v = viewer(sdk.with(missing)).await;
    v.join(live(TARGET)).await.unwrap();
    let s = v.until(|s| s.state != State::Active).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryFailed("launch")));
    assert_eq!(
        sdk.records("muse.journal").last().unwrap()["end"],
        "not_sent"
    );
    // So the user may try again, header first.
    v.send("playing").await;
    v.join(live(TARGET)).await.unwrap();
    assert_eq!(v.report().await["header_state"], "not_sent");
}

#[tokio::test]
async fn a_process_that_dies_leaves_its_delivery_unknown() {
    let sdk = Sdk::new("hang");
    let settings = sdk.settings();
    let mut v = viewer(settings).await;
    v.join(live(TARGET)).await.unwrap();
    v.wait("the call", || sdk.0.join("child").exists()).await;
    // What the disk holds at this moment is all that the next process will find.
    let next = Sdk::new("ack");
    fs::copy(sdk.0.join("muse.journal"), next.0.join("muse.journal")).unwrap();
    let mut w = viewer(next.settings()).await;
    assert_eq!(w.join(live(TARGET)).await, Err(Refusal::Quarantined));
    assert_eq!(
        next.records("muse.journal").last().unwrap()["end"],
        "unknown"
    );
    assert_eq!(next.calls(), 0);
}

#[tokio::test]
async fn heat_ends_deliveries_and_a_stop_waits_for_the_answer() {
    let heat = Arc::new(AtomicU64::new(50));
    let h = heat.clone();
    let mut s = settings("fake_normal");
    s.governor.probe = host(move || Sample {
        celsius: Some(h.load(Ordering::Relaxed) as f64),
        ..calm()
    });
    let (delivery, log) = mock(1500);
    let mut v = Viewer::with(film().await, s, delivery).await;
    v.rate = 4;
    v.send("playing").await;
    v.join(Join::default()).await.unwrap();
    v.wait("the header", || log.len() == 1).await;
    heat.store(95, Ordering::Relaxed);
    let hot = Reason::Overload(Cause::Temperature);
    let s = v.until(|s| s.state == State::Stopped(hot)).await;
    assert!(s.backlog.in_flight, "{s:?}");
    v.theater.quit().await;
    let s = v.status().await;
    assert_eq!(
        (s.backlog.in_flight, s.backlog.last),
        (false, Some(Delivery::Acknowledged))
    );
    v.play(6000).await;
    assert_eq!(log.len(), 1);
}

#[tokio::test]
async fn another_film_begins_a_session_of_its_own() {
    let (delivery, log) = mock(600);
    let mut v = viewer(delivery).await;
    v.join(Join::default()).await.unwrap();
    v.wait("the header", || log.len() == 1).await;
    let second = v.theater.open(&v.media).await.unwrap();
    // The page tells that the old film was left.
    v.send("disconnected").await;
    let first = std::mem::replace(&mut v.session, second);
    (v.seq, v.at) = (0, 0);
    v.send("loaded").await;
    v.send("playing").await;
    v.join(Join::default()).await.unwrap();
    let old = v.theater.status(&first).await.unwrap();
    assert_eq!(old.state, State::Stopped(Reason::Replaced));
    v.play(16_000).await;
    v.wait("both", || log.len() >= 4).await;
    v.until(|s| s.backlog.last == Some(Delivery::Acknowledged))
        .await;
    // The answer to the old one was still collected, and stays with it.
    let old = v.theater.comments(&first).await.unwrap();
    let new = v.theater.comments(&v.session).await.unwrap();
    assert_eq!((old.len(), old[0].text.as_str()), (1, "感想1"));
    assert!(!new.is_empty() && new.iter().all(|c| c.session == v.session));
    let calls = log.all();
    assert!(
        calls[1..]
            .iter()
            .all(|(_, p)| p.batch.starts_with(&v.session))
    );
    assert_eq!(kinds(&calls[1].1), ["SESSION_START"]);
}

#[tokio::test]
async fn the_page_can_do_everything_over_http() {
    let (delivery, log) = mock(100);
    let mut v = viewer(delivery).await;
    let id = v.session.clone();
    let post = async |v: &Viewer, path: &str, body: Value| v.http("POST", path, Some(body)).await;
    let (code, can) = v.http("GET", "/api/joint/capabilities", None).await;
    assert_eq!(
        (code, &can["adapters"]),
        (200, &json!({"mock":true,"muse":false}))
    );
    let (_, view) = v.http("GET", &format!("/api/session/{id}"), None).await;
    assert_eq!(
        (
            &view["joint_available"],
            &view["can_live"],
            &view["perception"]
        ),
        (&json!(true), &json!(false), &Value::Null)
    );

    let context = json!({"work":{"title":"題名","kind":"recording"},
        "commentary":{"mode":"reserved","style":"running"}});
    let ask = json!({"session_id":id,"context":context});
    let (code, preview) = post(&v, "/api/joint/preview", ask).await;
    assert_eq!((code, &preview["preliminary"]), (200, &json!(true)));
    assert_eq!(preview["header"]["work"]["viewing_id"], "fixture");
    for (field, value) in [("synopsis", json!("x")), ("title", json!(1))] {
        let ask = json!({"session_id":id,"context":{"work":{field:value}}});
        let (code, body) = post(&v, "/api/joint/preview", ask).await;
        assert_eq!((code, &body["code"]), (400, &json!("malformed")));
    }
    let ask = json!({"session_id":id,"context":{"work":{"broadcast_date":"x"}}});
    let (code, body) = post(&v, "/api/joint/preview", ask).await;
    assert_eq!(
        (code, &body["code"], &body["field"]),
        (400, &json!("context"), &json!("broadcast_date"))
    );

    v.play(2000).await;
    // The page of Phase 0 sends these fields.
    let start = |live: bool, side: Value, approved: bool, epoch: u64| {
        json!({"action":"start","session_id":id,"epoch":epoch,"track":0,"live":live,
            "side":side,"approved":approved,"context":context})
    };
    for (body, code, name) in [
        (start(true, Value::Null, true, 0), 400, "target"),
        (start(true, json!(""), true, 0), 400, "target"),
        (start(false, json!(TARGET), true, 0), 400, "malformed"),
        (start(true, json!(TARGET), false, 0), 403, "approval"),
        (start(true, json!(TARGET), true, 0), 403, "no_live"),
        (start(false, Value::Null, false, 9), 409, "moved"),
    ] {
        let (got, body) = post(&v, "/api/joint", body).await;
        assert_eq!((got, &body["code"]), (code, &json!(name)));
        assert!(body["error"].is_string());
    }
    let (code, view) = post(&v, "/api/joint", start(false, Value::Null, false, 0)).await;
    let p = &view["perception"];
    assert_eq!(
        (code, &p["active"], &p["live"], &p["side"]),
        (202, &json!(true), &json!(false), &Value::Null)
    );
    v.from = v.at;
    v.play(16_000).await;
    v.wait("a batch", || log.len() >= 3).await;
    let r = v.report().await;
    assert_eq!(
        (&r["state"], &r["adapter"], &r["header_state"]),
        (&json!("active"), &json!("mock"), &json!("acknowledged"))
    );
    let mut changed: Vec<_> = r["preview_differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    changed.sort();
    assert_eq!(changed, ["playback.start_ms", "playback.started_midway"]);
    assert_eq!(r["governor"]["level"], "normal");

    let path = format!("/api/joint/{id}/comments");
    let (_, all) = v.http("GET", &path, None).await;
    let count = all["comments"].as_array().unwrap().len();
    let (_, rest) = v.http("GET", &format!("{path}?after=1"), None).await;
    assert!(count >= 2 && rest["comments"].as_array().unwrap().len() >= count - 1);
    assert_eq!(rest["comments"][0]["comment_id"], 2);
    assert_eq!(v.http("GET", &format!("{path}?after=x"), None).await.0, 400);
    let ask = json!({"session_id":id,"work":{"title":"次"}});
    let (code, r) = post(&v, "/api/joint/content", ask).await;
    assert_eq!((code, &r["work"]["title"]), (202, &json!("次")));

    let stop = json!({"action":"stop","session_id":id,"epoch":0,"track":0,"live":false,"side":null,"approved":false});
    let (code, view) = post(&v, "/api/joint", stop).await;
    assert_eq!(
        (code, &view["phase"], &view["perception"]["active"]),
        (200, &json!("停止"), &json!(false))
    );
    let (_, d) = v
        .http("GET", &format!("/api/joint/{id}/diagnostics"), None)
        .await;
    assert_eq!(
        d["entries"].as_array().unwrap().last().unwrap()["detail"],
        "requested"
    );
    assert_eq!(v.http("GET", "/api/joint/none", None).await.0, 404);
    let (code, body) = v
        .http("GET", &format!("/api/joint/targets/{TARGET}"), None)
        .await;
    assert_eq!((code, &body["code"]), (403, &json!("no_live")));
    let big = json!({"session_id":id,"context":{"work":{"title":"x".repeat(5000)}}});
    assert_eq!(post(&v, "/api/joint/preview", big).await.0, 400);
    let host = std::mem::replace(&mut v.host, "localhost:1".into());
    let mut socket = TcpStream::connect(&host).await.unwrap();
    let ask = "POST /api/joint HTTP/1.1\r\nHost: evil\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}";
    socket.write_all(ask.as_bytes()).await.unwrap();
    let mut answer = String::new();
    socket.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 403"));
}

/// Keeps what really leaves, with everything the test knows at that moment.
#[derive(Clone, Default)]
struct Recorder {
    /// Latest position the player has reported.
    shown: Arc<AtomicU64>,
    /// Nothing may leave while this is set.
    closed: Arc<AtomicBool>,
    /// Beginning of the film watched in this epoch.
    floor: Arc<AtomicU64>,
    left: Arc<Mutex<Vec<Left>>>,
}
#[derive(Clone)]
struct Left {
    at: Instant,
    parcel: Parcel,
    shown: u64,
    floor: u64,
    closed: bool,
}
struct Recorded(Parcel, Recorder);
impl AgentAdapter for Recorder {
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>> {
        Ok(Box::new(Recorded(parcel.clone(), self.clone())))
    }
}
impl Prepared for Recorded {
    fn launch(self: Box<Self>) -> io::Result<Running> {
        let Self(parcel, r) = *self;
        let ack = parcel.ack.clone().unwrap();
        r.left.lock().unwrap().push(Left {
            at: Instant::now(),
            parcel,
            shown: r.shown.load(Ordering::SeqCst),
            floor: r.floor.load(Ordering::SeqCst),
            closed: r.closed.load(Ordering::SeqCst),
        });
        Ok(Box::pin(async move { Outcome::Reply(ack) }))
    }
}
/// First and last moment of every picture and every utterance.
fn moments(p: &Parcel) -> Vec<(u64, u64)> {
    let of = |v: &Value| match v["event"].as_str()? {
        "frame" => Some((v["t_ms"].as_u64()?, v["t_ms"].as_u64()?)),
        _ => Some((v["from_ms"].as_u64()?, v["to_ms"].as_u64()?)),
    };
    data(p).iter().filter_map(of).collect()
}
/// Mean brightness of every panel, in their order.
fn panels(sheet: &[u8], columns: usize, count: usize) -> Vec<f64> {
    use std::process::{Command, Stdio};
    let mut ffmpeg = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "mjpeg", "-i", "-", "-pix_fmt", "gray"])
        .args(["-f", "rawvideo", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (mut input, sheet) = (ffmpeg.stdin.take().unwrap(), sheet.to_vec());
    let feed = std::thread::spawn(move || io::Write::write_all(&mut input, &sheet));
    let out = ffmpeg.wait_with_output().unwrap().stdout;
    feed.join().unwrap().unwrap();
    let width = columns * 640;
    assert_eq!(out.len(), width * count.div_ceil(columns) * 360);
    let mean = |n: usize| {
        let (x, y) = (n % columns * 640, n / columns * 360);
        let rows = (y..y + 360).flat_map(|y| &out[y * width + x..][..640]);
        rows.map(|b| f64::from(*b)).sum::<f64>() / (640. * 360.)
    };
    (0..count).map(mean).collect()
}

#[tokio::test]
async fn nothing_leaves_that_was_not_seen_with_its_margin() {
    let sdk = Sdk::new("ack");
    let r = Recorder::default();
    let delivery = sdk.with(r.clone());
    let mut v = Viewer::with(film().await, settings("fake_normal"), delivery).await;
    v.shown = r.shown.clone();
    v.rate = 8;
    v.send("playing").await;
    v.join(live(TARGET)).await.unwrap();
    // What each event depends on, as far as it can be seen before it leaves.
    let mut needs = std::collections::HashMap::new();
    let mut play = async |v: &mut Viewer, to: u64| {
        while v.at < to {
            v.play((v.at + 800).min(to)).await;
            for c in v.verify().await {
                let d = c.event.dependency;
                needs.insert((d.start.0, d.end.0), d.required_until.0);
            }
        }
    };
    play(&mut v, 20_000).await;
    // One notification is lost, so nobody knows what was shown meanwhile.
    let gap = (v.at, v.at + 5000);
    v.seq += 1;
    v.at = gap.1;
    v.send("heartbeat").await;
    v.from = v.at;
    play(&mut v, 44_000).await;
    // Then the page falls silent, without a word.
    let silent = Instant::now();
    sleep(Duration::from_millis(4200)).await;

    let left = r.left.lock().unwrap().clone();
    assert!(
        left.iter()
            .all(|l| l.at.duration_since(silent) < Duration::from_millis(3200))
    );
    let (mut known, mut pictures, mut speech) = (0, 0, 0);
    for l in &left {
        // Half a second of real time at eight times the speed.
        let open = l.shown.saturating_sub(4000);
        let all = moments(&l.parcel);
        for (from, to) in &all {
            assert!(*to <= open, "{from}..{to} at {}", l.shown);
            assert!(*to <= gap.0 || *from >= gap.1, "{from}..{to} in {gap:?}");
            speech += usize::from(from < to);
            if let Some(until) = needs.get(&(*from, *to)) {
                assert!(*until <= open, "{until} at {}", l.shown);
                known += 1;
            }
        }
        // Every panel shows the moment that it claims. White for four seconds, then black.
        let Some(sheet) = &l.parcel.sheet else {
            continue;
        };
        let data = data(&l.parcel);
        let about = data.iter().find(|v| v["sheet"].is_object()).unwrap();
        let times: Vec<_> = data.iter().filter_map(|v| v["t_ms"].as_u64()).collect();
        assert_eq!(about["sheet"]["panels"], times.len());
        let columns = about["sheet"]["columns"].as_u64().unwrap() as usize;
        for (t, light) in times.iter().zip(panels(sheet, columns, times.len())) {
            assert_eq!(light > 128., t % 8000 < 4000, "{t} {light}");
            pictures += 1;
        }
    }
    println!(
        "{} deliveries, {pictures} pictures, {speech} utterances, {known} with their dependency",
        left.len()
    );
    assert!(pictures >= 3 && speech >= 2 && known >= 3);
}

#[tokio::test]
async fn no_seek_is_ever_overtaken() {
    let sdk = Sdk::new("ack");
    let r = Recorder::default();
    let mut delivery = sdk.with(r.clone());
    delivery.pacing = Pacing {
        least: Duration::ZERO,
        target: Duration::ZERO,
        most: Duration::ZERO,
        poll: Duration::from_millis(1),
    };
    let mut v = viewer(delivery).await;
    v.join(live(TARGET)).await.unwrap();
    v.play(9000).await;
    for n in 0..60 {
        let place = n * 7919 % 30_000;
        v.seeking(place).await;
        // The server has answered, so from now on nothing may start.
        r.closed.store(true, Ordering::SeqCst);
        sleep(Duration::from_millis(15)).await;
        r.closed.store(false, Ordering::SeqCst);
        r.floor.store(place, Ordering::SeqCst);
        v.send("seeked").await;
        // Into every stage of the next delivery: composing, recording, starting.
        sleep(Duration::from_millis(n % 12)).await;
        if n % 15 == 14 {
            v.play(place + 9000).await;
        }
    }
    let before = r.left.lock().unwrap().len();
    v.play(v.at + 9000).await;
    let seen = || {
        let left = r.left.lock().unwrap();
        left[before..]
            .iter()
            .any(|l| !moments(&l.parcel).is_empty())
    };
    v.wait("an event", seen).await;
    v.theater.stop(&v.session).await.unwrap();
    r.closed.store(true, Ordering::SeqCst);
    sleep(Duration::from_millis(500)).await;
    let left = r.left.lock().unwrap().clone();
    assert!(left.iter().all(|l| !l.closed));
    let mut events = 0;
    for l in &left {
        for (from, _) in moments(&l.parcel) {
            assert!(from >= l.floor, "{from} from before {}", l.floor);
            events += 1;
        }
    }
    let journal = sdk.records("muse.journal");
    let count = |key: &str, what: &str| journal.iter().filter(|r| r[key] == what).count();
    let withdrawn = count("end", "not_sent");
    println!(
        "{} left with {events} events, {withdrawn} withdrawn",
        left.len()
    );
    assert!(left.len() >= 10 && events > 0 && withdrawn >= 1);
    assert_eq!(
        (count("end", "acknowledged"), count("end", "unknown")),
        (left.len(), 0)
    );
}

#[tokio::test]
async fn comments_are_bounded_and_new_ones_still_arrive() {
    let calls = Arc::new(AtomicU64::new(0));
    let n = calls.clone();
    let mock = MockAdapter::scripted(move |p| {
        // Every tenth answer is a bare acknowledgement.
        let n = n.fetch_add(1, Ordering::SeqCst) + 1;
        let remark = if n % 10 == 0 {
            String::new()
        } else {
            format!("\n感想{n}")
        };
        (
            Duration::ZERO,
            Outcome::Reply(format!("{}{remark}", p.ack.as_ref().unwrap())),
        )
    });
    let delivery = delivery::Settings {
        mock,
        pacing: Pacing {
            least: Duration::ZERO,
            target: Duration::ZERO,
            most: Duration::ZERO,
            poll: Duration::from_millis(1),
        },
        ..delivery::Settings::default()
    };
    let mut v = viewer(delivery).await;
    // At rest there is nothing but what this test says.
    v.send("pause").await;
    v.join(Join::default()).await.unwrap();
    let say = async |v: &mut Viewer, n: u64| {
        let title = Some(format!("{n}"));
        let work = Work {
            title,
            ..Work::default()
        };
        v.theater.describe(&v.session, work).await.unwrap();
        while calls.load(Ordering::SeqCst) < n {
            sleep(Duration::from_millis(1)).await;
        }
        if n % 50 == 0 {
            v.send("heartbeat").await;
        }
    };
    let base = format!("/api/joint/{}/comments", v.session);
    for n in 2..=600 {
        say(&mut v, n).await;
        if n == 100 {
            let (_, r) = v.http("GET", &base, None).await;
            assert_eq!((&r["missed"], &r["oldest_id"]), (&json!(0), &json!(1)));
        }
    }
    v.until(|s| !s.backlog.in_flight).await;
    // 600 answers, 60 of them bare: comments 1 to 540, of which the last 500 are kept.
    let get = async |after: u64| {
        let (code, r) = v.http("GET", &format!("{base}?after={after}"), None).await;
        let ids = r["comments"].as_array().unwrap().iter();
        let ids: Vec<_> = ids.map(|c| c["comment_id"].as_u64().unwrap()).collect();
        assert_eq!(
            (code, &r["oldest_id"], &r["latest_id"]),
            (200, &json!(41), &json!(540))
        );
        (ids, r["missed"].as_u64().unwrap())
    };
    let kept = |from: u64| (from..=540).collect::<Vec<_>>();
    assert_eq!(get(0).await, (kept(41), 40));
    assert_eq!(get(10).await, (kept(41), 30));
    // Right in front of the oldest one nothing is missing.
    assert_eq!(get(40).await, (kept(41), 0));
    assert_eq!(get(538).await, (kept(539), 0));
    assert_eq!(get(540).await, (vec![], 0));
    assert_eq!(get(u64::MAX).await, (vec![], 0));
    say(&mut v, 601).await;
    v.until(|s| !s.backlog.in_flight).await;
    let (_, r) = v.http("GET", &format!("{base}?after=540"), None).await;
    let new = r["comments"].as_array().unwrap();
    assert_eq!(
        (new.len(), &new[0]["comment_id"], &new[0]["text"]),
        (1, &json!(541), &json!("感想601"))
    );
    // Nothing of it is seen from another session.
    let other = v.theater.open(&v.media).await.unwrap();
    let (_, r) = v
        .http("GET", &format!("/api/joint/{other}/comments"), None)
        .await;
    assert_eq!((&r["comments"], &r["missed"]), (&json!([]), &json!(0)));
}

#[tokio::test]
async fn nothing_about_the_work_has_to_be_told() {
    let cases = [
        // Left out, null, empty, and in part.
        (None, "fixture", "natural", "per_scene"),
        (Some(Value::Null), "fixture", "natural", "per_scene"),
        (
            Some(json!({"work":null,"traits":null,"commentary":null})),
            "fixture",
            "natural",
            "per_scene",
        ),
        (
            Some(
                json!({"work":{"viewing_id":"","title":"","broadcast_date":"","kind":null},
                "commentary":{"mode":null}}),
            ),
            "fixture",
            "natural",
            "per_scene",
        ),
        (
            Some(
                json!({"work":{"viewing_id":"わたしの記録"},"traits":{"captions":true},
                "commentary":{"style":"running"}}),
            ),
            "わたしの記録",
            "natural",
            "running",
        ),
    ];
    let run = async |(context, id, mode, style): (Option<Value>, &str, &str, &str)| {
        let (delivery, log) = mock(300);
        let mut v = viewer(delivery).await;
        let mut ask = json!({"session_id":v.session,"action":"start","epoch":0,
            "live":false,"side":null});
        if let Some(context) = &context {
            ask["context"] = context.clone();
        }
        let (code, body) = v.http("POST", "/api/joint", Some(ask)).await;
        assert_eq!(code, 202, "{context:?} {body}");
        v.from = v.at;
        v.play(12_000).await;
        v.wait("pictures", || {
            log.all().iter().any(|(_, p)| p.sheet.is_some())
        })
        .await;
        let all = log.all();
        let h = &data(&all[0].1)[0];
        assert_eq!(
            (&h["type"], &h["work"]["viewing_id"]),
            (&json!("SESSION_START"), &json!(id))
        );
        assert_eq!(
            (&h["commentary"]["mode"], &h["commentary"]["style"]),
            (&json!(mode), &json!(style))
        );
        for field in ["title", "episode", "broadcast_date", "genre", "kind"] {
            assert_eq!(h["work"].get(field), Some(&Value::Null), "{field}");
        }
        assert_eq!(h["traits"]["audio_description"], Value::Null);
        assert_eq!(all.iter().filter(|(_, p)| moments(p).is_empty()).count(), 1);
        // Pictures follow only after the header was answered.
        assert!(all[1].0 - all[0].0 >= Duration::from_millis(300));
    };
    for case in cases {
        run(case).await;
    }
}
