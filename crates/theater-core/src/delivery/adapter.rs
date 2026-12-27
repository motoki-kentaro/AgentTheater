//! What delivery needs from the other side.
use std::{fmt, future::Future, io, pin::Pin, sync::Arc, time::Duration};

/// Everything one call hands over. Immutable once it is made.
#[derive(Clone)]
pub struct Parcel {
    pub batch: String,
    /// First line of a valid answer. None if no acknowledgement is asked for, and then the
    /// arrival alone counts.
    pub ack: Option<String>,
    pub message: String,
    /// A JPEG of at most 2 MiB.
    pub sheet: Option<Arc<Vec<u8>>>,
    /// Session of the other side. None for the mock.
    pub target: Option<String>,
}
/// Without a word of what is in it.
impl fmt::Debug for Parcel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sheet = self.sheet.as_ref().map_or(0, |s| s.len());
        write!(
            f,
            "Parcel({}, {} + {sheet} bytes)",
            self.batch,
            self.message.len()
        )
    }
}
/// Why nobody knows whether it arrived.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Fault {
    #[error("no answer in time")]
    Timeout,
    #[error("the program ended with {0:?}")]
    Exit(Option<i32>),
    #[error("the answer is too long")]
    TooLong,
    #[error("the answer is not text")]
    Encoding,
    #[error("input or output failed")]
    Io,
    #[error("the first line is not the expected ACK")]
    Ack,
    #[error("the result could not be recorded")]
    Journal,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Complete answer after a normal end. Whether it holds a valid ACK is not decided here.
    Reply(String),
    /// It arrived, for a parcel without `ack` only. The text may be empty, and is only a part
    /// of the answer unless `complete`.
    Accepted {
        text: String,
        complete: bool,
    },
    Uncertain(Fault),
}
/// Dropping it kills whatever still runs.
pub type Running = Pin<Box<dyn Future<Output = Outcome> + Send>>;

/// Ready to go. `launch` hands everything over at once or not at all: an error means that
/// nothing was started. It must not block, because the owner of the viewing calls it.
pub trait Prepared: Send {
    fn launch(self: Box<Self>) -> io::Result<Running>;
}
pub trait AgentAdapter: Send + Sync {
    /// May block. Nothing leaves this program yet.
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>>;
    /// The longest that a started delivery goes on after this process was killed.
    fn linger(&self) -> Duration {
        Duration::ZERO
    }
}

type Script = Arc<dyn Fn(&Parcel) -> (Duration, Outcome) + Send + Sync>;
/// Answers by itself. Nothing leaves this program.
#[derive(Clone)]
pub struct MockAdapter(Script);
impl MockAdapter {
    /// Tests decide on every answer.
    pub fn scripted(
        script: impl Fn(&Parcel) -> (Duration, Outcome) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(script))
    }
}
impl Default for MockAdapter {
    fn default() -> Self {
        Self::scripted(|p| {
            const REMARK: &str = "（モック応答です。実際には送信していません）";
            let outcome = match &p.ack {
                Some(ack) if p.sheet.is_some() => Outcome::Reply(format!("{ack}\n{REMARK}")),
                Some(ack) => Outcome::Reply(ack.clone()),
                None => Outcome::Accepted {
                    text: REMARK.into(),
                    complete: true,
                },
            };
            (Duration::from_secs(2), outcome)
        })
    }
}
struct Rehearsal(Script, Parcel);
impl Prepared for Rehearsal {
    fn launch(self: Box<Self>) -> io::Result<Running> {
        let (delay, outcome) = (self.0)(&self.1);
        Ok(Box::pin(async move {
            tokio::time::sleep(delay).await;
            outcome
        }))
    }
}
impl AgentAdapter for MockAdapter {
    fn prepare(&self, parcel: &Parcel) -> io::Result<Box<dyn Prepared>> {
        Ok(Box::new(Rehearsal(self.0.clone(), parcel.clone())))
    }
}
