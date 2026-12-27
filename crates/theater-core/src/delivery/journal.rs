//! Which deliveries were begun and how they ended, on disk before anything is started.
//!
//! One line per record: the first eight digits of its SHA-256, a space, JSON. No message, no
//! picture, no name of a work.
use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Finished deliveries kept. Unknown ones are kept for good, released or not.
pub const FINISHED: usize = 256;
/// Unknown ones that fit. Beyond this nothing is sent at all.
pub const UNKNOWN: usize = 256;
/// The file is compacted above this size.
pub const BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sending {
    pub at: u64,
    pub session: String,
    pub batch: String,
    pub first: u64,
    pub last: u64,
    pub target: String,
    pub media: String,
    pub epoch: u64,
    pub generation: u64,
    pub kinds: Vec<String>,
    /// SHA-256 over message and picture.
    pub hash: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum End {
    Acknowledged,
    /// Arrived, without an acknowledgement being asked for. Versions before this one take the
    /// word for damage and refuse to start.
    Accepted,
    NotSent,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Record {
    /// The user allowed this session to write to this target.
    Approved {
        at: u64,
        session: String,
        target: String,
    },
    Sending(Sending),
    Done {
        at: u64,
        batch: String,
        end: End,
    },
    /// The user accepts that nobody will know the fate of this delivery, and opens its target
    /// again. It stays unknown and is never sent again.
    Released {
        at: u64,
        batch: String,
        target: String,
    },
}
#[derive(Debug, Clone)]
struct Item {
    sending: Sending,
    /// None while under way.
    end: Option<(u64, End)>,
    released: Option<u64>,
    /// Begun by an earlier process. If that one was killed, its program may still run.
    foreign: bool,
}
impl Item {
    fn unknown(&self) -> bool {
        matches!(self.end, Some((_, End::Unknown)))
    }
    fn finished(&self) -> bool {
        self.end.is_some() && !self.unknown()
    }
}
/// What is known about one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Open,
    UnderWay,
    /// The delivery whose fate is unknown, and how long its program may still run.
    Quarantined(Box<Sending>, Duration),
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Something other than its last, unfinished line is damaged. Left as it is.
    #[error("line {0} of the journal is damaged")]
    Damaged(usize),
    #[error("used by another process")]
    Locked,
    /// A write failed before. What is on disk is uncertain.
    #[error("the journal failed earlier")]
    Failed,
    #[error("too many deliveries of unknown fate")]
    Full,
    /// One delivery at a time, whatever its session or target.
    #[error("another delivery is under way")]
    Busy,
    #[error("the fate of an earlier delivery to this target is unknown")]
    Quarantined,
    #[error("this target is not quarantined because of that delivery")]
    NotQuarantined,
}
pub struct Journal {
    path: PathBuf,
    _lock: File,
    file: File,
    size: u64,
    /// Oldest first.
    all: VecDeque<Item>,
    opened: Instant,
    failed: bool,
}
pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as u64)
}
pub fn hash(message: &str, picture: Option<&[u8]>) -> String {
    let mut h = Sha256::new();
    h.update((message.len() as u64).to_le_bytes());
    h.update(message);
    h.update(picture.unwrap_or_default());
    hex(&h.finalize())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn encode(record: &Record) -> io::Result<Vec<u8>> {
    let json = serde_json::to_string(record)?;
    let sum = hex(&Sha256::digest(&json)[..4]);
    Ok(format!("{sum} {json}\n").into_bytes())
}
fn decode(line: &[u8]) -> Option<Record> {
    let (sum, json) = std::str::from_utf8(line).ok()?.split_once(' ')?;
    (sum == hex(&Sha256::digest(json)[..4])).then(|| serde_json::from_str(json).ok())?
}
fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(path)
}
impl Journal {
    /// Whatever was under way when the last process ended is of unknown fate now.
    pub fn open(dir: &Path, name: &str) -> Result<Self, Error> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let lock = open(&dir.join(format!("{name}.lock")))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| Error::Locked)?;
        let path = dir.join(format!("{name}.journal"));
        let mut file = open(&path)?;
        let mut data = vec![];
        file.read_to_end(&mut data)?;
        // A line without its end was being written when the machine stopped. Nothing depends
        // on it yet: no program starts before its line is complete, and without the line of
        // its end a delivery counts as unknown.
        let whole = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let mut journal = Self {
            path,
            _lock: lock,
            file,
            size: whole as u64,
            all: VecDeque::new(),
            opened: Instant::now(),
            failed: false,
        };
        for (i, line) in data[..whole].split_inclusive(|b| *b == b'\n').enumerate() {
            let record = decode(&line[..line.len() - 1]).ok_or(Error::Damaged(i + 1))?;
            journal.apply(record).ok_or(Error::Damaged(i + 1))?;
        }
        journal.all.iter_mut().for_each(|i| i.foreign = true);
        if whole < data.len() {
            journal.file.set_len(whole as u64)?;
            journal.file.sync_all()?;
        }
        File::open(dir)?.sync_all()?;
        let open: Vec<_> = journal
            .all
            .iter()
            .filter(|i| i.end.is_none())
            .map(|i| i.sending.batch.clone())
            .collect();
        for batch in open {
            journal.done(&batch, End::Unknown)?;
        }
        journal.compact()?;
        Ok(journal)
    }
    fn apply(&mut self, record: Record) -> Option<()> {
        match record {
            Record::Approved { .. } => {}
            Record::Sending(s) => {
                if self.find(&s.batch).is_some() {
                    return None;
                }
                self.all.push_back(Item {
                    sending: s,
                    end: None,
                    released: None,
                    foreign: false,
                });
            }
            Record::Done { at, batch, end } => {
                let item = self.find(&batch).filter(|i| i.end.is_none())?;
                item.end = Some((at, end));
            }
            Record::Released { at, batch, target } => {
                let fits = |i: &&mut Item| {
                    i.unknown() && i.released.is_none() && i.sending.target == target
                };
                self.find(&batch).filter(fits)?.released = Some(at);
            }
        }
        Some(())
    }
    fn find(&mut self, batch: &str) -> Option<&mut Item> {
        self.all.iter_mut().find(|i| i.sending.batch == batch)
    }
    fn write(&mut self, record: Record) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        let line = encode(&record)?;
        // Until it is known to be on disk, assume the worst.
        self.failed = true;
        let written = self.file.write_all(&line);
        if let Err(e) = written.and_then(|()| self.file.sync_data()) {
            // Should the line have reached the disk after all, it must not say more to the
            // next process than was granted in this one.
            let _ = self.file.set_len(self.size);
            let _ = self.file.sync_data();
            return Err(e.into());
        }
        self.failed = false;
        self.size += line.len() as u64;
        self.apply(record);
        Ok(())
    }
    fn closing(&self, target: &str) -> Option<&Item> {
        let closes = |i: &&Item| i.sending.target == target && i.unknown() && i.released.is_none();
        self.all.iter().find(closes)
    }
    /// The delivery whose unknown fate closes this target. Neither time nor a new session
    /// opens it again, only `release`.
    pub fn quarantine(&self, target: &str) -> Option<&Sending> {
        self.closing(target).map(|i| &i.sending)
    }
    pub fn usable(&self) -> bool {
        !self.failed
    }
    /// `linger` is the longest that a program can outlive the process that started it.
    pub fn standing(&self, target: &str, linger: Duration) -> Standing {
        let open = |i: &Item| i.end.is_none() && i.sending.target == target;
        if self.all.iter().any(open) {
            return Standing::UnderWay;
        }
        let Some(item) = self.closing(target) else {
            return Standing::Open;
        };
        // One started by this process is dead and reaped, or its fate would still be open.
        // The clock of the machine may have been set, the time since the opening cannot.
        let since = Duration::from_millis(now().saturating_sub(item.sending.at));
        let left = linger.saturating_sub(since.max(self.opened.elapsed()));
        let left = if item.foreign { left } else { Duration::ZERO };
        Standing::Quarantined(Box::new(item.sending.clone()), left)
    }
    /// Opens the target again, on the explicit wish of a user who was told about `batch`.
    /// Nothing about that delivery changes.
    pub fn release(&mut self, target: &str, batch: &str, linger: Duration) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        match self.standing(target, linger) {
            Standing::UnderWay => Err(Error::Busy),
            Standing::Quarantined(s, left) if s.batch == batch => {
                if !left.is_zero() {
                    return Err(Error::Busy);
                }
                self.write(Record::Released {
                    at: now(),
                    batch: batch.into(),
                    target: target.into(),
                })
            }
            _ => Err(Error::NotQuarantined),
        }
    }
    pub fn approve(&mut self, session: &str, target: &str) -> Result<(), Error> {
        self.write(Record::Approved {
            at: now(),
            session: session.into(),
            target: target.into(),
        })
    }
    /// Only once this returned may anything be started.
    pub fn begin(&mut self, sending: Sending) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        if self.quarantine(&sending.target).is_some() {
            return Err(Error::Quarantined);
        }
        if self.all.iter().any(|i| i.end.is_none()) {
            return Err(Error::Busy);
        }
        if self.all.iter().filter(|i| i.unknown()).count() >= UNKNOWN {
            return Err(Error::Full);
        }
        self.write(Record::Sending(sending))
    }
    pub fn done(&mut self, batch: &str, end: End) -> Result<(), Error> {
        self.write(Record::Done {
            at: now(),
            batch: batch.into(),
            end,
        })?;
        self.compact()
    }
    /// Replaces the file by one with the unknown and the latest finished deliveries.
    fn compact(&mut self) -> Result<(), Error> {
        let finished = self.all.iter().filter(|i| i.finished()).count();
        // Memory is bounded at once, the file from time to time.
        for _ in FINISHED..finished {
            if let Some(i) = self.all.iter().position(Item::finished) {
                self.all.remove(i);
            }
        }
        if self.size <= BYTES || self.failed {
            return Ok(());
        }
        let mut data = vec![];
        for i in &self.all {
            let batch = || i.sending.batch.clone();
            data.extend(encode(&Record::Sending(i.sending.clone()))?);
            if let Some((at, end)) = i.end {
                let batch = batch();
                data.extend(encode(&Record::Done { at, batch, end })?);
            }
            if let Some(at) = i.released {
                data.extend(encode(&Record::Released {
                    at,
                    batch: batch(),
                    target: i.sending.target.clone(),
                })?);
            }
        }
        let next = self.path.with_extension("next");
        self.failed = true;
        match fs::remove_file(&next) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let mut file = open(&next)?;
        file.write_all(&data)?;
        file.sync_all()?;
        fs::rename(&next, &self.path)?;
        if let Some(dir) = self.path.parent() {
            File::open(dir)?.sync_all()?;
        }
        (self.file, self.size, self.failed) = (file, data.len() as u64, false);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            Self(std::env::temp_dir().join(theater_media::opaque::<16>().unwrap()))
        }
        /// A program that another test starts holds the lock for a moment, between its fork
        /// and its exec.
        fn open(&self) -> Result<Journal, Error> {
            for _ in 0..100 {
                match Journal::open(&self.0, "x") {
                    Err(Error::Locked) => std::thread::sleep(std::time::Duration::from_millis(10)),
                    other => return other,
                }
            }
            Err(Error::Locked)
        }
        fn path(&self) -> PathBuf {
            self.0.join("x.journal")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn sending(batch: impl ToString, target: &str) -> Sending {
        Sending {
            at: 1,
            session: "s".into(),
            batch: batch.to_string(),
            first: 1,
            last: 2,
            target: target.into(),
            media: "m".into(),
            epoch: 0,
            generation: 1,
            kinds: vec!["SEEK".into()],
            hash: hash("m", None),
        }
    }
    #[test]
    fn whatever_was_under_way_is_unknown_after_a_crash() {
        let d = Dir::new();
        let mut j = d.open().unwrap();
        j.approve("s", "t").unwrap();
        j.begin(sending(1, "t")).unwrap();
        // One at a time, for every target.
        assert!(matches!(j.begin(sending(2, "u")), Err(Error::Busy)));
        j.done("1", End::Acknowledged).unwrap();
        j.begin(sending(2, "t")).unwrap();
        j.done("2", End::NotSent).unwrap();
        assert!(j.quarantine("t").is_none());
        j.begin(sending(3, "t")).unwrap();
        assert!(matches!(d.open(), Err(Error::Locked)));
        drop(j);
        // Every later start says the same.
        for _ in 0..2 {
            let mut j = d.open().unwrap();
            assert_eq!(j.quarantine("t").unwrap().batch, "3");
            assert!(matches!(j.begin(sending(4, "t")), Err(Error::Quarantined)));
            assert!(j.quarantine("u").is_none());
        }
        let text = fs::read_to_string(d.path()).unwrap();
        assert_eq!(
            text.lines().count(),
            7,
            "one entry for the unknown one\n{text}"
        );
    }
    #[test]
    fn an_accepted_delivery_is_finished_for_good() {
        let d = Dir::new();
        let mut j = d.open().unwrap();
        // It takes no number of the sequence.
        let comment = |batch: &str| Sending {
            first: 3,
            last: 2,
            kinds: vec!["USER_COMMENT".into()],
            ..sending(batch, "t")
        };
        j.begin(comment("1")).unwrap();
        j.done("1", End::Accepted).unwrap();
        for _ in 0..2 {
            assert_eq!(j.standing("t", Duration::ZERO), Standing::Open);
            j.size = BYTES + 1;
            j.compact().unwrap();
            drop(j);
            j = d.open().unwrap();
            assert_eq!(j.find("1").unwrap().end.unwrap().1, End::Accepted);
        }
        let text = fs::read_to_string(d.path()).unwrap();
        assert!(text.contains("\"end\":\"accepted\""));
        // Under way when the process ends, it is as unknown as any other.
        j.begin(comment("2")).unwrap();
        drop(j);
        let j = d.open().unwrap();
        assert_eq!(j.quarantine("t").unwrap().batch, "2");
        drop(j);
        // A version that does not know a word refuses to start, and leaves the file alone.
        let json = r#"{"kind":"done","at":1,"batch":"2","end":"later"}"#;
        let line = format!("{} {json}\n", hex(&Sha256::digest(json)[..4]));
        fs::write(d.path(), &line).unwrap();
        assert!(matches!(d.open(), Err(Error::Damaged(1))));
        assert_eq!(fs::read_to_string(d.path()).unwrap(), line);
    }
    #[test]
    fn damage_is_never_repaired_but_an_unfinished_line_is_no_damage() {
        let d = Dir::new();
        let mut j = d.open().unwrap();
        j.begin(sending(1, "t")).unwrap();
        j.done("1", End::Unknown).unwrap();
        drop(j);
        let good = fs::read(d.path()).unwrap();
        // Lost power while writing the next line.
        for tail in [&b"0123"[..], b"01234567 {\"kind\":\"sen"] {
            fs::write(d.path(), [&good, tail].concat()).unwrap();
            assert!(d.open().unwrap().quarantine("t").is_some());
            assert_eq!(fs::read(d.path()).unwrap(), good);
        }
        let first = good.iter().position(|b| *b == b'\n').unwrap() + 1;
        let mut flipped = good.clone();
        flipped[20] ^= 1;
        for (bad, line) in [
            (flipped, 1),
            // The delivery is missing, or is there twice.
            (good[first..].to_vec(), 1),
            ([&good, &good[..first]].concat(), 3),
            ([&good, &b"\n"[..]].concat(), 3),
        ] {
            fs::write(d.path(), &bad).unwrap();
            assert!(matches!(d.open(), Err(Error::Damaged(n)) if n == line));
            assert_eq!(fs::read(d.path()).unwrap(), bad, "left for a human");
        }
    }
    #[test]
    fn a_failed_write_ends_all_deliveries() {
        let d = Dir::new();
        let mut j = d.open().unwrap();
        j.begin(sending(1, "t")).unwrap();
        let good = std::mem::replace(
            &mut j.file,
            OpenOptions::new().write(true).open("/dev/full").unwrap(),
        );
        assert!(matches!(j.done("1", End::Acknowledged), Err(Error::Io(_))));
        // Not even if the disk recovers.
        j.file = good;
        assert!(matches!(j.begin(sending(2, "u")), Err(Error::Failed)));
        assert!(matches!(j.approve("s", "u"), Err(Error::Failed)));
        drop(j);
        assert!(d.open().unwrap().quarantine("t").is_some());
    }
    #[test]
    fn a_release_is_explicit_recorded_and_changes_nothing_else() {
        let zero = Duration::ZERO;
        let d = Dir::new();
        let mut j = d.open().unwrap();
        j.begin(sending(1, "t")).unwrap();
        assert_eq!(j.standing("t", zero), Standing::UnderWay);
        assert!(matches!(j.release("t", "1", zero), Err(Error::Busy)));
        j.done("1", End::Unknown).unwrap();
        for (target, batch) in [("t", "2"), ("u", "1")] {
            let wrong = j.release(target, batch, zero);
            assert!(matches!(wrong, Err(Error::NotQuarantined)));
        }
        let before = fs::read(d.path()).unwrap();
        // Not recorded, not released.
        let full = OpenOptions::new().write(true).open("/dev/full").unwrap();
        let good = std::mem::replace(&mut j.file, full);
        assert!(matches!(j.release("t", "1", zero), Err(Error::Io(_))));
        assert!(j.quarantine("t").is_some() && !j.usable());
        j.file = good;
        assert!(matches!(j.release("t", "1", zero), Err(Error::Failed)));
        drop(j);
        let mut j = d.open().unwrap();
        j.release("t", "1", zero).unwrap();
        assert_eq!(j.standing("t", zero), Standing::Open);
        let twice = j.release("t", "1", zero);
        assert!(matches!(twice, Err(Error::NotQuarantined)));
        // It only adds a line, and the number of the batch stays used.
        assert!(fs::read(d.path()).unwrap().starts_with(&before));
        j.begin(sending(2, "t")).unwrap();
        j.done("2", End::Acknowledged).unwrap();
        j.size = BYTES + 1;
        j.compact().unwrap();
        drop(j);
        let mut j = d.open().unwrap();
        assert!(j.quarantine("t").is_none());
        let old = j.find("1").unwrap();
        assert!(old.unknown() && old.released.is_some());
        // The next unknown one closes it again.
        j.begin(sending(3, "t")).unwrap();
        j.done("3", End::Unknown).unwrap();
        assert_eq!(j.quarantine("t").unwrap().batch, "3");
    }
    #[test]
    fn a_program_that_outlived_its_process_delays_the_release() {
        let d = Dir::new();
        let mut j = d.open().unwrap();
        let begun = |batch: u64, target: &str, at| Sending {
            at,
            ..sending(batch, target)
        };
        j.begin(begun(1, "t", now())).unwrap();
        drop(j);
        let mut j = d.open().unwrap();
        let hour = Duration::from_secs(3600);
        let Standing::Quarantined(_, left) = j.standing("t", hour) else {
            panic!()
        };
        assert!(left > hour - Duration::from_secs(60));
        assert!(matches!(j.release("t", "1", hour), Err(Error::Busy)));
        // Long ago, or the clock was set back since: then the time in this process counts.
        j.begin(begun(2, "u", 1)).unwrap();
        j.done("2", End::Unknown).unwrap();
        j.begin(begun(3, "v", now() * 2)).unwrap();
        drop(j);
        let mut j = d.open().unwrap();
        j.release("u", "2", hour).unwrap();
        assert!(matches!(j.release("v", "3", hour), Err(Error::Busy)));
        std::thread::sleep(Duration::from_millis(20));
        j.release("v", "3", Duration::from_millis(10)).unwrap();
    }
    #[test]
    fn size_is_bounded_and_the_unknown_stay() {
        let d = Dir::new();
        let mut j = d.open().unwrap();
        j.begin(sending("lost", "t")).unwrap();
        j.done("lost", End::Unknown).unwrap();
        for n in 0..FINISHED + 50 {
            j.begin(sending(n, "u")).unwrap();
            j.done(&n.to_string(), End::Acknowledged).unwrap();
        }
        assert_eq!(j.all.len(), FINISHED + 1);
        let before = j.size;
        j.size = BYTES + 1;
        j.begin(sending("last", "u")).unwrap();
        j.done("last", End::Acknowledged).unwrap();
        assert!(j.size < before && j.size == fs::metadata(d.path()).unwrap().len());
        drop(j);
        let mut j = d.open().unwrap();
        assert_eq!(
            (j.all.len(), j.quarantine("t").is_some()),
            (FINISHED + 1, true)
        );
        assert!(!d.0.join("x.next").exists());
        // Too many of unknown fate stop everything.
        for n in 1..UNKNOWN {
            let id = format!("u{n}");
            j.begin(sending(&id, &id)).unwrap();
            j.done(&id, End::Unknown).unwrap();
        }
        assert!(matches!(j.begin(sending("more", "new")), Err(Error::Full)));
    }
}
