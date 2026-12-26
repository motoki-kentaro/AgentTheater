//! Incremental 16 kHz mono float PCM with verified timing. One stream per immutable scope.
use super::{
    Library,
    patience::{Late, patient},
    visual::pipes,
};
use command_fds::{CommandFdExt, FdMapping};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use std::{
    fs::File,
    io,
    os::unix::process::CommandExt,
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};
use theater_domain::{MediaMs, Scope};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    net::unix::pipe,
    process::Child,
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

pub const RATE: u64 = 16_000;
/// Samples per output chunk, 100 ms. Only the last chunk may be shorter.
pub const CHUNK: usize = 1600;
pub const OUTPUT_CAPACITY: usize = 4;
/// Every timestamp FFmpeg reports covers this many samples, 10 ms. Shorter than one
/// compressed packet, so a gap cannot hide between two timestamps.
const STEP: usize = 160;
/// Rounding between the container clock and 16 kHz, 2 ms. Measured against the first sample.
const JITTER: u64 = 32;
/// How far decoded audio may end before the duration declared by the container.
const SHORT: u64 = RATE / 4;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("media unavailable or not verified")]
    Media,
    #[error("audio track not available")]
    Track,
    #[error("unsupported, missing or discontinuous audio timing")]
    Timing,
    #[error("audio ended early or inside a sample")]
    Truncated,
    #[error("non-finite sample")]
    Sample,
    #[error("decoder stalled")]
    Timeout,
    /// It kept working, but far too slowly. Another attempt may succeed on a calmer host.
    #[error("decoder too slow on this host")]
    Slow,
    #[error("decoder exited unsuccessfully: {0}")]
    Exit(ExitStatus),
    #[error("cancelled")]
    Cancelled,
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
    #[error("worker: {0}")]
    Worker(#[from] tokio::task::JoinError),
}
pub type Result<T> = std::result::Result<T, Error>;
impl From<Late> for Error {
    fn from(late: Late) -> Self {
        match late {
            Late::Stuck => Self::Timeout,
            Late::Slow => Self::Slow,
        }
    }
}
impl From<super::visual::Error> for Error {
    fn from(e: super::visual::Error) -> Self {
        match e {
            super::visual::Error::Io(e) => Self::Io(e),
            _ => Self::Timing,
        }
    }
}

pub struct Config {
    /// Position among the audio streams of the file.
    pub track: usize,
    pub start: MediaMs,
    /// Absolute media time. The caller advances this as the viewer progresses.
    pub through: MediaMs,
    /// See `visual::Config::stall`.
    pub stall: Duration,
}

/// Untouched container timing, for reconciling the clocks of video, audio and browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub track: usize,
    pub stream_index: u64,
    /// The container time base is 1 / this.
    pub ticks_per_second: u32,
    pub start_pts: Option<i64>,
    pub duration_ts: Option<i64>,
}
impl Source {
    fn parse(track: usize, streams: &[Value]) -> Result<Self> {
        let info = streams.get(track).ok_or(Error::Track)?;
        Ok(Self {
            track,
            stream_index: info["index"].as_u64().ok_or(Error::Timing)?,
            ticks_per_second: info["time_base"]
                .as_str()
                .and_then(|s| s.strip_prefix("1/"))
                .and_then(|s| s.parse().ok())
                .filter(|&v| v > 0)
                .ok_or(Error::Timing)?,
            start_pts: info["start_pts"].as_i64(),
            duration_ts: info["duration_ts"].as_i64(),
        })
    }
    /// Declared end in 16 kHz samples.
    fn end(&self) -> Option<u64> {
        let ticks = self.start_pts?.checked_add(self.duration_ts?)?;
        let samples = u128::try_from(ticks).ok()? * u128::from(RATE);
        (samples / u128::from(self.ticks_per_second))
            .try_into()
            .ok()
    }
}

/// `start` is the absolute sample index in source time.
#[derive(Debug)]
pub struct Chunk {
    pub start: u64,
    pub samples: Vec<f32>,
}
impl Chunk {
    pub fn end(&self) -> u64 {
        self.start + self.samples.len() as u64
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eof {
    pub first: u64,
    pub end: u64,
}
#[derive(Debug)]
pub struct Report {
    pub scope: Scope,
    pub outcome: Result<Eof>,
    pub stderr_tail: Vec<u8>,
}

/// Moves the look-ahead limit. Usable while another task owns the stream.
#[derive(Clone)]
pub struct Window(watch::Sender<MediaMs>);
impl Window {
    pub fn advance(&self, time: MediaMs) -> Result<()> {
        self.0
            .send_if_modified(|current| {
                if time < *current {
                    return false;
                }
                *current = time;
                true
            })
            .then_some(())
            .ok_or(Error::Timing)
    }
}

pub struct Stream {
    scope: Scope,
    source: Source,
    chunks: mpsc::Receiver<Chunk>,
    window: Window,
    cancel: watch::Sender<bool>,
    task: JoinHandle<Report>,
    pid: u32,
}
impl Library {
    /// For seek or generation changes cancel and join the old stream, then start a fresh one.
    pub async fn audio(&self, scope: Scope, config: Config) -> Result<Stream> {
        if config.stall.is_zero()
            || config.start > config.through
            || config.start.0 > u64::from(u32::MAX) * 1000
        {
            return Err(Error::Timing);
        }
        let (mut file, entry) = self
            .open_entry(scope.media.as_str())
            .map_err(|_| Error::Media)?;
        let streams = match entry.audio {
            Some(info) => info,
            None => {
                use io::Seek;
                let (_, _, info) = super::probe::probe(file.try_clone()?)
                    .await
                    .map_err(|_| Error::Media)?;
                file.rewind()?;
                info
            }
        };
        let source = Source::parse(config.track, &streams)?;
        tokio::task::spawn_blocking(move || launch(file, source, scope, config)).await?
    }
}
impl Stream {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn source(&self) -> &Source {
        &self.source
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn queued(&self) -> usize {
        self.chunks.len()
    }
    pub fn window(&self) -> Window {
        self.window.clone()
    }
    /// Contiguous chunks. After None, finish tells a normal end from a failure.
    pub async fn next(&mut self) -> Option<Chunk> {
        self.chunks.recv().await
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    pub async fn finish(mut self) -> Result<Report> {
        self.chunks.close();
        Ok(self.task.await?)
    }
}

fn spawn(file: File, source: &Source, start: MediaMs) -> Result<(Child, pipe::Receiver)> {
    let (stamps, receiver) = pipe::pipe()?;
    let mut cmd = Command::new("nice");
    cmd.args(["-n", "10", "ffmpeg", "-nostdin", "-xerror", "-hide_banner"]);
    cmd.args(["-nostats", "-v", "info", "-threads", "1", "-copyts"]);
    if start.0 > 0 {
        // As for video: decode from before the target and drop preroll by actual PTS.
        cmd.args(["-noaccurate_seek", "-seek_timestamp", "1", "-ss"]);
        cmd.arg(format!("{}.{:03}", start.0 / 1000, start.0 % 1000));
    }
    cmd.args(["-protocol_whitelist", "fd", "-format_whitelist"]);
    cmd.args(["mov,mp4,m4a,3gp,3g2,mj2", "-fd", "0", "-i", "fd:"]);
    cmd.args(["-map", &format!("0:{}", source.stream_index)]);
    cmd.args(["-vn", "-sn", "-dn", "-filter_threads", "1", "-af"]);
    // aresample keeps source timestamps: a gap stays visible instead of being filled.
    cmd.arg(format!(
        r"aresample={RATE},aformat=sample_fmts=flt:channel_layouts=mono,asetnsamples=n={STEP}:p=0,ametadata=add:key=r3:value=1,ametadata=print:key=r3:direct=1:file='pipe\:3'"
    ));
    cmd.args(["-flush_packets", "1", "-c:a", "pcm_f32le", "-f", "f32le"]);
    cmd.arg("pipe:1");
    cmd.stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    cmd.fd_mappings(vec![FdMapping {
        parent_fd: stamps.into_blocking_fd()?,
        child_fd: 3,
    }])
    .map_err(io::Error::other)?;
    let child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()?;
    Ok((child, receiver))
}

/// Pairs raw samples with their timestamps and rejects anything not contiguous.
struct Reader<R> {
    data: R,
    stamps: pipes::Input<i64>,
    tasks: JoinSet<()>,
    first: Option<u64>,
    cursor: u64,
    ended: bool,
}
impl<R: AsyncRead + Unpin> Reader<R> {
    fn new(data: R, stamps: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let mut tasks = JoinSet::new();
        Self {
            data,
            stamps: pipes::stamps(stamps, &mut tasks),
            tasks,
            first: None,
            cursor: 0,
            ended: false,
        }
    }
    /// Appends one step and returns false at the end of both pipes.
    async fn step(&mut self, out: &mut Vec<f32>) -> Result<bool> {
        let mut bytes = [0; 4 * STEP];
        let mut n = 0;
        while n < bytes.len() {
            match self.data.read(&mut bytes[n..]).await? {
                0 => break,
                k => n += k,
            }
        }
        if n % 4 != 0 {
            return Err(Error::Truncated);
        }
        let pts = self.stamps.recv().await.transpose()?;
        let pts = match (n, pts) {
            (0, None) => {
                self.ended = true;
                return Ok(false);
            }
            (1.., Some(pts)) if !self.ended => u64::try_from(pts).map_err(|_| Error::Timing)?,
            _ => return Err(Error::Timing),
        };
        if self.first.is_none() {
            self.first = Some(pts);
            self.cursor = pts;
        }
        if pts.abs_diff(self.cursor) > JITTER {
            return Err(Error::Timing);
        }
        self.cursor += (n / 4) as u64;
        // A partial step is only valid as the last one.
        self.ended = n < bytes.len();
        for &b in bytes[..n].as_chunks::<4>().0 {
            let x = f32::from_le_bytes(b);
            if !x.is_finite() {
                return Err(Error::Sample);
            }
            out.push(x);
        }
        Ok(true)
    }
    /// Next chunk at or after `start`.
    async fn next(&mut self, start: u64) -> Result<Option<Chunk>> {
        loop {
            let mut samples = Vec::with_capacity(CHUNK);
            while samples.len() < CHUNK && self.step(&mut samples).await? {}
            if samples.is_empty() {
                return Ok(None);
            }
            let first = self.cursor - samples.len() as u64;
            let skip = (start.saturating_sub(first) as usize).min(samples.len());
            samples.drain(..skip);
            if !samples.is_empty() {
                return Ok(Some(Chunk {
                    start: first + skip as u64,
                    samples,
                }));
            }
        }
    }
}

async fn decode(
    reader: &mut Reader<impl AsyncRead + Unpin>,
    source: &Source,
    config: &Config,
    mut limit: watch::Receiver<MediaMs>,
    tx: &mpsc::Sender<Chunk>,
    pid: u32,
) -> Result<Eof> {
    let start = config.start.0 * RATE / 1000;
    let mut first = None;
    while let Some(chunk) = patient(config.stall, pid, reader.next(start)).await?? {
        let need = MediaMs((chunk.end() * 1000).div_ceil(RATE));
        limit
            .wait_for(|t| *t >= need)
            .await
            .map_err(|_| Error::Cancelled)?;
        first.get_or_insert(chunk.start);
        tx.send(chunk).await.map_err(|_| Error::Cancelled)?;
    }
    if source
        .end()
        .is_some_and(|end| end > start && reader.cursor + SHORT < end)
    {
        return Err(Error::Truncated);
    }
    // Started after the last sample: a normal end without any chunk.
    let empty = reader.first.map(|_| start);
    Ok(Eof {
        first: first.or(empty).ok_or(Error::Timing)?,
        end: reader.cursor.max(start),
    })
}

fn launch(file: File, source: Source, scope: Scope, config: Config) -> Result<Stream> {
    let (mut child, stamps) = spawn(file, &source, config.start)?;
    let pid = child.id().ok_or(Error::Timing)?;
    let stderr = child.stderr.take().unwrap();
    let mut reader = Reader::new(child.stdout.take().unwrap(), stamps);
    let window = Window(watch::Sender::new(config.through));
    let limit = window.0.subscribe();
    let (cancel, mut stop) = watch::channel(false);
    let (tx, chunks) = mpsc::channel(OUTPUT_CAPACITY);
    let task = tokio::spawn({
        let (scope, source) = (scope.clone(), source.clone());
        async move {
            let mut log = tokio::spawn(pipes::drain(stderr));
            let mut outcome = tokio::select! {
                biased;
                _ = stop.changed() => Err(Error::Cancelled),
                _ = tx.closed() => Err(Error::Cancelled),
                r = decode(&mut reader, &source, &config, limit, &tx, pid) => r,
            };
            reader.tasks.shutdown().await;
            drop(reader);
            let settled = matches!(outcome, Ok(_) | Err(Error::Timing | Error::Truncated));
            let status = if settled {
                tokio::select! {
                    _ = stop.changed() => { outcome = Err(Error::Cancelled); None }
                    r = timeout(config.stall, child.wait()) => {
                        if r.is_err() && outcome.is_ok() { outcome = Err(Error::Timeout) }
                        r.ok()
                    }
                }
            } else {
                None
            };
            match status {
                // Our own early close can also end the decoder, so keep a timing error.
                Some(Ok(code)) if !code.success() && !matches!(outcome, Err(Error::Timing)) => {
                    outcome = Err(Error::Exit(code));
                }
                Some(Ok(_)) => {}
                other => {
                    if let Some(Err(e)) = other {
                        outcome = Err(e.into());
                    }
                    if let Some(group) = Pid::from_raw(pid as i32) {
                        let _ = kill_process_group(group, Signal::KILL);
                    }
                    let _ = child.start_kill();
                    if let Err(e) = child.wait().await {
                        outcome = Err(e.into());
                    }
                }
            }
            let stderr_tail = match timeout(Duration::from_secs(2), &mut log).await {
                Ok(Ok(Ok(bytes))) => bytes,
                _ => {
                    log.abort();
                    vec![]
                }
            };
            Report {
                scope,
                outcome,
                stderr_tail,
            }
        }
    });
    Ok(Stream {
        scope,
        source,
        chunks,
        window,
        cancel,
        task,
        pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn reader(samples: usize, pts: &[i64]) -> Reader<Cursor<Vec<u8>>> {
        let log: String = pts
            .iter()
            .enumerate()
            .map(|(i, p)| format!("frame:{i} pts:{p} pts_time:0\nr3=1\n"))
            .collect();
        Reader::new(
            Cursor::new(vec![0; 4 * samples]),
            Cursor::new(log.into_bytes()),
        )
    }
    async fn all(mut r: Reader<Cursor<Vec<u8>>>, start: u64) -> Result<Vec<(u64, usize)>> {
        let mut out = vec![];
        while let Some(c) = r.next(start).await? {
            out.push((c.start, c.samples.len()));
        }
        Ok(out)
    }

    #[tokio::test]
    async fn contiguous_rounding_and_preroll() {
        let pts: Vec<i64> = (0..11).map(|i| 8000 + 160 * i + i % 2).collect();
        assert_eq!(
            all(reader(1680, &pts), 0).await.unwrap(),
            [(8000, 1600), (9600, 80)]
        );
        assert_eq!(
            all(reader(1680, &pts), 9000).await.unwrap(),
            [(9000, 600), (9600, 80)]
        );
        assert!(all(reader(1680, &pts), 90000).await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn gaps_overlaps_and_broken_pairs() {
        for (n, pts) in [
            (320, vec![0, 193]),   // gap
            (320, vec![200, 327]), // overlap
            (320, vec![0]),        // missing timestamp
            (160, vec![0, 160]),   // missing samples
            (320, vec![-160, 0]),  // negative
            (320, vec![0, 160, 320]),
        ] {
            assert!(all(reader(n, &pts), 0).await.is_err(), "{n} {pts:?}");
        }
        // Drift is measured from the first sample, so small errors cannot add up.
        let drift: Vec<i64> = (0..20).map(|i| 162 * i).collect();
        assert!(all(reader(3200, &drift), 0).await.is_err());
        let mut odd = reader(0, &[0]);
        odd.data = Cursor::new(vec![0; 6]);
        assert!(matches!(all(odd, 0).await, Err(Error::Truncated)));
        let mut nan = reader(0, &[0]);
        nan.data = Cursor::new(f32::NAN.to_le_bytes().to_vec());
        assert!(matches!(all(nan, 0).await, Err(Error::Sample)));
    }
    #[test]
    fn only_simple_time_bases() {
        let info = |tb: &str| serde_json::json!({"index":1,"time_base":tb,"start_pts":441,"duration_ts":44100});
        let s = Source::parse(0, &[info("1/44100")]).unwrap();
        assert_eq!((s.stream_index, s.end()), (1, Some(16160)));
        for tb in ["1001/30000", "1/0", "0/1", ""] {
            assert!(matches!(Source::parse(0, &[info(tb)]), Err(Error::Timing)));
        }
        assert!(matches!(
            Source::parse(1, &[info("1/16000")]),
            Err(Error::Track)
        ));
    }
}
