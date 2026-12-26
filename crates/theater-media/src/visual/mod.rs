//! One stream per immutable scope. Consume updates in order, then check the terminal report.
mod detector;
mod images;
pub(crate) mod pipes;
mod process;

use super::{Library, patience::Late};
pub use images::{MAX_BYTES, contact_sheet, sheet_columns};
pub use pipes::drain;
use std::{io, path::PathBuf, time::Duration};
use theater_domain::{Event, MediaMs, Scope};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("media unavailable or not verified")]
    Media,
    #[error("invalid, missing or inconsistent video timing")]
    Timing,
    #[error("incomplete raw frame")]
    Truncated,
    #[error("invalid image or capacity exceeded")]
    Image,
    #[error("decoder stalled")]
    Timeout,
    /// It kept working, but far too slowly. Another attempt may succeed on a calmer host.
    #[error("decoder too slow on this host")]
    Slow,
    #[error("decoder exited unsuccessfully: {0}")]
    Exit(std::process::ExitStatus),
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Cpu,
    Vaapi,
}
/// The usual device of VA-API.
pub const DEVICE: &str = "/dev/dri/renderD128";
pub struct Config {
    pub backend: Backend,
    /// The device of `Vaapi`.
    pub device: PathBuf,
    pub start: MediaMs,
    /// Absolute media time. R5 advances this as the viewer progresses.
    pub through: MediaMs,
    /// Longest time without output or any work of the decoder, and a third of the longest
    /// time without output. Never applies to a deliberate pause or to a slow consumer.
    pub stall: Duration,
}

pub struct Selected {
    pub event: Event,
    pub reason: &'static str,
    pub score: f64,
    pub jpeg: Vec<u8>,
    pub encoding: Duration,
}

pub struct Update {
    pub scope: Scope,
    pub pts: i64,
    pub ticks_per_second: u32,
    /// Register first, then advance the visual watermark.
    pub selected: Option<Selected>,
    pub watermark: MediaMs,
}
#[derive(Debug)]
pub struct Eof {
    pub frames: u64,
    pub watermark: MediaMs,
}
#[derive(Debug)]
pub struct Report {
    pub scope: Scope,
    pub outcome: Result<Eof>,
    pub stderr_tail: Vec<u8>,
}

pub const OUTPUT_CAPACITY: usize = 4;
pub struct Stream {
    updates: mpsc::Receiver<Update>,
    limit: watch::Sender<MediaMs>,
    cancel: watch::Sender<bool>,
    task: JoinHandle<Report>,
    pid: u32,
}

impl Library {
    /// For seek or generation changes cancel and join the old stream, then start a fresh one.
    pub async fn visual(&self, scope: Scope, config: Config) -> Result<Stream> {
        if config.stall.is_zero() || config.start > config.through {
            return Err(Error::Timing);
        }
        let (mut file, entry) = self
            .open_entry(scope.media.as_str())
            .map_err(|_| Error::Media)?;
        let video = match entry.video {
            Some(info) => info,
            None => {
                use std::io::Seek;
                let (_, info, _) = super::probe::probe(file.try_clone()?)
                    .await
                    .map_err(|_| Error::Media)?;
                file.rewind()?;
                info
            }
        };
        tokio::task::spawn_blocking(move || process::launch(file, video, scope, config)).await?
    }
}
impl Stream {
    pub fn queued(&self) -> usize {
        self.updates.len()
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub async fn next(&mut self) -> Option<Update> {
        self.updates.recv().await
    }
    pub fn advance(&self, time: MediaMs) -> Result<()> {
        self.limit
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
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    /// After draining next() or requesting cancellation. Early finish closes the consumer.
    pub async fn finish(mut self) -> Result<Report> {
        self.updates.close();
        Ok(self.task.await?)
    }
}
