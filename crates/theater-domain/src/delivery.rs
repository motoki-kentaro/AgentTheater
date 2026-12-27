use crate::{
    BatchId, Epoch, Event, EventId, Generation, MediaMs, Observed, Playback, PlaybackError,
    Progress, Scope, Track,
};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Pending,
    Sending,
    Acknowledged,
    /// Taken by the other side, which was not asked for an acknowledgement. Says nothing about
    /// whether it was read.
    Accepted,
    Failed,
    Unknown,
    Discarded,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DispatchError {
    Busy,
    Blocked,
    Duplicate,
    InvalidEvent,
    NotPending,
    NotAllowed,
    Empty,
    Overflow,
    /// Identifiers chosen by the caller cannot be compressed, so there is a limit.
    TooMany,
    NoFlight,
    WrongBatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub batch: BatchId,
    pub last: u64,
}
/// Match the reference splitlines boundaries, including lone CR.
const BREAKS: [char; 10] = [
    '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
];
impl Receipt {
    pub fn header(&self) -> String {
        format!("ACK {} {}", self.batch.as_str(), self.last)
    }
    pub fn matches(&self, reply: &str) -> bool {
        let mut lines = reply.split(BREAKS);
        lines.next() == Some(self.header().as_str())
            && !lines.any(|line| line.trim_start().starts_with("ACK "))
    }
    /// What follows the acknowledgement. None unless the reply is a valid one. Free text,
    /// nothing in it commands anything.
    pub fn comment<'a>(&self, reply: &'a str) -> Option<&'a str> {
        self.matches(reply)
            .then(|| reply.split_once(BREAKS).map_or("", |(_, rest)| rest).trim())
    }
}

pub enum Outcome<'a> {
    /// Only a successful transport exit may supply an ACK.
    Reply(&'a str),
    /// The transport proves that it arrived. Counts only where no ACK was asked for.
    Accepted,
    /// Caller can prove that nothing was delivered.
    NotSent,
    Uncertain,
}

/// Most attempts kept in full. Older ones are compressed, see `Session::compress`.
pub const HISTORY: usize = 1024;
/// Batch identifiers chosen by the caller. Issued ones need no storage.
pub const FOREIGN_BATCHES: usize = 1024;

struct Attempt {
    state: Delivery,
    epoch: Epoch,
    track: Track,
    start: MediaMs,
    end: MediaMs,
}
/// What remains of forgotten attempts of one track in the current epoch.
#[derive(Clone, Copy)]
struct Floor {
    start: MediaMs,
    end: MediaMs,
}
struct Flight {
    receipt: Receipt,
    ids: Vec<EventId>,
    /// Whether nothing but its ACK ends it well.
    ack: bool,
}

/// Keep one owner across seeks and analysis restarts. Event IDs must remain
/// stable for the same media content throughout this viewing session.
///
/// Identifiers of the form `e{epoch}-...` belong to that epoch alone. Only those are ever
/// forgotten, and in a way that keeps them refused.
pub struct Session {
    playback: Playback,
    pending: HashMap<EventId, Event>,
    attempted: HashMap<EventId, Attempt>,
    /// Oldest attempt first.
    order: VecDeque<EventId>,
    floors: [Option<Floor>; 2],
    forgotten: u64,
    batches: HashSet<BatchId>,
    /// Highest number issued, and highest number used.
    issued: u64,
    used: u64,
    flight: Option<Flight>,
    cursor: u64,
    blocked: bool,
}
impl Session {
    pub fn new(scope: Scope) -> Self {
        Self {
            playback: Playback::new(scope),
            pending: HashMap::new(),
            attempted: HashMap::new(),
            order: VecDeque::new(),
            floors: [None; 2],
            forgotten: 0,
            batches: HashSet::new(),
            issued: 0,
            used: 0,
            flight: None,
            cursor: 0,
            blocked: false,
        }
    }
    pub fn playback(&self) -> &Playback {
        &self.playback
    }
    pub fn observe(&mut self, scope: &Scope, span: Observed) -> Result<(), PlaybackError> {
        self.playback.observe(scope, span)
    }
    pub fn report(
        &mut self,
        scope: &Scope,
        track: Track,
        next: Progress,
    ) -> Result<(), PlaybackError> {
        self.playback.report(scope, track, next)
    }
    pub fn release(&mut self, scope: &Scope, until: MediaMs) -> Result<(), PlaybackError> {
        self.playback.release(scope, until)
    }
    pub fn seek(&mut self, epoch: Epoch) -> Result<(), PlaybackError> {
        self.playback.seek(epoch)?;
        self.pending.clear();
        // Identifiers of the epoch before are refused from now on by their form.
        self.floors = [None; 2];
        Ok(())
    }
    pub fn restart_analysis(&mut self, generation: Generation) -> Result<(), PlaybackError> {
        self.playback.restart_analysis(generation)?;
        self.pending.clear();
        Ok(())
    }
    pub fn cursor(&self) -> u64 {
        self.cursor
    }
    pub fn blocked(&self) -> bool {
        self.blocked
    }
    pub fn state(&self, id: &EventId) -> Option<Delivery> {
        if self.pending.contains_key(id) {
            Some(Delivery::Pending)
        } else {
            self.attempted.get(id).map(|a| a.state)
        }
    }
    /// Attempts kept in full, and those compressed.
    pub fn history(&self) -> (usize, u64) {
        (self.attempted.len(), self.forgotten)
    }
    /// Whether the identifier can only ever be registered in the epoch of its event.
    fn bound(id: &EventId, epoch: Epoch) -> bool {
        id.as_str()
            .strip_prefix('e')
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(n, _)| n == epoch.0.to_string())
    }
    fn attempt(&mut self, event: &Event, state: Delivery) {
        let attempt = Attempt {
            state,
            epoch: event.scope.epoch,
            track: event.track(),
            start: event.dependency.start,
            end: event.dependency.end,
        };
        self.attempted.insert(event.id.clone(), attempt);
        self.order.push_back(event.id.clone());
        self.compress();
    }
    /// Forgets the oldest finished attempts beyond `HISTORY` without admitting any of them
    /// again. Of an earlier epoch the identifier itself is refused. In the current one nothing
    /// that starts before the end of a forgotten event of its track is accepted, and only
    /// events behind the viewer are forgotten: analysis never starts over in front of there.
    fn compress(&mut self) {
        if self.attempted.len() <= HISTORY {
            return;
        }
        let epoch = self.playback.scope().epoch;
        let watched = self.playback.watched().last().map(|r| r.end);
        // Down to half, so that this runs rarely.
        let mut excess = self.attempted.len() - HISTORY / 2;
        let (attempted, floors) = (&mut self.attempted, &mut self.floors);
        let forgotten = &mut self.forgotten;
        self.order.retain(|id| {
            let Some(a) = attempted.get(id).filter(|_| excess > 0) else {
                return excess == 0;
            };
            let over = matches!(
                a.state,
                Delivery::Acknowledged | Delivery::Failed | Delivery::Discarded
            );
            let behind = a.epoch < epoch || watched.is_some_and(|t| a.end <= t);
            if !over || !behind || !Self::bound(id, a.epoch) {
                return true;
            }
            if a.epoch == epoch {
                let floor = &mut floors[usize::from(a.track == Track::Audio)];
                let old = floor.unwrap_or(Floor {
                    start: a.start,
                    end: a.end,
                });
                *floor = Some(Floor {
                    start: old.start.max(a.start),
                    end: old.end.max(a.end),
                });
            }
            attempted.remove(id);
            excess -= 1;
            *forgotten += 1;
            false
        });
    }
    /// True for everything that `compress` may have forgotten.
    fn compressed(&self, event: &Event) -> bool {
        self.forgotten > 0
            && (!Self::bound(&event.id, self.playback.scope().epoch)
                || self.floors[usize::from(event.track() == Track::Audio)].is_some_and(|f| {
                    event.dependency.start <= f.start || event.dependency.start < f.end
                }))
    }
    pub fn register(&mut self, event: Event) -> Result<(), DispatchError> {
        if self.state(&event.id).is_some() || self.compressed(&event) {
            return Err(DispatchError::Duplicate);
        }
        if &event.scope != self.playback.scope() || !event.dependency.valid() {
            return Err(DispatchError::InvalidEvent);
        }
        self.pending.insert(event.id.clone(), event);
        Ok(())
    }
    pub fn discard(&mut self, id: &EventId) -> Result<(), DispatchError> {
        let event = self.pending.remove(id).ok_or(DispatchError::NotPending)?;
        self.attempt(&event, Delivery::Discarded);
        Ok(())
    }
    pub fn eligible(&self, id: &EventId) -> Option<&Event> {
        self.pending
            .get(id)
            .filter(|e| !self.blocked && self.playback.allows(e, Delivery::Pending))
    }

    /// A new batch identifier. Each number is accepted once and only in rising order, which
    /// needs no record of the earlier ones.
    pub fn issue(&mut self) -> Option<BatchId> {
        self.issued = self.issued.checked_add(1)?;
        BatchId::new(format!(
            "{}-b{}",
            self.playback.scope().session.as_str(),
            self.issued
        ))
    }
    fn number(&self, batch: &BatchId) -> Option<u64> {
        batch
            .as_str()
            .strip_prefix(self.playback.scope().session.as_str())?
            .strip_prefix("-b")?
            .parse()
            .ok()
    }

    /// A batch of events alone.
    pub fn begin(
        &mut self,
        scope: &Scope,
        batch: BatchId,
        ids: Vec<EventId>,
    ) -> Result<Receipt, DispatchError> {
        self.begin_with(scope, batch, ids, 0)
    }
    /// Validate the entire batch before consuming any event or identifier. Notifications that
    /// are no events take a number of the sequence each, and share the one flight there is.
    pub fn begin_with(
        &mut self,
        scope: &Scope,
        batch: BatchId,
        ids: Vec<EventId>,
        notices: u64,
    ) -> Result<Receipt, DispatchError> {
        self.idle(scope)?;
        if ids.is_empty() && notices == 0 {
            return Err(DispatchError::Empty);
        }
        if self.reused(&batch) || ids.iter().collect::<HashSet<_>>().len() != ids.len() {
            return Err(DispatchError::Duplicate);
        }
        if ids.iter().any(|id| self.eligible(id).is_none()) {
            return Err(DispatchError::NotAllowed);
        }
        let last = self
            .cursor
            .checked_add(ids.len() as u64)
            .and_then(|n| n.checked_add(notices))
            .ok_or(DispatchError::Overflow)?;
        self.consume(&batch)?;
        for id in &ids {
            if let Some(event) = self.pending.remove(id) {
                self.attempt(&event, Delivery::Sending);
            }
        }
        let receipt = Receipt { batch, last };
        self.flight = Some(Flight {
            receipt: receipt.clone(),
            ids,
            ack: true,
        });
        Ok(receipt)
    }
    /// A delivery without events that asks for no ACK. It shares the one flight there is and
    /// the batch identifiers, but takes no number of the sequence.
    pub fn begin_comment(
        &mut self,
        scope: &Scope,
        batch: BatchId,
    ) -> Result<Receipt, DispatchError> {
        self.idle(scope)?;
        if self.reused(&batch) {
            return Err(DispatchError::Duplicate);
        }
        self.consume(&batch)?;
        let receipt = Receipt {
            batch,
            last: self.cursor,
        };
        self.flight = Some(Flight {
            receipt: receipt.clone(),
            ids: vec![],
            ack: false,
        });
        Ok(receipt)
    }
    /// Whether anything may begin in this scope.
    fn idle(&self, scope: &Scope) -> Result<(), DispatchError> {
        if scope != self.playback.scope() {
            return Err(DispatchError::NotAllowed);
        }
        if self.blocked {
            return Err(DispatchError::Blocked);
        }
        if self.flight.is_some() {
            return Err(DispatchError::Busy);
        }
        Ok(())
    }
    fn reused(&self, batch: &BatchId) -> bool {
        match self.number(batch) {
            Some(n) => n <= self.used || n > self.issued,
            None => self.batches.contains(batch),
        }
    }
    fn consume(&mut self, batch: &BatchId) -> Result<(), DispatchError> {
        match self.number(batch) {
            Some(n) => self.used = n,
            None if self.batches.len() >= FOREIGN_BATCHES => return Err(DispatchError::TooMany),
            None => drop(self.batches.insert(batch.clone())),
        }
        Ok(())
    }

    pub fn finish(
        &mut self,
        batch: &BatchId,
        outcome: Outcome<'_>,
    ) -> Result<Delivery, DispatchError> {
        let current = self.flight.as_ref().ok_or(DispatchError::NoFlight)?;
        if &current.receipt.batch != batch {
            return Err(DispatchError::WrongBatch);
        }
        let state = match outcome {
            Outcome::Reply(reply) if current.ack && current.receipt.matches(reply) => {
                self.cursor = current.receipt.last;
                Delivery::Acknowledged
            }
            Outcome::Accepted if !current.ack => Delivery::Accepted,
            Outcome::NotSent => Delivery::Failed,
            _ => {
                self.blocked = true;
                Delivery::Unknown
            }
        };
        for id in &current.ids {
            if let Some(a) = self.attempted.get_mut(id) {
                a.state = state;
            }
        }
        self.flight = None;
        Ok(state)
    }
}
