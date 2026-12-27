//! From what the viewer has fully seen to a companion, and back.
//!
//! `link` decides inside the owner task what may be sent and when. `drive` does everything
//! that takes time: composing, writing the journal, waiting. `AgentAdapter` knows the other
//! side. Nothing here is specific to one of them except `muse`.
mod adapter;
pub(crate) mod api;
mod context;
mod journal;
mod link;
pub(crate) mod message;
mod muse;
pub use adapter::{AgentAdapter, Fault, MockAdapter, Outcome, Parcel, Prepared, Running};
pub(crate) use api::{Report, overlay, report};
pub use context::*;
pub use journal::{End, Error as JournalError, Journal, Sending, Standing};
pub(crate) use link::*;
pub use link::{Author, COMMENT, COMMENTS, Comment, QUEUE, Said, UTTERANCE};
pub use message::Kind as Notice;
pub use muse::{MuseAdapter, PROGRAM, valid_target};

use crate::{
    joint::{Reason, Refusal},
    owner::{Ask, Owner},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use theater_media::Library;
use tokio::{task::spawn_blocking, time::sleep};

pub const LANGUAGE: &str = "ja";

#[derive(Debug, Clone, Copy)]
pub struct Pacing {
    /// Between the starts of two deliveries.
    pub least: Duration,
    /// A batch goes out after this long, unless speech is still being analysed,
    pub target: Duration,
    /// and then after this long.
    pub most: Duration,
    /// How often to look.
    pub poll: Duration,
}
impl Default for Pacing {
    fn default() -> Self {
        Self {
            least: Duration::from_secs(5),
            target: Duration::from_secs(10),
            most: Duration::from_secs(15),
            poll: Duration::from_millis(250),
        }
    }
}
impl Pacing {
    /// `last` is the time since the last start, `waited` since there is something to send.
    fn due(&self, last: Option<Duration>, waited: Duration, full: bool, pending: bool) -> bool {
        last.is_none_or(|t| t >= self.least)
            && (full || waited >= self.most || waited >= self.target && !pending)
    }
}
#[test]
fn pacing() {
    let p = Pacing::default();
    let due = |last: Option<u64>, waited, full, pending| {
        let s = Duration::from_secs;
        p.due(last.map(s), s(waited), full, pending)
    };
    // Never closer than five seconds, not even when full.
    assert!(!due(Some(4), 60, true, false) && due(Some(5), 0, true, false));
    assert!(!due(None, 9, false, false) && due(None, 10, false, false));
    // Unfinished speech holds public events back for a while only.
    assert!(!due(None, 14, false, true) && due(None, 15, false, true));
}
/// Real deliveries. They need a journal, the mock does not.
#[derive(Clone)]
pub struct Live {
    adapter: Arc<dyn AgentAdapter>,
    journal: Arc<Mutex<Journal>>,
}
impl Live {
    pub fn new(adapter: impl AgentAdapter + 'static, journal: Journal) -> Self {
        Self {
            adapter: Arc::new(adapter),
            journal: Arc::new(Mutex::new(journal)),
        }
    }
    /// Runs on a thread that may wait for the disk. A panic there counts as a broken journal.
    async fn journal<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Journal) -> Result<T, JournalError> + Send + 'static,
    ) -> Result<T, JournalError> {
        let journal = self.journal.clone();
        let work = move || f(&mut *journal.lock().map_err(|_| JournalError::Failed)?);
        spawn_blocking(work)
            .await
            .map_err(|_| JournalError::Failed)?
    }
}
#[derive(Clone, Default)]
pub struct Settings {
    pub mock: MockAdapter,
    pub live: Option<Live>,
    pub pacing: Pacing,
}
impl Settings {
    pub(crate) fn check(&self) -> Result<(), Refusal> {
        let p = &self.pacing;
        let valid = p.least <= p.target && p.target <= p.most && !p.poll.is_zero();
        valid.then_some(()).ok_or(Refusal::Settings)
    }
}
/// A target as the user sees it.
pub(crate) struct Target {
    pub standing: Standing,
    /// Without a usable journal nothing is sent and nothing is released.
    pub usable: bool,
}
impl Settings {
    fn live(&self, target: &str) -> Result<Live, Refusal> {
        if !valid_target(target) {
            return Err(Refusal::Target);
        }
        self.live.clone().ok_or(Refusal::NoAdapter)
    }
    pub(crate) async fn target(&self, target: &str) -> Result<Target, Refusal> {
        let live = self.live(target)?;
        let (target, linger) = (target.to_owned(), live.adapter.linger());
        let look = live.journal(move |j| {
            Ok(Target {
                standing: j.standing(&target, linger),
                usable: j.usable(),
            })
        });
        look.await.map_err(|_| Refusal::Journal)
    }
    pub(crate) async fn release(&self, target: &str, batch: &str) -> Result<(), Refusal> {
        let live = self.live(target)?;
        let (target, batch) = (target.to_owned(), batch.to_owned());
        let linger = live.adapter.linger();
        let released = live.journal(move |j| j.release(&target, &batch, linger));
        released.await.map_err(|e| match e {
            JournalError::Busy => Refusal::TargetBusy,
            JournalError::NotQuarantined => Refusal::NotQuarantined,
            _ => Refusal::Journal,
        })
    }
}
/// The explicit wish of the user to watch together.
#[derive(Debug, Clone, Default)]
pub struct Join {
    pub track: usize,
    pub context: ViewingContext,
    /// Session of the other side. None is the mock, never a default chat.
    pub target: Option<String>,
    /// The user allowed this session to send to that target. Whether it exists, and is no
    /// main chat, nobody but the user can tell.
    pub approved: bool,
    /// Refused if the viewer has seeked since.
    pub epoch: Option<u64>,
}
impl Settings {
    /// Everything about the target that can be checked, and the approval on record.
    pub(crate) async fn approve(&self, session: &str, join: &Join) -> Result<Carrier, Refusal> {
        let Some(target) = join.target.clone() else {
            return Ok(Carrier {
                adapter: Arc::new(self.mock.clone()),
                live: None,
            });
        };
        if !valid_target(&target) {
            return Err(Refusal::Target);
        }
        if !join.approved {
            return Err(Refusal::Approval);
        }
        let live = self.live.clone().ok_or(Refusal::NoAdapter)?;
        let session = session.to_owned();
        let approved = live.journal(move |j| {
            if j.quarantine(&target).is_some() {
                return Err(JournalError::Quarantined);
            }
            j.approve(&session, &target)
        });
        match approved.await {
            Ok(()) => Ok(Carrier {
                adapter: live.adapter.clone(),
                live: Some(live),
            }),
            Err(JournalError::Quarantined) => Err(Refusal::Quarantined),
            Err(_) => Err(Refusal::Journal),
        }
    }
}
/// The adapter chosen for one run.
pub(crate) struct Carrier {
    adapter: Arc<dyn AgentAdapter>,
    live: Option<Live>,
}

/// Delivers for one start of a joint viewing until it is over, one delivery at a time.
pub(crate) async fn drive(
    owner: Owner,
    library: Arc<Library>,
    carrier: Carrier,
    session: String,
    run: u64,
    poll: Duration,
) {
    loop {
        let step = owner.ask(|r| Ask::Plan(session.clone(), run, r)).await;
        let end = match step {
            Ok(Ok(Step::Go(plan))) => deliver(&owner, &library, &carrier, plan).await,
            Ok(Ok(Step::Wait)) => Ok(false),
            _ => return,
        };
        match end {
            Ok(true) => {}
            Ok(false) => sleep(poll).await,
            Err(reason) => {
                let halt = |r| Ask::Halt(session.clone(), run, reason, r);
                let _ = owner.ask(halt).await;
                return;
            }
        }
    }
}
/// False if nothing was started. An error ends the joint viewing.
async fn deliver(
    owner: &Owner,
    library: &Arc<Library>,
    carrier: &Carrier,
    mut plan: Box<Plan>,
) -> Result<bool, Reason> {
    let session = plan.session().to_owned();
    let (receipt, pin, ack) = (plan.receipt.clone(), plan.pin.clone(), plan.ack());
    let batch = receipt.batch.as_str().to_owned();
    let mut parcel = Parcel {
        batch: batch.clone(),
        ack: ack.then(|| receipt.header()),
        message: std::mem::take(&mut plan.message),
        sheet: None,
        target: plan.target.clone(),
    };
    let pictures = std::mem::take(&mut plan.pictures);
    let adapter = carrier.adapter.clone();
    let compose = spawn_blocking(move || {
        if !pictures.is_empty() {
            let panels: Vec<&[u8]> = pictures.iter().map(|p| p.as_slice()).collect();
            let sheet = theater_media::visual::contact_sheet(&panels).ok()?;
            parcel.sheet = Some(Arc::new(sheet));
        }
        let picture = parcel.sheet.as_ref().map(|s| s.as_slice());
        let hash = journal::hash(&parcel.message, picture);
        Some((adapter.prepare(&parcel).ok()?, hash))
    });
    let composed = compose.await.ok().flatten();
    let (prepared, hash) = composed.ok_or(Reason::DeliveryFailed("compose"))?;
    if !crate::joint::intact(library, pin, Duration::from_secs(5)).await {
        return Ok(false);
    }
    // On disk first. If this process dies from here on, the delivery counts as unknown.
    if let (Some(live), Some(target)) = (&carrier.live, plan.target.clone()) {
        let sending = Sending {
            at: journal::now(),
            session: session.clone(),
            batch: batch.clone(),
            first: plan.first,
            last: receipt.last,
            target,
            media: plan.scope.media.as_str().into(),
            epoch: plan.scope.epoch.0,
            generation: plan.scope.generation.0,
            kinds: plan.kinds.iter().map(|k| k.name().into()).collect(),
            hash,
        };
        match live.journal(move |j| j.begin(sending)).await {
            Ok(()) => {}
            Err(JournalError::Busy) => return Ok(false),
            Err(JournalError::Quarantined) => return Err(Reason::DeliveryUnknown),
            Err(_) => return Err(Reason::DeliveryFailed("journal")),
        }
    }
    let record = async |end| match &carrier.live {
        Some(live) => {
            let batch = batch.clone();
            live.journal(move |j| j.done(&batch, end)).await
        }
        None => Ok(()),
    };
    // An owner that is gone may have started it, so then the record stays open.
    let launched = owner.ask(|r| Ask::Launch(plan, prepared, r)).await;
    let running = match launched {
        Ok(Ok(Launched::Running(running))) => running,
        Err(_) => return Err(Reason::DeliveryUnknown),
        _ => {
            let kept = record(End::NotSent).await;
            return kept.map_or(Err(Reason::DeliveryFailed("journal")), |()| Ok(false));
        }
    };
    let mut answer = match running.await {
        Outcome::Reply(text) if ack && receipt.matches(&text) => Ok(Answered::Ack(text)),
        Outcome::Accepted { text, complete } if !ack => Ok(Answered::Accepted { text, complete }),
        Outcome::Uncertain(fault) => Err(fault),
        // Also an arrival without the ACK that was asked for.
        Outcome::Reply(_) | Outcome::Accepted { .. } => Err(Fault::Ack),
    };
    let end = match &answer {
        Ok(Answered::Ack(_)) => End::Acknowledged,
        Ok(Answered::Accepted { .. }) => End::Accepted,
        Err(_) => End::Unknown,
    };
    // A good end that could not be recorded would count as unknown after a restart,
    // so it does now.
    if record(end).await.is_err() {
        answer = answer.and(Err(Fault::Journal));
    }
    let settle = |r| Ask::Settle(session, receipt.batch, answer, r);
    let _ = owner.ask(settle).await;
    Ok(true)
}
