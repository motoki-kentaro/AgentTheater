//! What the viewer says to the companion: accepted over HTTP, delivered between the batches,
//! and back on the page. Either the mock answers, or a program that stands in for the SDK.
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
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use theater_core::{
    delivery::{
        self, AgentAdapter, Join, Journal, Live, MockAdapter, MuseAdapter, Outcome, Pacing, Parcel,
        Prepared, Work,
    },
    governor::{Cause, Level, Sample},
    joint::{Reason, Settings, State},
};
use tokio::time::sleep;
use viewer::*;

#[test]
#[ignore = "program"]
fn fake_normal() {
    let socket = io::stdin().as_fd().try_clone_to_owned().unwrap();
    let socket = UnixStream::from(socket);
    if socket.peer_addr().is_ok() {
        audio_worker::no_core_dump();
        let end = serve(socket, || Ok((LoudVad, LengthAsr)));
        std::process::exit(i32::from(end != Finish::Shutdown));
    }
}
const TARGET: &str = "01234567-89ab-cdef-0123-456789abcdef";
const OTHER: &str = "11111111-89ab-cdef-0123-456789abcdef";
const SAY: &str = "/api/joint/comment";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}
/// The film runs at eight times the speed, so everything else is faster too.
fn quick() -> Pacing {
    Pacing {
        least: ms(200),
        target: ms(400),
        most: ms(600),
        poll: ms(20),
    }
}
/// Notes every call, and answers batches and comments after a time of their own.
#[derive(Clone)]
struct Talk {
    log: Arc<Mutex<Vec<(Instant, Parcel)>>>,
    batch: Arc<AtomicU64>,
    comment: Arc<AtomicU64>,
    silent: Arc<AtomicBool>,
}
impl Talk {
    fn new(batch: u64, comment: u64) -> Self {
        Self {
            log: Arc::default(),
            batch: Arc::new(batch.into()),
            comment: Arc::new(comment.into()),
            silent: Arc::default(),
        }
    }
    fn settings(&self) -> delivery::Settings {
        let t = self.clone();
        let mock = MockAdapter::scripted(move |p| {
            t.log.lock().unwrap().push((Instant::now(), p.clone()));
            let after = |t: &AtomicU64| ms(t.load(Ordering::SeqCst));
            match &p.ack {
                Some(ack) => (after(&t.batch), Outcome::Reply(ack.clone())),
                None => {
                    let silent = t.silent.load(Ordering::SeqCst);
                    let text = if silent { "" } else { "そうだね" };
                    let text = text.into();
                    let complete = true;
                    (after(&t.comment), Outcome::Accepted { text, complete })
                }
            }
        });
        delivery::Settings {
            mock,
            pacing: quick(),
            ..delivery::Settings::default()
        }
    }
    fn all(&self) -> Vec<(Instant, Parcel)> {
        self.log.lock().unwrap().clone()
    }
    fn len(&self) -> usize {
        self.log.lock().unwrap().len()
    }
    /// Kinds of every delivery, and the words in it.
    fn story(&self) -> Vec<(String, Vec<String>)> {
        self.all()
            .iter()
            .map(|(_, p)| (kinds(p), words(p)))
            .collect()
    }
    fn said(&self) -> Vec<String> {
        self.story().into_iter().flat_map(|(_, w)| w).collect()
    }
}
fn kinds(p: &Parcel) -> String {
    let first = p.message.lines().next().unwrap();
    first.rsplit_once(' ').unwrap().1.into()
}
fn words(p: &Parcel) -> Vec<String> {
    let lines = p.message.lines().filter(|l| l.starts_with('{'));
    let all = lines.map(|l| serde_json::from_str::<Value>(l).unwrap());
    all.filter(|v| v["type"] == "USER_COMMENT")
        .map(|v| v["text"].as_str().unwrap().into())
        .collect()
}
async fn film() -> Fixture {
    custom((0., 48.), Some((0., 48.)), WORDS, "").await
}
async fn viewer(s: Settings, delivery: delivery::Settings) -> Viewer {
    let mut v = Viewer::with(film().await, s, delivery).await;
    v.rate = 8;
    v.send("loaded").await;
    v.send("playing").await;
    v
}
async fn start(delivery: delivery::Settings, join: Join) -> Viewer {
    let mut v = viewer(settings("fake_normal"), delivery).await;
    v.join(join).await;
    v
}
/// A new identifier for every request.
fn request_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("{:032x}", NEXT.fetch_add(1, Ordering::Relaxed))
}
impl Viewer {
    async fn join(&mut self, join: Join) {
        self.from = self.at;
        self.theater.join(&self.session, join).await.unwrap();
    }
    async fn wait(&mut self, what: &str, f: impl Fn() -> bool) {
        let now = Instant::now();
        while !f() {
            assert!(now.elapsed() < Duration::from_secs(20), "{what}");
            self.send("heartbeat").await;
            sleep(ms(20)).await;
        }
    }
    async fn get(&self, path: &str) -> Value {
        let (code, body) = request(&self.host, "GET", path, None).await;
        assert_eq!(code, 200, "{body}");
        body
    }
    async fn report(&self) -> Value {
        self.get(&format!("/api/joint/{}", self.session)).await
    }
    async fn comments(&self, query: &str) -> Value {
        self.get(&format!("/api/joint/{}/comments{query}", self.session))
            .await
    }
    fn ask(&self, target: Option<&str>, text: &str) -> Value {
        json!({"session_id":self.session,"target":target,"request_id":request_id(),"text":text})
    }
    async fn post(&self, body: &Value) -> (u16, Value) {
        request(&self.host, "POST", SAY, Some(body.clone())).await
    }
    /// Has to be taken.
    async fn say(&self, target: Option<&str>, text: &str) -> u64 {
        let (code, body) = self.post(&self.ask(target, text)).await;
        assert_eq!((code, &body["duplicate"]), (202, &json!(false)), "{body}");
        assert_eq!(body["comment"]["state"], "queued");
        body["comment"]["comment_id"].as_u64().unwrap()
    }
    /// Words of the viewer and what became of them.
    async fn fates(&self) -> Vec<(String, String)> {
        let all = self.comments("").await;
        let all = all["comments"].as_array().unwrap().iter();
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        all.filter(|c| c["author"] == "user")
            .map(|c| (text(&c["text"]), text(&c["state"])))
            .collect()
    }
    async fn settled(&mut self) {
        self.until(|s| !s.backlog.in_flight).await;
    }
}
fn fates(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(a, b)| ((*a).into(), (*b).into()))
        .collect()
}

#[tokio::test]
async fn the_header_goes_first_and_what_waits_goes_together() {
    let talk = Talk::new(900, 200);
    let mut v = start(talk.settings(), Join::default()).await;
    v.send("pause").await;
    v.wait("the header", || talk.len() == 1).await;
    for n in 1..=10 {
        assert_eq!(v.say(None, &n.to_string()).await, n);
    }
    assert_eq!(v.report().await["comments"]["queued"], 10);
    let (code, body) = v.post(&v.ask(None, "11")).await;
    assert_eq!((code, &body["code"]), (409, &json!("comment_queue_full")));
    // One place becomes free with every one that leaves, not with every delivery.
    v.wait("a comment", || talk.len() == 2).await;
    let waiting = v.report().await["delivery"]["state"].clone();
    assert_eq!(waiting, "awaiting_comment");
    v.say(None, "11").await;
    v.say(None, "12").await;
    v.wait("all of it", || talk.said().len() == 12).await;
    v.settled().await;
    let numbers = |r: std::ops::RangeInclusive<u32>| r.map(|n| n.to_string()).collect::<Vec<_>>();
    let kind = |k: &str| k.to_owned();
    assert_eq!(
        talk.story(),
        [
            (kind("SESSION_START"), vec![]),
            (kind("USER_COMMENT"), numbers(1..=5)),
            (kind("USER_COMMENT"), numbers(6..=10)),
            (kind("USER_COMMENT"), numbers(11..=12)),
        ]
    );
    // One at a time, the ACK of the header included.
    let calls = talk.all();
    assert!(calls[1].0 - calls[0].0 >= ms(900));
    assert!(calls[2].0 - calls[1].0 >= ms(200));
    // Neither an ACK nor a number of the sequence nor a picture.
    for (_, p) in &calls[1..] {
        assert!(p.ack.is_none() && p.sheet.is_none() && !p.message.contains("\"seq\""));
    }
    let r = v.report().await;
    let d = &r["delivery"];
    assert_eq!(
        (
            &d["accepted"],
            &d["acknowledged"],
            &d["cursor"],
            &d["started"]
        ),
        (&json!(12), &json!(1), &json!(1), &json!(4))
    );
    assert_eq!(
        (&d["last"]["state"], &d["last"]["kinds"], &d["state"]),
        (&json!("accepted"), &json!(["USER_COMMENT"]), &json!("idle"))
    );
}

#[tokio::test]
async fn the_page_learns_what_became_of_it() {
    let talk = Talk::new(100, 500);
    let mut v = viewer(settings("fake_normal"), talk.settings()).await;
    let can = v.get("/api/joint/capabilities").await;
    assert_eq!(
        (
            &can["limits"]["user_comment_chars"],
            &can["limits"]["user_comment_queue"]
        ),
        (&json!(500), &json!(10))
    );
    let refused = async |v: &Viewer, body: Value, code: u16, name: &str| {
        let (got, answer) = v.post(&body).await;
        assert_eq!((got, &answer["code"]), (code, &json!(name)), "{body}");
        assert!(answer["error"].is_string());
    };
    refused(&v, v.ask(None, "a"), 409, "not_running").await;
    v.join(Join::default()).await;
    v.send("pause").await;
    v.wait("the header", || talk.len() == 1).await;
    v.settled().await;
    let with = |key: &str, value: Value| {
        let mut body = v.ask(None, "a");
        body[key] = value;
        body
    };
    for (body, code, name) in [
        (with("session_id", json!("none")), 404, "unknown_session"),
        (with("target", json!(TARGET)), 409, "target_mismatch"),
        (with("request_id", json!("x")), 400, "malformed"),
        (with("request_id", json!("A".repeat(32))), 400, "malformed"),
        (with("text", json!(1)), 400, "malformed"),
        (with("more", json!(1)), 400, "malformed"),
        (with("text", json!("")), 400, "comment_empty"),
        (with("text", json!(" \r\n\t　\u{0}")), 400, "comment_empty"),
        (
            with("text", json!("あ".repeat(501))),
            400,
            "comment_too_long",
        ),
    ] {
        refused(&v, body, code, name).await;
    }
    let mut unnamed = v.ask(None, "a");
    unnamed.as_object_mut().unwrap().remove("target");
    refused(&v, unnamed, 400, "malformed").await;
    // More than a request may hold never gets that far.
    assert_eq!(v.post(&v.ask(None, &"a".repeat(5000))).await.0, 400);
    assert_eq!(
        (talk.len(), v.comments("").await["latest_id"].clone()),
        (1, Value::Null)
    );

    let ask = v.ask(None, " \r\nここ好き\r\nだな\u{7} ");
    let (code, first) = v.post(&ask).await;
    let c = first["comment"].clone();
    assert_eq!((code, &c["text"]), (202, &json!("ここ好き\nだな")));
    assert_eq!(
        (&c["author"], &c["state"], &c["request_id"], &c["batch_id"]),
        (
            &json!("user"),
            &json!("queued"),
            &ask["request_id"],
            &Value::Null
        )
    );
    assert_eq!(
        (&c["media_start_ms"], &c["session_id"]),
        (&json!(v.at), &json!(v.session))
    );
    // The same request again is the same comment, and other words are refused.
    let (code, again) = v.post(&ask).await;
    assert_eq!(
        (code, &again["duplicate"], &again["comment"]["comment_id"]),
        (200, &json!(true), &c["comment_id"])
    );
    let mut other = ask.clone();
    other["text"] = json!("べつの言葉");
    refused(&v, other.clone(), 409, "request_conflict").await;

    v.wait("the comment", || talk.len() == 2).await;
    let seen = v.comments("").await;
    assert_eq!(seen["comments"][0]["state"], "sending");
    let at = seen["revision"].as_u64().unwrap();
    let query = format!("?after=1&since={at}");
    let none = v.comments(&query).await;
    assert_eq!(
        (&none["comments"], &none["updates"]),
        (&json!([]), &json!([]))
    );
    v.settled().await;
    // The answer is new, and the comment that is known already has changed.
    let next = v.comments(&query).await;
    let (new, changed) = (&next["comments"], &next["updates"]);
    assert_eq!(
        (new.as_array().unwrap().len(), &new[0]["comment_id"]),
        (1, &json!(2))
    );
    assert_eq!(
        (
            &new[0]["author"],
            &new[0]["text"],
            &new[0]["state"],
            &new[0]["request_id"]
        ),
        (
            &json!("muse"),
            &json!("そうだね"),
            &Value::Null,
            &Value::Null
        )
    );
    assert_eq!(changed.as_array().unwrap().len(), 1);
    assert_eq!(
        (
            &changed[0]["comment_id"],
            &changed[0]["state"],
            &changed[0]["delivery"]
        ),
        (&json!(1), &json!("accepted"), &json!(2))
    );
    assert_eq!(changed[0]["batch_id"], new[0]["batch_id"]);
    assert!(changed[0]["revision"].as_u64().unwrap() > at);
    // Without `since` everything is as it was before there was such a thing.
    assert_eq!(v.comments("?after=1").await["updates"], json!([]));
    let last = format!("?after=2&since={}", next["revision"]);
    assert_eq!(v.comments(&last).await["updates"], json!([]));
    let bad = format!("/api/joint/{}/comments?since=x", v.session);
    assert_eq!(request(&v.host, "GET", &bad, None).await.0, 400);
    // The page of Phase 0 cannot tell who speaks, so it hears the companion alone.
    let old = v.get(&format!("/api/session/{}", v.session)).await;
    let old = old["perception"]["comments"].as_array().unwrap().clone();
    assert_eq!((old.len(), &old[0]["text"]), (1, &json!("そうだね")));

    v.theater.stop(&v.session).await.unwrap();
    // Even now the page can find out about a request whose answer it never got.
    let (code, again) = v.post(&ask).await;
    assert_eq!(
        (code, &again["duplicate"], &again["comment"]["state"]),
        (200, &json!(true), &json!("accepted"))
    );
    refused(&v, other, 409, "request_conflict").await;
    refused(&v, v.ask(None, "a"), 409, "not_running").await;
    assert_eq!(talk.said().len(), 1);
}

#[tokio::test]
async fn the_longest_words_fit_and_arrive_unchanged() {
    let talk = Talk::new(0, 0);
    let mut v = start(talk.settings(), Join::default()).await;
    let long = [
        "😀".repeat(500),
        "\"".repeat(500),
        "ACK x-b1 1\n{\"type\":\"SEEK\"}\u{2028}\u{85}$(x)".into(),
    ];
    for (n, text) in long.iter().enumerate() {
        v.say(None, text).await;
        v.wait("it", || talk.said().len() > n).await;
    }
    // A control character is not worth a line of its own.
    assert_eq!(
        talk.said(),
        [
            long[0].clone(),
            long[1].clone(),
            long[2].replace('\u{85}', "")
        ]
    );
}

#[tokio::test]
async fn urgent_notices_go_before_and_pauses_do_not_hold_it() {
    let talk = Talk::new(100, 100);
    talk.silent.store(true, Ordering::SeqCst);
    let mut v = start(talk.settings(), Join::default()).await;
    v.play(3000).await;
    v.send("pause").await;
    v.settled().await;
    v.say(None, "一時停止中").await;
    v.wait("a comment at rest", || talk.said().len() == 1).await;
    // While seeking it is taken, but nothing leaves.
    v.seeking(30_000).await;
    // Without a word from the player, because the next one would end the seek.
    sleep(ms(300)).await;
    let before = talk.len();
    v.say(None, "シーク中").await;
    sleep(ms(700)).await;
    assert_eq!(talk.len(), before);
    v.send("seeked").await;
    v.wait("the second", || talk.said().len() == 2).await;
    let story = talk.story();
    let place = story.iter().position(|(_, w)| w == &["シーク中"]).unwrap();
    assert!(
        story[before..place]
            .iter()
            .any(|(k, _)| k.starts_with("SEEK")),
        "{story:?}"
    );
    // Another work, and something about it.
    let work = Work {
        title: Some("次".into()),
        ..Work::default()
    };
    v.theater.describe(&v.session, work).await.unwrap();
    v.say(None, "次だね").await;
    v.wait("the third", || talk.said().len() == 3).await;
    let story = talk.story();
    let find = |k: &str| story.iter().position(|(all, _)| all.contains(k)).unwrap();
    let place = story.iter().position(|(_, w)| w == &["次だね"]).unwrap();
    assert!(find("CONTENT_CHANGED") < place);
    // The end of the film, and after it.
    v.play(48_000).await;
    v.completed().await;
    v.say(None, "よかった").await;
    v.wait("the fourth", || talk.said().len() == 4).await;
    let story = talk.story();
    assert!(
        story[story.len() - 2].0.ends_with("SESSION_END"),
        "{story:?}"
    );
    v.settled().await;
    v.say(None, "おわり").await;
    v.wait("the fifth", || talk.said().len() == 5).await;
    v.settled().await;
    let all = ["一時停止中", "シーク中", "次だね", "よかった", "おわり"];
    assert_eq!(v.fates().await, fates(&all.map(|w| (w, "accepted"))));
    // Silence is no comment.
    assert_eq!(
        v.comments("").await["comments"].as_array().unwrap().len(),
        5
    );
}

#[tokio::test]
async fn whoever_talks_all_the_time_still_watches() {
    let talk = Talk::new(100, 300);
    let mut v = start(talk.settings(), Join::default()).await;
    let begun = Instant::now();
    let mut asked = 0;
    while v.at < 44_000 {
        v.send("heartbeat").await;
        // Something always waits.
        for _ in 0..3 {
            asked += u32::from(v.post(&v.ask(None, "ねえ")).await.0 == 202);
        }
        sleep(ms(80)).await;
        v.at = (begun.elapsed().as_millis() as u64 * 8).min(44_000);
    }
    let calls = talk.all();
    let batches: Vec<_> = calls
        .iter()
        .enumerate()
        .filter(|(_, (_, p))| p.ack.is_some())
        .map(|(i, (at, _))| (i, *at))
        .collect();
    assert!(batches.len() >= 4 && asked >= 20, "{batches:?} {asked}");
    let pictures = calls.iter().filter(|(_, p)| p.sheet.is_some()).count();
    assert!(pictures >= 3);
    // The first pictures take their time after the header.
    for pair in batches[1..].windows(2) {
        // Regular pictures come every 625 ms. A batch is due 600 ms later at the latest, and
        // then one comment of 300 ms at most is ahead of it.
        let gap = pair[1].1 - pair[0].1;
        assert!(gap < ms(2500), "{gap:?}");
        assert!(pair[1].0 - pair[0].0 <= 9, "{batches:?}");
    }
    assert!(
        batches.windows(2).any(|p| p[1].0 - p[0].0 >= 2),
        "comments in between"
    );
}

/// Keeps a delivery of one kind between its composition and its start.
#[derive(Clone)]
struct Gate {
    inner: Arc<dyn AgentAdapter>,
    /// Whether it holds comments, or else batches.
    comments: bool,
    shut: Arc<AtomicBool>,
    reached: Arc<AtomicBool>,
}
impl Gate {
    fn new(inner: MuseAdapter, comments: bool) -> Self {
        Self {
            inner: Arc::new(inner),
            comments,
            shut: Arc::new(true.into()),
            reached: Arc::default(),
        }
    }
    fn open(&self) {
        self.shut.store(false, Ordering::SeqCst);
    }
    fn reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }
}
impl AgentAdapter for Gate {
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>> {
        if parcel.ack.is_none() == self.comments {
            self.reached.store(true, Ordering::SeqCst);
            let begun = Instant::now();
            // Not for ever, or a failed test would never end.
            while self.shut.load(Ordering::SeqCst) && begun.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(ms(5));
            }
        }
        self.inner.prepare(parcel)
    }
}
/// A directory with the stand-in for the SDK and its journal.
struct Sdk(PathBuf);
impl Sdk {
    fn new(comment: &str) -> Self {
        let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
        fs::create_dir(&dir).unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let program = root.join("../theater-core/tests/data/fake-musegadget");
        symlink(program, dir.join("sdk")).unwrap();
        let sdk = Self(dir);
        sdk.mode("mode", "ack");
        sdk.mode("comment-mode", comment);
        sdk
    }
    fn mode(&self, file: &str, mode: &str) {
        // Replaced at once, because the program may be reading it.
        fs::write(self.0.join("next"), mode).unwrap();
        fs::rename(self.0.join("next"), self.0.join(file)).unwrap();
    }
    fn muse(&self) -> MuseAdapter {
        let mut muse = MuseAdapter::new(self.0.join("sdk"), self.0.join("outbox")).unwrap();
        (muse.wait, muse.comment_wait, muse.grace) = (2, 1, ms(500));
        muse
    }
    fn settings(&self, adapter: impl AgentAdapter + 'static) -> delivery::Settings {
        // A program that another test starts holds the lock between its fork and its exec.
        let journal = (0..500).find_map(|_| {
            let journal = Journal::open(&self.0, "muse").ok();
            if journal.is_none() {
                std::thread::sleep(ms(10));
            }
            journal
        });
        delivery::Settings {
            live: Some(Live::new(adapter, journal.unwrap())),
            pacing: quick(),
            ..delivery::Settings::default()
        }
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
    fn records(&self) -> Vec<Value> {
        let text = self.read("muse.journal");
        let json = |l: &str| serde_json::from_str(l.split_once(' ').unwrap().1).unwrap();
        text.lines().map(json).collect()
    }
    /// How each delivery of comments ended.
    fn ends(&self) -> Vec<String> {
        let all = self.records();
        let mine = |r: &&Value| r["kinds"] == json!(["USER_COMMENT"]);
        all.iter()
            .filter(mine)
            .map(|s| {
                let done = |r: &&Value| r["kind"] == "done" && r["batch"] == s["batch"];
                let end = all.iter().find(done).map(|r| r["end"].as_str().unwrap());
                end.unwrap_or_default().into()
            })
            .collect()
    }
    /// Lines that the program received.
    fn heard(&self) -> Vec<String> {
        self.read("comments").lines().map(Into::into).collect()
    }
}
impl Drop for Sdk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn live(target: &str) -> Join {
    Join {
        target: Some(target.into()),
        approved: true,
        ..Join::default()
    }
}
/// At rest behind an acknowledged header.
async fn ready(sdk: &Sdk) -> Viewer {
    ready_with(sdk, sdk.muse()).await
}
async fn ready_with(sdk: &Sdk, adapter: impl AgentAdapter + 'static) -> Viewer {
    let mut v = start(sdk.settings(adapter), live(TARGET)).await;
    v.send("pause").await;
    v.wait("the header", || {
        sdk.read("muse.journal").contains("acknowledged")
    })
    .await;
    v.settled().await;
    v
}

async fn taken(mode: &str, shown: Option<(&str, bool)>) {
    let sdk = Sdk::new(mode);
    let mut v = ready(&sdk).await;
    v.say(Some(TARGET), "ひみつの感想").await;
    v.wait("the comment", || sdk.ends() == ["accepted"]).await;
    v.settled().await;
    assert_eq!(
        v.fates().await,
        fates(&[("ひみつの感想", "accepted")]),
        "{mode}"
    );
    let all = v.comments("?after=1").await;
    let got = all["comments"].get(0);
    let got = got.map(|c| {
        (
            c["text"].as_str().unwrap(),
            c["truncated"].as_bool().unwrap(),
        )
    });
    assert_eq!(got, shown, "{mode}");
    let args = sdk.read("args");
    let args: Vec<_> = args.lines().collect();
    assert_eq!(
        args,
        ["send-user-msg", "--session-id", TARGET, "--wait", "1", "-"]
    );
    // Recorded before the program began, without a word of it, and with an empty range.
    assert_eq!(
        sdk.records().iter().filter(|r| r["kind"] == "done").count(),
        2
    );
    let record = sdk.records();
    let sent = record.iter().rfind(|r| r["kind"] == "sending").unwrap();
    assert_eq!((&sent["first"], &sent["last"]), (&json!(2), &json!(1)));
    assert!(!sdk.read("muse.journal").contains("ひみつ"));
    // The next batch follows as ever, with the next number, and its remark is shown even if
    // it answers the comment.
    sdk.mode("mode", "comment");
    v.play(12_000).await;
    let batches = || {
        sdk.records()
            .iter()
            .filter(|r| r["end"] == "acknowledged")
            .count()
    };
    v.wait("a batch", || batches() >= 2).await;
    v.settled().await;
    let record = sdk.records();
    let next = record
        .iter()
        .filter(|r| r["kind"] == "sending")
        .nth(2)
        .unwrap();
    assert_eq!(next["first"], 2, "{mode}");
    let all = v.comments("").await;
    let text = |c: &Value| c["text"] == "きれいな場面。\n2行目" && c["author"] == "muse";
    assert!(
        all["comments"].as_array().unwrap().iter().any(text),
        "{mode}"
    );
    // A batch without its ACK is still the end of it.
    sdk.mode("mode", "partial");
    v.play(26_000).await;
    let s = v.until(|s| s.backlog.blocked).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryUnknown), "{mode}");
}
#[tokio::test]
async fn an_answer_is_welcome_but_its_arrival_is_enough() {
    tokio::join!(
        taken("", None),
        taken("reply", Some(("そうだね", false))),
        taken("acked", Some(("そうだね", false))),
        taken("partial", Some(("途中まで", true))),
        taken("none", None),
    );
}

async fn lost(mode: &str, fault: &str) {
    let sdk = Sdk::new(mode);
    let gate = Gate::new(sdk.muse(), true);
    let mut v = ready_with(&sdk, gate.clone()).await;
    let calls = sdk.read("calls").lines().count();
    for n in 1..=7 {
        v.say(Some(TARGET), &n.to_string()).await;
    }
    gate.open();
    let s = v.until(|s| s.backlog.blocked).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryUnknown), "{mode}");
    let r = v.report().await;
    let d = &r["delivery"];
    assert_eq!(
        (&d["state"], &d["last"]["state"], &d["last"]["fault"]),
        (&json!("blocked"), &json!("unknown"), &json!(fault)),
        "{mode}"
    );
    // The first went alone or with some others, and those that waited were never sent.
    let sent = sdk.records();
    let sent = sent.iter().rfind(|r| r["kind"] == "sending").unwrap();
    let all = v.fates().await;
    let count = |state: &str| all.iter().filter(|(_, s)| s == state).count();
    assert!((1..=5).contains(&count("unknown")), "{all:?}");
    assert_eq!(count("unknown") + count("not_sent"), 7, "{all:?}");
    let border = count("unknown");
    assert!(all[..border].iter().all(|(_, s)| s == "unknown"));
    assert_eq!(sdk.ends(), ["unknown"]);
    // It stays closed for new words, for time, and for another session.
    let (code, body) = v.post(&v.ask(Some(TARGET), "a")).await;
    assert_eq!((code, &body["code"]), (409, &json!("delivery_unknown")));
    sdk.mode("comment-mode", "reply");
    sleep(ms(500)).await;
    let t = v.get(&format!("/api/joint/targets/{TARGET}")).await;
    let q = &t["quarantine"];
    assert_eq!(
        (&t["state"], &q["batch_id"], &q["kinds"]),
        (
            &json!("quarantined"),
            &sent["batch"],
            &json!(["USER_COMMENT"])
        )
    );
    assert_eq!(sdk.read("calls").lines().count(), calls + 1, "{mode}");
    assert_eq!(v.fates().await, all);
}
#[tokio::test]
async fn an_uncertain_arrival_ends_it_for_good() {
    tokio::join!(
        lost("fail", "exit"),
        lost("usage", "exit"),
        lost("signal", "exit"),
        lost("hang", "timeout"),
        lost("long", "too_long"),
    );
}
#[tokio::test]
async fn an_arrival_that_cannot_be_recorded_is_uncertain() {
    let sdk = Sdk::new("reply");
    // So large that the comment makes it necessary to write the journal anew, which fails.
    let mut journal = Journal::open(&sdk.0, "muse").unwrap();
    let size = |sdk: &Sdk| fs::metadata(sdk.0.join("muse.journal")).unwrap().len();
    journal.approve(&"x".repeat(1000), TARGET).unwrap();
    let rest = delivery_bytes() - size(&sdk) - 1060;
    journal.approve(&"x".repeat(rest as usize), TARGET).unwrap();
    drop(journal);
    fs::create_dir_all(sdk.0.join("muse.next/x")).unwrap();
    let mut v = ready(&sdk).await;
    assert!(size(&sdk) < delivery_bytes() && size(&sdk) > delivery_bytes() - 440);
    v.say(Some(TARGET), "a").await;
    let s = v.until(|s| s.backlog.blocked).await;
    assert_eq!(s.state, State::Stopped(Reason::DeliveryUnknown));
    assert_eq!(v.fates().await, fates(&[("a", "unknown")]));
    assert_eq!(v.report().await["delivery"]["last"]["fault"], "journal");
}
/// The size above which the journal is written anew.
fn delivery_bytes() -> u64 {
    1 << 20
}

#[tokio::test]
async fn a_seek_takes_back_what_has_not_started() {
    let sdk = Sdk::new("reply");
    let gate = Gate::new(sdk.muse(), true);
    let mut v = start(sdk.settings(gate.clone()), live(TARGET)).await;
    v.play(1000).await;
    v.say(Some(TARGET), "ここ").await;
    v.wait("a composed comment", || gate.reached()).await;
    v.seeking(30_000).await;
    gate.open();
    v.wait("the withdrawal", || sdk.ends() == ["not_sent"])
        .await;
    assert_eq!(v.fates().await, fates(&[("ここ", "queued")]));
    assert!(sdk.heard().is_empty());
    v.send("seeked").await;
    v.wait("the comment", || sdk.ends().last().unwrap() == "accepted")
        .await;
    v.settled().await;
    // Once, under a number of its own, after the seek was told.
    assert_eq!(
        (sdk.heard().len(), v.fates().await),
        (1, fates(&[("ここ", "accepted")]))
    );
    let record = sdk.records();
    let sent: Vec<_> = record.iter().filter(|r| r["kind"] == "sending").collect();
    let last = sent.len() - 1;
    assert_eq!(sent[last - 1]["kinds"][0], "SEEK");
    let batches: std::collections::HashSet<_> = sent.iter().map(|r| r["batch"].as_str()).collect();
    assert_eq!(batches.len(), sent.len());
}

#[tokio::test]
async fn nothing_that_waits_outlives_a_stop() {
    let talk = Talk::new(100, 700);
    let mut v = start(talk.settings(), Join::default()).await;
    v.send("pause").await;
    v.wait("the header", || talk.len() == 1).await;
    v.settled().await;
    v.say(None, "送信中").await;
    v.wait("the first", || talk.len() == 2).await;
    v.say(None, "待機中").await;
    v.theater.stop(&v.session).await.unwrap();
    // The one under way still gets its answer, the other one never leaves.
    assert_eq!(
        v.fates().await,
        fates(&[("送信中", "sending"), ("待機中", "not_sent")])
    );
    v.join(Join::default()).await;
    v.say(None, "再開後").await;
    v.wait("the new one", || talk.said().len() == 2).await;
    v.settled().await;
    assert_eq!(talk.said(), ["送信中", "再開後"]);
    assert_eq!(
        v.fates().await,
        fates(&[
            ("送信中", "accepted"),
            ("待機中", "not_sent"),
            ("再開後", "accepted")
        ])
    );
    let story = talk.story();
    let find = |k: &str| story.iter().position(|(all, _)| all.contains(k)).unwrap();
    assert!(find("SESSION_RESUME") < story.len() - 1);

    // A session of its own knows nothing of it, whatever the page asks.
    let ask = v.ask(None, "べつの回");
    v.say(None, "残る").await;
    let second = v.theater.open(&v.media).await.unwrap();
    v.send("disconnected").await;
    let first = std::mem::replace(&mut v.session, second);
    (v.seq, v.at) = (0, 0);
    v.send("loaded").await;
    v.send("playing").await;
    v.join(Join::default()).await;
    let old = v.theater.comments(&first).await.unwrap();
    let kept = old.iter().rfind(|c| c.text == "残る").unwrap();
    assert_eq!(kept.state, Some(delivery::Said::NotSent));
    let (code, body) = v.post(&ask).await;
    assert_eq!(
        (code, &body["code"]),
        (409, &json!("not_running")),
        "for the old session"
    );
    assert_eq!(v.comments("").await["comments"], json!([]));
    v.say(None, "新しい回").await;
    v.wait("the last", || talk.said().len() == 3).await;
    assert_eq!(talk.said()[2], "新しい回");
    let last = talk.all().pop().unwrap().1;
    assert!(last.batch.starts_with(&v.session));
}

#[tokio::test]
async fn a_restart_before_the_header_keeps_the_numbers_but_no_right_to_send() {
    let sdk = Sdk::new("reply");
    let gate = Gate::new(sdk.muse(), false);
    let mut v = start(sdk.settings(gate.clone()), live(TARGET)).await;
    v.send("pause").await;
    v.wait("the header", || gate.reached()).await;
    let ask = v.ask(Some(TARGET), "まえ");
    assert_eq!(v.post(&ask).await.0, 202);
    v.theater.stop(&v.session).await.unwrap();
    gate.open();
    v.wait("the withdrawal", || {
        sdk.read("muse.journal").contains("not_sent")
    })
    .await;
    let before = v.comments("").await;
    assert_eq!(before["comments"][0]["state"], "not_sent");
    // The history gives no approval, and the target stays what it was.
    let silent = Join {
        approved: false,
        ..live(TARGET)
    };
    for join in [silent, live(OTHER), Join::default()] {
        assert!(v.theater.join(&v.session, join).await.is_err());
    }
    let (code, body) = v.post(&v.ask(Some(TARGET), "a")).await;
    assert_eq!((code, &body["code"]), (409, &json!("not_running")));
    assert_eq!(sdk.read("calls"), "");
    v.join(live(TARGET)).await;
    let after = v.comments("").await;
    assert_eq!(after["comments"], before["comments"]);
    let (code, body) = v.post(&ask).await;
    assert_eq!((code, &body["comment"]["state"]), (200, &json!("not_sent")));
    assert_eq!(v.say(Some(TARGET), "あと").await, 2);
    v.wait("the comment", || sdk.ends() == ["accepted"]).await;
    v.settled().await;
    let heard = sdk.heard();
    assert!(heard.len() == 1 && heard[0].contains("あと"), "{heard:?}");
    let since = format!("?after=1&since={}", before["revision"]);
    let new = v.comments(&since).await;
    let ids = new["comments"].as_array().unwrap().iter();
    let ids: Vec<_> = ids.map(|c| c["comment_id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [2, 3]);
}

#[tokio::test]
async fn heat_and_a_changed_file_drop_what_waits() {
    let heat = Arc::new(AtomicU64::new(50));
    let h = heat.clone();
    let mut s = settings("fake_normal");
    s.governor.probe = host(move || Sample {
        celsius: Some(h.load(Ordering::Relaxed) as f64),
        ..calm()
    });
    let talk = Talk::new(1500, 100);
    let mut hot = viewer(s, talk.settings()).await;
    hot.join(Join::default()).await;
    let other = Talk::new(1500, 100);
    let mut changed = start(other.settings(), Join::default()).await;
    for (v, talk) in [(&mut hot, &talk), (&mut changed, &other)] {
        v.wait("the header", || talk.len() == 1).await;
        v.say(None, "a").await;
    }
    heat.store(95, Ordering::Relaxed);
    let file = changed.dir.dir.join("fixture.mp4");
    fs::copy(&file, changed.dir.dir.join("copy")).unwrap();
    fs::rename(changed.dir.dir.join("copy"), file).unwrap();
    for (v, talk, why) in [
        (&mut hot, &talk, Reason::Overload(Cause::Temperature)),
        (&mut changed, &other, Reason::MediaChanged),
    ] {
        v.until(|s| s.state == State::Stopped(why)).await;
        assert_eq!(v.fates().await, fates(&[("a", "not_sent")]));
        v.settled().await;
        sleep(ms(300)).await;
        assert_eq!((talk.len(), talk.said().len()), (1, 0));
    }
}

/// A host as warm as `heat` says, whose governor calms down quickly.
fn oven(heat: &Arc<AtomicU64>) -> Settings {
    let h = heat.clone();
    let mut s = settings("fake_normal");
    s.governor.probe = host(move || Sample {
        celsius: Some(h.load(Ordering::Relaxed) as f64),
        ..calm()
    });
    (s.governor.up, s.governor.down) = (ms(100), ms(100));
    s
}
const HOT: State = State::Stopped(Reason::Overload(Cause::Temperature));

#[tokio::test]
async fn heat_after_the_end_of_the_film_stops_it_too() {
    let heat = Arc::new(AtomicU64::new(50));
    let talk = Talk::new(100, 1500);
    let mut v = viewer(oven(&heat), talk.settings()).await;
    v.join(Join::default()).await;
    v.play(48_000).await;
    v.completed().await;
    let ended = || talk.story().iter().any(|(k, _)| k.ends_with("SESSION_END"));
    v.wait("the end", ended).await;
    v.settled().await;
    // Less than that is shown, and neither ends it nor makes a delivery of its own.
    let before = talk.len();
    heat.store(86, Ordering::Relaxed);
    let s = v.until(|s| s.level == Level::Degraded).await;
    assert_eq!(
        (s.state, s.cause),
        (State::Completed, Some(Cause::Temperature))
    );
    v.say(None, "送信中").await;
    v.wait("the first", || talk.said().len() == 1).await;
    assert_eq!(talk.len(), before + 1);
    v.say(None, "待機中").await;
    heat.store(95, Ordering::Relaxed);
    let s = v.until(|s| s.state != State::Completed).await;
    assert_eq!((s.state, s.level), (HOT, Level::SafeStop));
    // What has started gets its answer, the other one never leaves, and nothing is taken.
    assert_eq!(
        v.fates().await,
        fates(&[("送信中", "sending"), ("待機中", "not_sent")])
    );
    let refused = async |v: &Viewer| {
        let (code, body) = v.post(&v.ask(None, "あと")).await;
        assert_eq!((code, &body["code"]), (409, &json!("not_running")));
    };
    refused(&v).await;
    v.settled().await;
    let last = fates(&[("送信中", "accepted"), ("待機中", "not_sent")]);
    assert_eq!(v.fates().await, last);
    v.seek(10_000).await;
    v.send("pause").await;
    let again = v.theater.join(&v.session, Join::default()).await;
    assert!(again.is_err(), "still too hot");
    // Three steps back to normal, and nothing goes on by itself.
    heat.store(50, Ordering::Relaxed);
    let begun = Instant::now();
    while begun.elapsed() < ms(4000) {
        v.send("heartbeat").await;
        sleep(ms(100)).await;
    }
    assert_eq!(v.status().await.state, HOT);
    refused(&v).await;
    assert_eq!((talk.len(), v.fates().await), (before + 1, last));
    // Only the viewer starts it again, and what was withdrawn stays so.
    v.join(Join::default()).await;
    assert_eq!(v.status().await.level, Level::Normal);
    v.say(None, "再開後").await;
    v.wait("the new one", || talk.said().len() == 2).await;
    assert_eq!(talk.said(), ["送信中", "再開後"]);
}

#[tokio::test]
async fn heat_after_the_end_of_the_film_starts_no_program() {
    let heat = Arc::new(AtomicU64::new(50));
    let sdk = Sdk::new("reply");
    let gate = Gate::new(sdk.muse(), true);
    let mut v = viewer(oven(&heat), sdk.settings(gate.clone())).await;
    v.join(live(TARGET)).await;
    v.play(48_000).await;
    v.completed().await;
    let ended = || {
        let all = sdk.records();
        let end = |r: &&Value| r["kinds"].to_string().contains("SESSION_END");
        let batch = all.iter().find(end).map(|r| r["batch"].clone());
        batch.is_some_and(|b| {
            all.iter()
                .any(|r| r["batch"] == b && r["end"] == "acknowledged")
        })
    };
    v.wait("the end", ended).await;
    v.settled().await;
    let calls = sdk.read("calls");
    // Composed already, but not started.
    v.say(Some(TARGET), "a").await;
    v.wait("the comment", || gate.reached()).await;
    v.say(Some(TARGET), "b").await;
    heat.store(95, Ordering::Relaxed);
    v.until(|s| s.state == HOT).await;
    gate.open();
    v.wait("the withdrawal", || sdk.ends() == ["not_sent"])
        .await;
    sleep(ms(500)).await;
    assert_eq!(
        v.fates().await,
        fates(&[("a", "not_sent"), ("b", "not_sent")])
    );
    assert_eq!((sdk.read("calls"), sdk.heard().len()), (calls, 0));
    assert_eq!(sdk.ends(), ["not_sent"]);
}

#[tokio::test]
async fn waiting_for_words_is_no_load() {
    let talk = Talk::new(0, 1500);
    let mut s = settings("fake_normal");
    s.governor.up = ms(100);
    s.governor.delivery.throttle = 0.4;
    s.governor.delivery.back = 0.1;
    let mut v = viewer(s, talk.settings()).await;
    v.join(Join::default()).await;
    v.send("pause").await;
    v.wait("the header", || talk.len() == 1).await;
    v.settled().await;
    v.say(None, "a").await;
    v.wait("the comment", || talk.len() == 2).await;
    let begun = Instant::now();
    while begun.elapsed() < ms(1300) {
        let s = v.status().await;
        assert!(s.backlog.in_flight && s.level == Level::Normal, "{s:?}");
        v.send("heartbeat").await;
        sleep(ms(50)).await;
    }
    v.settled().await;
    // A batch that takes as long is one, as before.
    talk.batch.store(1500, Ordering::SeqCst);
    let work = Work {
        title: Some("次".into()),
        ..Work::default()
    };
    v.theater.describe(&v.session, work).await.unwrap();
    let s = v.until(|s| s.level != Level::Normal).await;
    assert_eq!(
        (s.level, s.cause),
        (Level::Throttled, Some(Cause::Delivery))
    );
}

#[tokio::test]
async fn both_sides_share_one_bounded_history() {
    let talk = Talk::new(0, 0);
    let mut delivery = talk.settings();
    delivery.pacing = Pacing {
        least: Duration::ZERO,
        target: Duration::ZERO,
        most: Duration::ZERO,
        poll: ms(1),
    };
    let mut v = start(delivery, Join::default()).await;
    v.send("pause").await;
    let first = v.ask(None, "最初");
    v.post(&first).await;
    for n in 1..300 {
        while talk.said().len() < n {
            sleep(ms(1)).await;
        }
        v.say(None, "a").await;
        if n % 50 == 0 {
            v.send("heartbeat").await;
        }
    }
    v.wait("the last", || talk.said().len() == 300).await;
    v.settled().await;
    let all = v.comments("?after=10").await;
    let list = all["comments"].as_array().unwrap();
    assert_eq!(
        (
            list.len(),
            &all["oldest_id"],
            &all["latest_id"],
            &all["missed"]
        ),
        (500, &json!(101), &json!(600), &json!(90))
    );
    let users = list.iter().filter(|c| c["author"] == "user").count();
    assert!((200..=300).contains(&users), "{users}");
    // The memory for requests ends where the history does.
    assert_eq!(v.post(&first).await.0, 202);
}
