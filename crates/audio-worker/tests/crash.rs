//! What a killed Core leaves behind. The Core is a process of its own, started by these tests
//! and killed with SIGKILL. The program it calls only stands in for the SDK.
mod common;
#[path = "common/viewer.rs"]
mod viewer;
use audio_worker::serve::{End, serve};
use common::*;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::{fd::AsFd, unix::fs::symlink, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use theater_core::delivery::{
    self, AgentAdapter, Journal, JournalError, Live, MuseAdapter, Pacing, Parcel, Prepared, Running,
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
        std::process::exit(i32::from(end != End::Shutdown));
    }
}
const TARGET: &str = "01234567-89ab-cdef-0123-456789abcdef";
const FOLDER: &str = "秘密の棚";

/// Stops for ever at one point of the first delivery, so that it can be killed right there.
struct Hold {
    muse: MuseAdapter,
    at: String,
    dir: PathBuf,
}
struct Held(Box<dyn Prepared>, Option<PathBuf>);
fn hold(dir: &Path) -> ! {
    fs::write(dir.join("held"), "").unwrap();
    loop {
        std::thread::park();
    }
}
impl AgentAdapter for Hold {
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>> {
        let ready = self.muse.prepare(parcel)?;
        if self.at == "prepare" {
            hold(&self.dir);
        }
        let dir = (self.at == "launch").then(|| self.dir.clone());
        Ok(Box::new(Held(ready, dir)))
    }
    fn linger(&self) -> Duration {
        self.muse.linger()
    }
}
impl Prepared for Held {
    fn launch(self: Box<Self>) -> io::Result<Running> {
        if let Some(dir) = &self.1 {
            hold(dir);
        }
        self.0.launch()
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "program"]
async fn core() {
    let Some(dir) = std::env::var_os("AT_CORE").map(PathBuf::from) else {
        return;
    };
    let journal = match Journal::open(&dir, "muse") {
        Ok(journal) => journal,
        Err(JournalError::Locked) => std::process::exit(3),
        Err(e) => panic!("{e}"),
    };
    let mut muse = MuseAdapter::new(dir.join("sdk"), dir.join("outbox")).unwrap();
    // The stand-in ends three seconds after it was started.
    (muse.wait, muse.grace) = (5, Duration::from_secs(1));
    muse.comment_wait = 5;
    muse.overtime = Duration::ZERO;
    let adapter = Hold {
        muse,
        at: std::env::var("AT_HOLD").unwrap_or_default(),
        dir: dir.clone(),
    };
    let ms = Duration::from_millis;
    let delivery = delivery::Settings {
        live: Some(Live::new(adapter, journal)),
        pacing: Pacing {
            least: ms(200),
            target: ms(400),
            most: ms(600),
            poll: ms(20),
        },
        ..delivery::Settings::default()
    };
    let library = theater_media::Library::new(&dir.join("films")).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let joint = settings("fake_normal");
    let made = theater_core::router_with_delivery(library, host.clone(), joint, delivery);
    fs::write(dir.join("next"), host).unwrap();
    fs::rename(dir.join("next"), dir.join("host")).unwrap();
    axum::serve(listener, made.unwrap().0).await.unwrap();
}

struct Desk(PathBuf);
impl Desk {
    async fn new(mode: &str) -> Self {
        let made = custom((0., 48.), Some((0., 48.)), WORDS, "").await;
        let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
        fs::create_dir_all(dir.join("films").join(FOLDER)).unwrap();
        let film = dir.join("films").join(FOLDER).join("番組 第1話.mp4");
        fs::copy(made.dir.join("fixture.mp4"), film).unwrap();
        let program = "../theater-core/tests/data/fake-musegadget";
        let program = Path::new(env!("CARGO_MANIFEST_DIR")).join(program);
        symlink(program, dir.join("sdk")).unwrap();
        fs::write(dir.join("mode"), mode).unwrap();
        Self(dir)
    }
    fn command(&self, hold: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "core", "--ignored", "--nocapture"])
            .env("AT_CORE", &self.0)
            .env("AT_HOLD", hold)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        command
    }
    async fn core(&self, hold: &str) -> Core {
        let _ = fs::remove_file(self.0.join("host"));
        let child = self.command(hold).spawn().unwrap();
        self.until("the core", || self.0.join("host").exists())
            .await;
        let host = self.read("host");
        Core {
            child,
            host,
            session: String::new(),
            media: String::new(),
            seq: 0,
            at: 0,
            zero: Instant::now(),
        }
    }
    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }
    async fn until(&self, what: &str, f: impl Fn() -> bool) {
        let begun = Instant::now();
        while !f() {
            assert!(begun.elapsed() < Duration::from_secs(20), "{what}");
            sleep(Duration::from_millis(20)).await;
        }
    }
    /// The stand-in that says it is running. Its file exists before the number is in it.
    async fn program(&self) -> String {
        let whole = || self.read("pid").ends_with('\n');
        self.until("the program", whole).await;
        let pid = self.read("pid").trim().to_owned();
        assert!(self.owns(&pid), "{pid:?} is not the program of this test");
        pid
    }
    /// Whether this is the stand-in of this very test, whose directory nobody else uses, and
    /// leads a group of its own.
    fn owns(&self, pid: &str) -> bool {
        let line = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let sdk = self.0.join("sdk");
        let mine = |arg: &[u8]| arg == sdk.as_os_str().as_encoded_bytes();
        pid.parse::<u32>().is_ok_and(|n| n > 1)
            && line.split(|b| *b == 0).any(mine)
            && group(pid).as_deref() == Some(pid)
    }
    /// Kind of every record, or how the delivery ended.
    fn story(&self) -> Vec<String> {
        let text = self.read("muse.journal");
        let word = |l: &str| {
            let v: Value = serde_json::from_str(l.split_once(' ')?.1).ok()?;
            Some(v["end"].as_str().or(v["kind"].as_str())?.to_owned())
        };
        text.lines().filter_map(word).collect()
    }
}
impl Drop for Desk {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
struct Core {
    child: Child,
    host: String,
    session: String,
    media: String,
    seq: u64,
    at: u64,
    zero: Instant,
}
impl Core {
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        request(&self.host, "POST", path, Some(body)).await
    }
    async fn target(&self) -> Value {
        let path = format!("/api/joint/targets/{TARGET}");
        request(&self.host, "GET", &path, None).await.1
    }
    async fn tell(&mut self, event: &str) {
        self.seq += 1;
        let packet = json!({
            "session_id": self.session, "media_id": self.media, "sequence_number": self.seq,
            "playback_epoch": 0, "event_type": event, "current_time_ms": self.at,
            "duration_ms": 48000, "playback_rate": 8, "paused": event == "pause",
            "seeking": false, "played_from_ms": 0,
            "client_monotonic_time_ms": self.zero.elapsed().as_millis() as u64,
        });
        let path = format!("/api/session/{}/playback", self.session);
        let (code, body) = self.post(&path, packet).await;
        assert_eq!(code, 200, "{body}");
    }
    /// A new session, at rest at the beginning.
    async fn open(&mut self) {
        let film = json!({"rel_path": format!("{FOLDER}/番組 第1話.mp4")});
        let (_, meta) = self.post("/api/media/select", film).await;
        self.media = meta["media_id"].as_str().unwrap().into();
        let (_, view) = self
            .post("/api/session", json!({"media_id":self.media}))
            .await;
        self.session = view["session_id"].as_str().unwrap().into();
        self.tell("loaded").await;
        self.tell("pause").await;
    }
    async fn start(&self, approved: bool) -> (u16, Value) {
        let ask = json!({"session_id":self.session,"action":"start","epoch":0,"live":true,
            "side":TARGET,"approved":approved});
        self.post("/api/joint", ask).await
    }
    async fn release(&self, batch: &Value) -> (u16, Value) {
        let ask = json!({"target":TARGET,"batch_id":batch,"acknowledged":true});
        self.post("/api/joint/targets/release", ask).await
    }
    /// SIGKILL. Returns the processes that it had started.
    fn kill(mut self) -> Vec<String> {
        let id = self.child.id();
        let mut started = vec![];
        for task in fs::read_dir(format!("/proc/{id}/task")).unwrap() {
            let list = fs::read_to_string(task.unwrap().path().join("children"));
            let list = list.unwrap_or_default();
            started.extend(list.split_whitespace().map(String::from));
        }
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        started
    }
}
/// A test that failed leaves nothing running.
impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn group(pid: &str) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Behind the name: state, parent, group.
    let rest = stat.rsplit_once(") ")?.1;
    rest.split(' ').nth(2).map(Into::into)
}
fn alive(pid: &str) -> bool {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"));
    stat.is_ok_and(|s| !s.contains(") Z "))
}

#[tokio::test]
async fn killed_before_the_record_nothing_was_started() {
    let desk = Desk::new("ack").await;
    let mut core = desk.core("prepare").await;
    core.open().await;
    assert_eq!(core.start(true).await.0, 202);
    desk.until("the hold", || desk.0.join("held").exists())
        .await;
    core.kill();
    assert_eq!(
        (desk.read("calls"), desk.story()),
        (String::new(), vec!["approved".into()])
    );
    // So nothing is in doubt, and the target is open.
    let mut core = desk.core("").await;
    assert_eq!(core.target().await["state"], "open");
    core.open().await;
    assert_eq!(core.start(true).await.0, 202);
    desk.until("an answer", || {
        desk.story().last().unwrap() == "acknowledged"
    })
    .await;
}

#[tokio::test]
async fn killed_between_the_record_and_the_program() {
    let desk = Desk::new("ack").await;
    let mut core = desk.core("launch").await;
    core.open().await;
    core.start(true).await;
    desk.until("the hold", || desk.0.join("held").exists())
        .await;
    core.kill();
    // The record is there first. Whether the program followed cannot be told afterwards.
    assert_eq!(
        (desk.read("calls"), desk.story()),
        (String::new(), vec!["approved".into(), "sending".into()])
    );
    let core = desk.core("").await;
    assert_eq!(core.target().await["state"], "quarantined");
}

#[tokio::test]
async fn killed_while_waiting_the_delivery_stays_unknown_until_released() {
    // It has already answered when the Core dies, but nobody has recorded that.
    let desk = Desk::new("stuck").await;
    let mut core = desk.core("").await;
    core.open().await;
    let old = core.session.clone();
    assert_eq!(core.start(true).await.0, 202);
    let program = desk.program().await;
    assert_eq!(core.target().await["state"], "in_flight");
    let (code, body) = core.release(&json!(format!("{old}-b1"))).await;
    assert_eq!((code, &body["code"]), (409, &json!("target_in_flight")));
    // A second Core cannot use the same journal.
    let second = desk.command("").stderr(Stdio::null()).status().unwrap();
    assert_eq!(second.code(), Some(3));
    let started = core.kill();
    assert!(
        started.contains(&program) && alive(&program),
        "it outlives the Core"
    );
    assert_eq!(desk.story(), ["approved", "sending"]);

    let mut core = desk.core("").await;
    let t = core.target().await;
    let batch = t["quarantine"]["batch_id"].clone();
    assert_eq!(
        (&t["state"], &t["releasable"]),
        (&json!("quarantined"), &json!(false))
    );
    assert!(t["quarantine"]["wait_ms"].as_u64().unwrap() > 0);
    core.open().await;
    let (code, body) = core.start(true).await;
    assert_eq!((code, &body["code"]), (409, &json!("target_quarantined")));
    // Not while that program may still be at work.
    let (code, body) = core.release(&batch).await;
    assert_eq!((code, &body["code"]), (409, &json!("target_in_flight")));
    let begun = Instant::now();
    while core.target().await["releasable"] != true {
        assert!(begun.elapsed() < Duration::from_secs(10));
        core.tell("heartbeat").await;
        sleep(Duration::from_millis(200)).await;
    }
    for pid in &started {
        assert!(!alive(pid), "{pid} is left");
    }
    let (code, t) = core.release(&batch).await;
    assert_eq!((code, &t["state"]), (200, &json!("open")));
    sleep(Duration::from_millis(500)).await;
    assert_eq!(
        desk.read("calls").lines().count(),
        1,
        "nothing goes on by itself"
    );
    core.kill();

    // The release is as durable as the rest.
    fs::write(desk.0.join("mode"), "ack").unwrap();
    let mut core = desk.core("").await;
    assert_eq!(core.target().await["state"], "open");
    core.open().await;
    assert_eq!(core.start(false).await.0, 403);
    assert_eq!(core.start(true).await.0, 202);
    core.tell("playing").await;
    while core.at < 12_000 {
        sleep(Duration::from_millis(100)).await;
        core.at += 800;
        core.tell("heartbeat").await;
    }
    desk.until("a picture", || desk.0.join("image").exists())
        .await;
    let acks = desk.read("acks");
    let lost = |l: &&str| l.contains(batch.as_str().unwrap());
    assert_eq!(acks.lines().filter(lost).count(), 1, "never sent again");
    assert!(acks.lines().skip(1).all(|l| l.contains(&core.session)));
    // The default name of the work, but not where the file is.
    let message = desk.read("message");
    assert!(!message.contains(FOLDER) && !message.contains(desk.0.to_str().unwrap()));
    let story = desk.story();
    assert_eq!(story[1..4], ["sending", "unknown", "released"], "{story:?}");
}

#[tokio::test]
async fn killed_after_the_record_of_the_answer() {
    let desk = Desk::new("ack").await;
    let mut core = desk.core("").await;
    core.open().await;
    core.start(true).await;
    desk.until("the record", || desk.story().len() == 3).await;
    let first = desk.read("message");
    assert!(first.contains("\"viewing_id\":\"番組 第1話\"") && !first.contains(FOLDER));
    core.kill();
    for _ in 0..2 {
        let core = desk.core("").await;
        assert_eq!(core.target().await["state"], "open");
        core.kill();
    }
    assert_eq!(desk.story(), ["approved", "sending", "acknowledged"]);
    // Damage is no state that a release could end: such a Core does not even start.
    let mut text = fs::read(desk.0.join("muse.journal")).unwrap();
    text[30] ^= 1;
    fs::write(desk.0.join("muse.journal"), &text).unwrap();
    let status = desk.command("").stderr(Stdio::null()).status().unwrap();
    assert!(!status.success());
    assert_eq!(fs::read(desk.0.join("muse.journal")).unwrap(), text);
}

/// Words of the viewer are as uncertain as anything else, and as certain once recorded.
#[tokio::test]
async fn killed_around_a_comment() {
    let desk = Desk::new("ack").await;
    let mut core = desk.core("").await;
    core.open().await;
    core.start(true).await;
    desk.until("the header", || desk.story().len() == 3).await;
    let say = async |core: &Core, digit: &str, text: &str| {
        let ask = json!({"session_id":core.session,"target":TARGET,
            "request_id":digit.repeat(32),"text":text});
        assert_eq!(core.post("/api/joint/comment", ask).await.0, 202);
    };
    say(&core, "1", "ひみつの感想").await;
    desk.until("the first", || desk.story().len() == 5).await;
    core.kill();
    // Taken and recorded: nothing is in doubt after another start.
    fs::write(desk.0.join("comment-mode"), "hang").unwrap();
    let mut core = desk.core("").await;
    assert_eq!(core.target().await["state"], "open");
    core.open().await;
    core.start(true).await;
    desk.until("the header", || desk.story().len() == 8).await;
    say(&core, "2", "もうひとつ").await;
    let program = desk.program().await;
    // Written before the number of the program.
    let child = desk.read("child").trim().to_owned();
    assert_eq!(group(&child).as_ref(), Some(&program));
    assert!(core.kill().contains(&program), "this Core started it");
    let core = desk.core("").await;
    let t = core.target().await;
    assert_eq!(
        (&t["state"], &t["quarantine"]["kinds"]),
        (&json!("quarantined"), &json!(["USER_COMMENT"]))
    );
    let story = desk.story();
    assert_eq!(
        story[1..],
        [
            "sending",
            "acknowledged",
            "sending",
            "accepted",
            "approved",
            "sending",
            "acknowledged",
            "sending",
            "unknown"
        ]
    );
    assert_eq!(desk.read("comments").lines().count(), 2, "never sent again");
    let journal = desk.read("muse.journal");
    assert!(!journal.contains("ひみつ") && !journal.contains("もうひとつ"));
    // The stand-in outlives its Core. Looked at again, because numbers are used again.
    assert!(desk.owns(&program), "it outlives the Core");
    let all = format!("-{program}");
    let done = Command::new("kill").args(["-9", "--", &all]).status();
    assert!(done.unwrap().success());
    desk.until("the end of the program", || {
        !alive(&program) && !alive(&child)
    })
    .await;
}
