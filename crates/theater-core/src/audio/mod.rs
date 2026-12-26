//! Client for the audio-worker process. Contains no inference code.
//!
//! One `Worker` serves one `Analysis` at a time and keeps its models between them.
mod check;
mod link;
mod supervisor;
mod worker;
pub use supervisor::Supervisor;
pub use worker::Worker;

use std::{ffi::OsString, path::PathBuf, process::ExitStatus, time::Duration};
use theater_domain::{Event, MediaMs, Scope};
use theater_ipc::{FaultKind, Positions, Utterance};
use theater_media::audio as media;
use tokio::sync::{mpsc, oneshot, watch};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Lost {
    #[error("worker could not be started: {0}")]
    Spawn(String),
    #[error("worker closed the connection")]
    Closed,
    #[error("worker did not answer in time")]
    Unresponsive,
    #[error("one inference exceeded its time limit")]
    Overrun,
    #[error("worker broke the contract: {0}")]
    Contract(String),
    #[error("worker reported {0:?}: {1}")]
    Fault(FaultKind, String),
    #[error("stopped")]
    Stopped,
}
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cancelled")]
    Cancelled,
    /// `Report::source` has the reason.
    #[error("audio source failed")]
    Source,
    #[error("look-ahead limit may not move backwards")]
    Window,
    /// This analysis failed. The worker is still usable.
    #[error("inference: {0}")]
    Inference(String),
    #[error(transparent)]
    Worker(#[from] Lost),
    #[error("worker is still busy with the previous analysis")]
    Busy,
    #[error("worker failed too often, next attempt after {0:?}")]
    Exhausted(Duration),
}

/// What has to be in the directory of the model.
pub const MODEL_FILES: [&str; 3] = ["model.int8.onnx", "model.int8.weights", "tokens.txt"];

#[derive(Clone, Debug)]
pub struct Settings {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// From process start until the models are loaded.
    pub ready: Duration,
    /// Longest silence of the connection while this side is reading it.
    pub respond: Duration,
    /// Longest single native call.
    pub inference: Duration,
    /// Grace for a cancellation or shutdown before the process group is killed.
    pub stop: Duration,
}
impl Settings {
    pub fn new(program: PathBuf, args: Vec<OsString>) -> Self {
        Self {
            program,
            args,
            ready: Duration::from_secs(60),
            respond: Duration::from_secs(10),
            inference: Duration::from_secs(60),
            stop: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Speech {
    /// Register before the next update is taken.
    pub event: Event,
    pub detail: Utterance,
}
/// Take in order: speech always precedes the progress that covers it.
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Speech(Speech),
    /// Never an event. Recognised, but its borders were not settled by silence.
    Provisional(Utterance),
    Progress(Progress),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub samples: Positions,
    /// Audio watermark for `Session::report`. None before anything is settled.
    pub watermark: Option<MediaMs>,
    /// The detector has seen everything up to here, whatever is still open.
    pub examined: MediaMs,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eof {
    pub first: MediaMs,
    pub end: MediaMs,
    pub watermark: Option<MediaMs>,
    /// Start of speech that the end of the media cut off.
    pub open: Option<MediaMs>,
}
#[derive(Debug)]
pub struct Report {
    pub scope: Scope,
    pub outcome: Result<Eof, Error>,
    pub source: Option<media::Report>,
}
/// How a worker process ended. Always reaped.
#[derive(Debug, Clone)]
pub struct Exit {
    pub reason: Lost,
    pub status: Option<ExitStatus>,
    pub stderr_tail: Vec<u8>,
}

pub const OUTPUT_CAPACITY: usize = 8;
pub struct Analysis {
    scope: Scope,
    updates: mpsc::Receiver<Update>,
    window: media::Window,
    cancel: watch::Sender<bool>,
    done: oneshot::Receiver<Report>,
}
impl Analysis {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn queued(&self) -> usize {
        self.updates.len()
    }
    /// None means the analysis is over: `finish` tells how.
    pub async fn next(&mut self) -> Option<Update> {
        self.updates.recv().await
    }
    /// Look-ahead limit in absolute media time.
    pub fn advance(&self, time: MediaMs) -> Result<(), Error> {
        self.window.advance(time).map_err(|_| Error::Window)
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    /// Finishing before `next` returned None cancels.
    pub async fn finish(mut self) -> Report {
        self.updates.close();
        match self.done.await {
            Ok(report) => report,
            Err(_) => Report {
                scope: self.scope,
                outcome: Err(Lost::Stopped.into()),
                source: None,
            },
        }
    }
}
