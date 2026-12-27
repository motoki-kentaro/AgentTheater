//! The command line of the Muse Gadget SDK, as verified in Phase 0:
//!   musegadget send-user-msg --session-id UUID --wait SECONDS [--image FILE] -
//! Without a session it would write to the main chat, so none is ever left out. The SDK can
//! tell neither whether a session exists nor what kind of chat it is.
//!
//! Exit 0 is a complete answer. 1 covers undelivered and unknown alike, 3 a partial or missing
//! answer. Both leave the fate open where an ACK is needed.
//!
//! With `--wait`, 0 and 3 come only after the server took the message. That is enough for a
//! parcel that asks for no ACK. The words on stderr are never relied on.
use super::adapter::{AgentAdapter, Fault, Outcome, Parcel, Prepared, Running};
use rustix::{
    fs::{AtFlags, Dir, FileType, MemfdFlags, Mode, OFlags, memfd_create, open, statat, unlinkat},
    process::{Pid, Signal, kill_process_group},
};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::timeout,
};

pub const PROGRAM: &str = "/usr/local/bin/musegadget";
/// Longest answer taken.
const REPLY: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct MuseAdapter {
    program: PathBuf,
    /// Pictures wait here for the program to read them.
    outbox: PathBuf,
    /// Whole seconds the program waits for an answer, 1 to 600.
    pub wait: u16,
    /// The same for a parcel that asks for no ACK.
    pub comment_wait: u16,
    /// Added before the program is killed.
    pub grace: Duration,
    /// How long the program may take on top of `wait` when nobody is left to kill it. Its
    /// connection gives up 30 seconds after `wait`, plus time to start and to end.
    pub overtime: Duration,
}
/// Lower case with hyphens. The form proves nothing about the chat behind it.
pub fn valid_target(id: &str) -> bool {
    let parts: Vec<_> = id.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}
impl MuseAdapter {
    /// Removes pictures that an earlier run left in the outbox. Only the holder of the journal
    /// beside it may do this.
    pub fn new(program: PathBuf, outbox: PathBuf) -> io::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&outbox)?;
        if !fs::symlink_metadata(&outbox)?.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let adapter = Self {
            program,
            outbox,
            wait: 45,
            comment_wait: 30,
            grace: Duration::from_secs(10),
            overtime: Duration::from_secs(45),
        };
        sweep(&adapter.outbox, adapter.linger())?;
        Ok(adapter)
    }
}
/// Names of pictures: this, 32 hexadecimal digits, ".jpg".
const PREFIX: &str = "agenttheater-";
fn ours(name: &str) -> bool {
    let id = name
        .strip_prefix(PREFIX)
        .and_then(|n| n.strip_suffix(".jpg"));
    let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    id.is_some_and(|id| id.len() == 32 && id.bytes().all(hex))
}
/// Whether a file last changed at `seconds` and `nanos` since 1970 is older than `linger`. One
/// from the future, or with a time that makes no sense, is not.
fn expired(seconds: i64, nanos: u64, linger: Duration, now: SystemTime) -> bool {
    let since = u64::try_from(seconds).ok().zip(u32::try_from(nanos).ok());
    since
        .filter(|(_, nanos)| *nanos < 1_000_000_000)
        .and_then(|(seconds, nanos)| UNIX_EPOCH.checked_add(Duration::new(seconds, nanos)))
        .and_then(|made| now.duration_since(made).ok())
        .is_some_and(|age| age > linger)
}
/// Deletes our own regular files directly in `dir`. Whatever else is there stays, and so does a
/// picture younger than `linger`: the program of a process that died may still want it.
fn sweep(dir: &Path, linger: Duration) -> io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = open(dir, flags, Mode::empty())?;
    for entry in Dir::read_from(&dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_ok_and(ours) {
            continue;
        }
        // Relative to the open directory, and never what a link leads to.
        let meta = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let old = expired(meta.st_mtime, meta.st_mtime_nsec, linger, SystemTime::now());
        if old && FileType::from_raw_mode(meta.st_mode) == FileType::RegularFile {
            unlinkat(&dir, name, AtFlags::empty())?;
        }
    }
    Ok(())
}
/// Deletes its picture when it is no longer needed.
struct Picture {
    path: PathBuf,
    bytes: Arc<Vec<u8>>,
}
impl Picture {
    fn new(dir: &Path, bytes: Arc<Vec<u8>>) -> io::Result<Self> {
        if bytes.is_empty() || bytes.len() > theater_media::visual::MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = theater_media::opaque::<16>().map_err(|_| io::ErrorKind::Other)?;
        let path = dir.join(format!("{PREFIX}{name}.jpg"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        let picture = Self { path, bytes };
        file.write_all(&picture.bytes)?;
        Ok(picture)
    }
    /// Whether the file still holds exactly what was composed.
    fn intact(&self) -> bool {
        let open = || {
            let nofollow = OFlags::NOFOLLOW.bits() as i32;
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(nofollow)
                .open(&self.path)?;
            let mut data = Vec::with_capacity(self.bytes.len() + 1);
            Read::by_ref(&mut file)
                .take(self.bytes.len() as u64 + 1)
                .read_to_end(&mut data)?;
            io::Result::Ok(data)
        };
        open().is_ok_and(|data| data == *self.bytes)
    }
}
impl Drop for Picture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
struct Call {
    command: Command,
    picture: Option<Picture>,
    limit: Duration,
    /// Whether an ACK is expected.
    ack: bool,
}
impl AgentAdapter for MuseAdapter {
    fn linger(&self) -> Duration {
        Duration::from_secs(self.wait.max(self.comment_wait).into()) + self.overtime
    }
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>> {
        let refuse = || io::Error::from(io::ErrorKind::InvalidInput);
        let target = parcel
            .target
            .as_deref()
            .filter(|t| valid_target(t))
            .ok_or_else(refuse)?;
        let ack = parcel.ack.is_some();
        let wait = if ack { self.wait } else { self.comment_wait };
        if !(1..=600).contains(&wait) {
            return Err(refuse());
        }
        // The whole message is there before the program is. So it cannot be cut off half way,
        // and it is never on a disk.
        let mut input = File::from(memfd_create("message", MemfdFlags::CLOEXEC)?);
        input.write_all(parcel.message.as_bytes())?;
        input.rewind()?;
        let picture = parcel
            .sheet
            .clone()
            .map(|b| Picture::new(&self.outbox, b))
            .transpose()?;
        let mut command = Command::new(&self.program);
        command
            .args(["send-user-msg", "--session-id", target, "--wait"])
            .arg(wait.to_string());
        if let Some(p) = &picture {
            command.arg("--image").arg(&p.path);
        }
        command
            .arg("-")
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        Ok(Box::new(Call {
            command,
            picture,
            limit: Duration::from_secs(wait.into()) + self.grace,
            ack,
        }))
    }
}
/// The program with everything it started. Killed when dropped before it ended.
struct Group(Child);
impl Group {
    /// Nothing happens once the program has been waited for: then there is no `id`.
    fn kill(&mut self) {
        if let Some(pid) = self.0.id().and_then(|p| Pid::from_raw(p as i32)) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}
impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}
impl Prepared for Call {
    fn launch(mut self: Box<Self>) -> io::Result<Running> {
        if self.picture.as_ref().is_some_and(|p| !p.intact()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // An error here means that the program never began to run.
        let mut child = self.command.spawn()?;
        let output = child.stdout.take();
        let mut group = Group(child);
        let (limit, ack, picture) = (self.limit, self.ack, self.picture);
        Ok(Box::pin(async move {
            let _picture = picture;
            let outcome = match timeout(limit, answer(&mut group, output, ack)).await {
                Ok(outcome) => outcome,
                Err(_) => Outcome::Uncertain(Fault::Timeout),
            };
            group.kill();
            let _ = group.0.wait().await;
            outcome
        }))
    }
}
async fn answer(group: &mut Group, output: Option<impl AsyncRead + Unpin>, ack: bool) -> Outcome {
    let Some(output) = output else {
        return Outcome::Uncertain(Fault::Io);
    };
    let mut data = vec![];
    if output
        .take(REPLY as u64 + 1)
        .read_to_end(&mut data)
        .await
        .is_err()
    {
        return Outcome::Uncertain(Fault::Io);
    }
    if data.len() > REPLY {
        return Outcome::Uncertain(Fault::TooLong);
    }
    let Ok(status) = group.0.wait().await else {
        return Outcome::Uncertain(Fault::Io);
    };
    if let (false, Some(code @ (0 | 3))) = (ack, status.code()) {
        // It arrived, whatever the answer looks like.
        return Outcome::Accepted {
            text: String::from_utf8_lossy(&data).into_owned(),
            complete: code == 0,
        };
    }
    if !status.success() {
        return Outcome::Uncertain(Fault::Exit(status.code()));
    }
    match String::from_utf8(data) {
        Ok(text) => Outcome::Reply(text),
        Err(_) => Outcome::Uncertain(Fault::Encoding),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::message;
    use std::{os::unix::fs::symlink, time::Instant};

    const TARGET: &str = "01234567-89ab-cdef-0123-456789abcdef";
    struct Bench(PathBuf);
    impl Bench {
        fn new(mode: &str) -> Self {
            let dir = std::env::temp_dir().join(theater_media::opaque::<16>().unwrap());
            fs::create_dir(&dir).unwrap();
            let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/fake-musegadget");
            symlink(program, dir.join("sdk")).unwrap();
            fs::write(dir.join("mode"), mode).unwrap();
            Self(dir)
        }
        fn adapter(&self) -> MuseAdapter {
            MuseAdapter::new(self.0.join("sdk"), self.0.join("outbox")).unwrap()
        }
        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.0.join(name)).unwrap_or_default()
        }
        fn waiting(&self) -> usize {
            fs::read_dir(self.0.join("outbox")).unwrap().count()
        }
    }
    impl Drop for Bench {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn parcel(sheet: Option<Vec<u8>>) -> Parcel {
        Parcel {
            batch: "s-b1".into(),
            ack: Some("ACK s-b1 3".into()),
            message: "本文 $(touch x) `y` \"z\"\nACK s-b1 3".into(),
            sheet: sheet.map(Arc::new),
            target: Some(TARGET.into()),
        }
    }
    async fn call(b: &Bench, p: Parcel) -> Outcome {
        b.adapter().prepare(&p).unwrap().launch().unwrap().await
    }

    #[test]
    fn only_the_exact_form_of_a_target() {
        assert!(valid_target(TARGET));
        for bad in [
            "",
            "main",
            "01234567-89AB-cdef-0123-456789abcdef",
            "0123456789abcdef0123456789abcdef",
            "01234567-89ab-cdef-0123-456789abcdef ",
            "01234567-89ab-cdef-0123-456789abcdeg",
            "012345678-9ab-cdef-0123-456789abcdef",
            "--session-id",
        ] {
            assert!(!valid_target(bad), "{bad}");
        }
    }
    #[tokio::test]
    async fn the_verified_command_line() {
        let b = Bench::new("comment");
        let p = parcel(Some(vec![7; 1000]));
        let ready = b.adapter().prepare(&p).unwrap();
        assert_eq!((b.waiting(), b.read("calls").as_str()), (1, ""));
        let outcome = ready.launch().unwrap().await;
        let expected = "ACK s-b1 3\nきれいな場面。\n2行目\n";
        assert_eq!(outcome, Outcome::Reply(expected.into()));
        let args = b.read("args");
        let args: Vec<_> = args.lines().collect();
        let start = [
            "send-user-msg",
            "--session-id",
            TARGET,
            "--wait",
            "45",
            "--image",
        ];
        assert_eq!((&args[..6], args[7], args.len()), (&start[..], "-", 8));
        assert_eq!(b.read("message"), p.message);
        assert_eq!(fs::read(b.0.join("image")).unwrap(), vec![7; 1000]);
        assert_eq!(b.waiting(), 0, "the picture is gone");
        // Without a picture there is no such argument.
        call(&b, parcel(None)).await;
        assert!(!b.read("args").contains("--image"));
    }
    #[tokio::test]
    async fn nothing_starts_without_a_target_or_with_a_changed_picture() {
        let b = Bench::new("ack");
        for target in [None, Some(""), Some("main")] {
            let p = Parcel {
                target: target.map(Into::into),
                ..parcel(None)
            };
            assert!(b.adapter().prepare(&p).is_err());
        }
        for size in [0, theater_media::visual::MAX_BYTES + 1] {
            assert!(b.adapter().prepare(&parcel(Some(vec![0; size]))).is_err());
        }
        let ready = b.adapter().prepare(&parcel(Some(vec![1; 9]))).unwrap();
        let picture = fs::read_dir(b.0.join("outbox")).unwrap().next();
        fs::write(picture.unwrap().unwrap().path(), "changed").unwrap();
        assert!(ready.launch().is_err());
        // Prepared and never used: withdrawn, or left behind by a process that died.
        drop(b.adapter().prepare(&parcel(Some(vec![1; 9]))).unwrap());
        assert_eq!(b.waiting(), 0);
        assert_eq!(b.read("calls"), "");
        let missing = MuseAdapter::new(b.0.join("nothing"), b.0.join("outbox")).unwrap();
        assert!(missing.prepare(&parcel(None)).unwrap().launch().is_err());
    }
    #[test]
    fn a_picture_expires_after_more_than_the_whole_time() {
        // Fractions of a second on both sides, so that cutting them off would show.
        let made = Duration::new(1_000_000, 900_000_000);
        let after = |age: Duration| {
            let now = UNIX_EPOCH + made + age;
            let linger = Duration::from_secs(90);
            expired(
                made.as_secs() as i64,
                made.subsec_nanos().into(),
                linger,
                now,
            )
        };
        for (millis, old) in [
            (0, false),
            (89_800, false),
            (90_000, false),
            (90_100, true),
            (91_000, true),
        ] {
            assert_eq!(after(Duration::from_millis(millis)), old, "{millis}");
        }
        assert!(after(Duration::new(90, 1)));
        // The future, before 1970, and no time at all.
        let now = UNIX_EPOCH + made;
        for (seconds, nanos) in [
            (1_000_001, 0),
            (i64::MAX, 0),
            (-1, 0),
            (i64::MIN, 0),
            (0, 1_000_000_000),
            (0, u64::MAX),
        ] {
            assert!(!expired(seconds, nanos, Duration::ZERO, now), "{seconds}");
        }
    }
    #[test]
    fn only_old_pictures_of_its_own_are_swept() {
        let b = Bench::new("ack");
        b.adapter();
        let outbox = b.0.join("outbox");
        let name = |digit: &str| format!("{PREFIX}{}.jpg", digit.repeat(32));
        let put = |name: &str, age| {
            let file = File::create(outbox.join(name)).unwrap();
            let time = SystemTime::now() - Duration::from_secs(age);
            file.set_modified(time).unwrap();
        };
        let film = "0123456789abcdef0123456789abcdef.jpg";
        let upper = name("A");
        for other in ["photo.jpg", film, "agenttheater-1.jpg", "notes.txt", &upper] {
            put(other, 9000);
        }
        put(&name("1"), 9000);
        put(&name("2"), 5);
        // Names of ours that are something else.
        fs::write(b.0.join("outside"), "x").unwrap();
        symlink(b.0.join("outside"), outbox.join(name("3"))).unwrap();
        fs::create_dir(outbox.join(name("4"))).unwrap();
        fs::write(outbox.join(name("4")).join("kept"), "x").unwrap();
        b.adapter();
        assert!(!outbox.join(name("1")).exists());
        assert_eq!((b.waiting(), b.read("outside").as_str()), (8, "x"));
        assert!(outbox.join(name("4")).join("kept").exists());
        // An outbox that is a link is refused, and nothing behind it is touched.
        let fake = b.0.join("fake");
        put(&name("1"), 9000);
        symlink(&outbox, &fake).unwrap();
        assert!(MuseAdapter::new(b.0.join("sdk"), fake).is_err());
        assert_eq!(b.waiting(), 9);
    }
    #[tokio::test]
    async fn only_a_complete_answer_after_a_normal_end_counts() {
        for (mode, fault) in [
            ("fail", Fault::Exit(Some(1))),
            ("partial", Fault::Exit(Some(3))),
            ("long", Fault::TooLong),
            ("binary", Fault::Encoding),
        ] {
            let b = Bench::new(mode);
            let outcome = call(&b, parcel(None)).await;
            assert_eq!(outcome, Outcome::Uncertain(fault), "{mode}");
        }
    }
    #[tokio::test]
    async fn without_an_ack_the_arrival_is_enough() {
        let comment = || Parcel {
            ack: None,
            message: message::comment("s-b2", [(1000, "やあ")]),
            ..parcel(None)
        };
        let accepted = |text: &str, complete| Outcome::Accepted {
            text: text.into(),
            complete,
        };
        let exit = |code| Outcome::Uncertain(Fault::Exit(code));
        for (mode, outcome) in [
            ("", accepted("", true)),
            ("reply", accepted("そうだね\n", true)),
            ("binary", accepted("は\u{fffd}い\n", true)),
            ("partial", accepted("途中まで\n", false)),
            ("none", accepted("", false)),
            ("fail", exit(Some(1))),
            ("usage", exit(Some(2))),
            ("signal", exit(None)),
            ("long", Outcome::Uncertain(Fault::TooLong)),
        ] {
            let b = Bench::new("ack");
            fs::write(b.0.join("comment-mode"), mode).unwrap();
            assert_eq!(call(&b, comment()).await, outcome, "{mode}");
            let args = b.read("args");
            let args: Vec<_> = args.lines().collect();
            assert_eq!(args[3..], ["--wait", "30", "-"], "{mode}");
        }
        let b = Bench::new("ack");
        fs::write(b.0.join("comment-mode"), "hang").unwrap();
        let mut a = b.adapter();
        assert_eq!(a.linger(), Duration::from_secs(90));
        (a.comment_wait, a.grace) = (1, Duration::ZERO);
        let running = a.prepare(&comment()).unwrap().launch().unwrap();
        assert_eq!(running.await, Outcome::Uncertain(Fault::Timeout));
        // Whichever wait is the longer one decides how long to keep away.
        a.comment_wait = 60;
        assert_eq!(a.linger(), Duration::from_secs(105));
    }
    #[tokio::test]
    async fn a_hanging_program_is_killed_with_its_children() {
        for dropped in [false, true] {
            let b = Bench::new("hang");
            let mut a = b.adapter();
            (a.wait, a.grace) = (1, Duration::ZERO);
            let running = a.prepare(&parcel(Some(vec![1]))).unwrap().launch().unwrap();
            let begun = Instant::now();
            if dropped {
                let wait = Duration::from_millis(500);
                assert!(tokio::time::timeout(wait, running).await.is_err());
            } else {
                assert_eq!(running.await, Outcome::Uncertain(Fault::Timeout));
            }
            assert!(begun.elapsed() < Duration::from_secs(5));
            assert_eq!(b.waiting(), 0);
            for name in ["pid", "child"] {
                let path = format!("/proc/{}/stat", b.read(name).trim());
                // The orphan is reaped by init, the program by tokio, both shortly after.
                let gone = || fs::read_to_string(&path).map_or(true, |s| s.contains(") Z "));
                while !gone() {
                    assert!(begun.elapsed() < Duration::from_secs(10), "{name}");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }
}
