//! What one viewing session has told its companion. Plain state inside the owner task, so that
//! the last check before a delivery and its start cannot be separated.
use super::{
    Pacing,
    adapter::{Fault, Prepared, Running},
    context::{SessionHeader, Technical, ViewingContext, Work},
    message::{self, Controls, Envelope, Health, Kind, Omitted, Percept, Row},
};
use crate::{
    joint::{Answer, Detail, Outlook, Reason, Refusal, State},
    viewing::Viewing,
};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use theater_domain::{BatchId, Delivery, EventId, MediaMs, Receipt, Scope};
use theater_media::Pin;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// Comments kept per session, and characters of each.
pub const COMMENTS: usize = 500;
pub const COMMENT: usize = 1000;

#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    /// Rises by one within the session.
    pub id: u64,
    pub session: String,
    pub batch: String,
    /// The how manieth delivery of the session it answers.
    pub delivery: u64,
    /// Film covered by that delivery. None if it carried notifications only.
    pub span: Option<(u64, u64)>,
    pub received: String,
    pub text: String,
    /// The end was cut off.
    pub cut: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    Not,
    /// Also when its fate stays unknown.
    Sending,
    Done,
}
#[derive(Debug, Clone, PartialEq)]
pub struct Sent {
    pub batch: String,
    pub kinds: Vec<Kind>,
    pub state: Delivery,
    pub fault: Option<Fault>,
    /// When it was started, and how long the answer took.
    pub at: String,
    pub took: Option<Duration>,
}
struct Flight {
    receipt: Receipt,
    opening: bool,
    span: Option<(u64, u64)>,
    since: Instant,
    /// What the other side knew of the work before.
    work: Work,
}
/// What the other side was told last. Counted from the moment a delivery starts: it is either
/// acknowledged, or nothing follows it.
struct Told {
    work: Work,
    playback: (f64, bool),
    health: Health,
    lost: Omitted,
    end: bool,
}
const WELL: Health = Health {
    video: "ok",
    audio: "ok",
    reduced: false,
};
pub(crate) struct Link {
    pub header: SessionHeader,
    pub target: Option<String>,
    pub opened: Opened,
    /// Its target was closed and opened again. That takes a new session.
    pub retired: bool,
    run: u64,
    pacing: Pacing,
    told: Told,
    resume: Option<(u64, super::context::Commentary, super::context::Traits)>,
    /// Where the viewer left since the last notice, and where the latest seek ended.
    left: Option<u64>,
    landed: Option<u64>,
    /// As the user describes it now, and from where on.
    work: (u64, Work),
    /// Rate, paused, and since which position.
    playback: (f64, bool, u64),
    flight: Option<Flight>,
    started: Option<Instant>,
    /// Since when there is something to send.
    ready: Option<Instant>,
    pub comments: VecDeque<Comment>,
    said: u64,
    pub attempts: u64,
    pub acknowledged: u64,
    pub latest: Option<Sent>,
    /// Film between an event and its delivery, at the worst.
    pub lag: u64,
}

/// A wish to deliver, checked by the owner when the joint viewing starts.
pub(crate) struct Linking {
    pub context: ViewingContext,
    pub target: Option<String>,
    pub language: String,
    pub pacing: Pacing,
    /// Epoch in which the user pressed the button.
    pub epoch: Option<u64>,
}
pub(crate) struct Checked {
    header: SessionHeader,
    wish: Linking,
}
fn header(v: &Viewing, context: ViewingContext, language: &str) -> Result<SessionHeader, Refusal> {
    let name = v.meta["name"].as_str().unwrap_or_default();
    let context = context.complete(name).map_err(|e| Refusal::Context(e.0))?;
    let first = v.first.map_or(0, |t| t.0);
    let (at, rate) = v
        .last
        .as_ref()
        .map_or((first, 1.), |p| (p.current_time_ms, p.playback_rate));
    let playback = Technical::new(&v.meta, first, at, rate);
    Ok(SessionHeader::new(context, playback, language))
}
impl Linking {
    pub fn check(self, v: &Viewing) -> Result<Checked, Refusal> {
        let epoch = v.last.as_ref().map(|p| p.playback_epoch);
        if self.epoch.is_some() && self.epoch != epoch {
            return Err(Refusal::Epoch);
        }
        if v.link.as_ref().is_some_and(|l| l.target != self.target) {
            return Err(Refusal::TargetFixed);
        }
        if v.link.as_ref().is_some_and(|l| l.retired) {
            return Err(Refusal::Blocked);
        }
        let header = header(v, self.context.clone(), &self.language)?;
        Ok(Checked { header, wish: self })
    }
}
impl Checked {
    /// The joint viewing has started. The header goes out once per session, so a later start
    /// only resumes.
    pub fn establish(self, v: &mut Viewing, run: u64) {
        let Self { header, wish } = self;
        let Some(p) = v.last.as_ref() else {
            return;
        };
        let at = p.current_time_ms;
        let playback = (p.playback_rate, v.status(Instant::now()) == "pause", at);
        let work = header.work.clone();
        let told = Told {
            work: work.clone(),
            playback: (playback.0, playback.1),
            health: WELL,
            lost: Omitted::default(),
            end: false,
        };
        let Some(l) = v.link.as_mut().filter(|l| l.opened != Opened::Not) else {
            let old = v.link.take();
            let mut l = Link {
                header,
                target: wish.target,
                opened: Opened::Not,
                retired: false,
                run,
                pacing: wish.pacing,
                told,
                resume: None,
                left: None,
                landed: None,
                work: (at, work),
                playback,
                flight: None,
                started: None,
                ready: None,
                comments: VecDeque::new(),
                said: 0,
                attempts: 0,
                acknowledged: 0,
                latest: None,
                lag: 0,
            };
            if let Some(old) = old {
                (l.attempts, l.latest, l.started) = (old.attempts, old.latest, old.started);
            }
            v.link = Some(l);
            return;
        };
        l.run = run;
        l.pacing = wish.pacing;
        l.resume = Some((at, header.commentary, header.traits));
        l.header.commentary = header.commentary;
        l.header.traits = header.traits;
        (l.left, l.landed, l.ready) = (None, None, None);
        (l.told.lost, l.told.end) = (Omitted::default(), false);
        l.playback = playback;
        l.describe(at, work);
    }
}
impl Link {
    /// The viewer left this position by a seek.
    pub fn jumped(&mut self, from: u64) {
        self.left.get_or_insert(from);
        // Never the place of an earlier seek.
        self.landed = None;
        self.ready = None;
        self.told.end = false;
    }
    pub fn landed(&mut self, at: u64) {
        self.landed = Some(at);
    }
    pub fn played(&mut self, rate: f64, paused: bool, at: u64) {
        if (self.playback.0, self.playback.1) != (rate, paused) {
            self.playback = (rate, paused, at);
        }
    }
    fn describe(&mut self, at: u64, work: Work) {
        if self.work.1 != work {
            self.work = (at, work);
        }
    }
    pub fn work(&self) -> &Work {
        &self.work.1
    }
    /// Awaiting an answer since.
    pub fn waiting(&self) -> Option<Instant> {
        self.flight.as_ref().map(|f| f.since)
    }
    /// Nothing is left to say about the end of the film.
    pub fn closed(&self) -> bool {
        self.told.end && self.flight.is_none()
    }
    fn controls(&self, look: &Outlook) -> Controls {
        let (rate, paused, since) = self.playback;
        let (from, work) = &self.work;
        Controls {
            resume: self.resume,
            seek: self.left.zip(self.landed),
            content: (*work != self.told.work).then(|| (*from, work.clone())),
            // At the end the player pauses by itself.
            playback: (!look.ended && self.told.playback != (rate, paused))
                .then_some((since, rate, paused)),
            health: (look.health != self.told.health).then_some(look.health),
            end: (look.ended && !self.told.end).then_some(look.position.0),
        }
    }
    /// Whether now is the time, for a batch of these events and notifications.
    fn due(&mut self, look: &Outlook, controls: &Controls, now: Instant) -> bool {
        if look.events.is_empty() && !controls.urgent() {
            self.ready = None;
            return false;
        }
        let waited = now.duration_since(*self.ready.get_or_insert(now));
        let last = self.started.map(|t| now.duration_since(t));
        let full = look.ended || look.full;
        self.pacing.due(last, waited, full, look.audio == "pending")
    }
}

/// A delivery ready to be composed. Nothing is taken or promised yet.
pub(crate) struct Plan {
    pub scope: Scope,
    pub run: u64,
    pub pin: Arc<Pin>,
    pub receipt: Receipt,
    pub first: u64,
    pub target: Option<String>,
    pub kinds: Vec<Kind>,
    pub message: String,
    /// In the order of the panels.
    pub pictures: Vec<Arc<Vec<u8>>>,
    ids: Vec<EventId>,
    what: What,
    span: Option<(u64, u64)>,
    /// End of the oldest event.
    oldest: Option<MediaMs>,
}
#[derive(PartialEq)]
enum What {
    Opening(Box<SessionHeader>),
    Batch(Box<Controls>),
}
impl Plan {
    pub fn session(&self) -> &str {
        self.scope.session.as_str()
    }
}
pub(crate) enum Step {
    /// This run has nothing to do any more.
    Over,
    Wait,
    Go(Box<Plan>),
}
pub(crate) enum Launched {
    Running(Running),
    /// Something changed since the plan was made. Nothing was sent.
    Withdrawn,
    /// It could not be started. Nothing was sent, and the joint viewing is over.
    Failed,
}

pub(crate) fn plan(v: &mut Viewing, run: u64, now: Instant) -> Step {
    let playback = v.status(now).to_owned();
    let Some(link) = v.link.as_mut().filter(|l| l.run == run) else {
        return Step::Over;
    };
    if matches!(v.joint.state, State::Off | State::Stopped(_)) {
        return Step::Over;
    }
    if v.joint.in_flight() {
        return Step::Wait;
    }
    let Some(look) = v.joint.outlook(&v.domain, &playback) else {
        return Step::Wait;
    };
    let opening = link.opened == Opened::Not;
    let controls = link.controls(&look);
    if !opening && !link.due(&look, &controls, now) {
        return Step::Wait;
    }
    let events = if opening { &[][..] } else { &look.events[..] };
    let notices = if opening { 1 } else { controls.lines().len() };
    let cursor = v.domain.cursor();
    let Some(batch) = v.domain.issue() else {
        return Step::Over;
    };
    let receipt = Receipt {
        batch,
        last: cursor + (notices + events.len()) as u64,
    };
    let mut pictures = vec![];
    let mut rows = vec![];
    for c in events {
        let (start, end) = (c.event.dependency.start, c.event.dependency.end);
        let percept = match &c.detail {
            Detail::Frame { reason, jpeg, .. } => {
                pictures.push(jpeg.clone());
                Percept::Frame {
                    at: start.0,
                    panel: pictures.len(),
                    cause: reason,
                }
            }
            Detail::Speech(u) => Percept::Speech {
                from: start.0,
                to: end.0,
                text: &u.text,
            },
        };
        rows.push(Row {
            percept,
            again: c.again,
            late: look.sent.is_some_and(|t| start < t),
        });
    }
    let (kinds, message) = if opening {
        let text = message::opening(&link.header, cursor + 1, &receipt.header());
        (vec![Kind::SessionStart], text)
    } else {
        let (old, new) = (link.told.lost, look.lost);
        let envelope = Envelope {
            audio: look.audio,
            omitted: Omitted {
                stale: new.stale.saturating_sub(old.stale),
                load: new.load.saturating_sub(old.load),
                gaps: new.gaps.saturating_sub(old.gaps),
            },
        };
        message::batch(&controls, &rows, &envelope, cursor + 1, &receipt.header())
    };
    let ends = events.iter().map(|c| c.event.dependency.end);
    let starts = events.iter().map(|c| c.event.dependency.start);
    let span = starts.min().zip(ends.clone().max());
    Step::Go(Box::new(Plan {
        scope: v.domain.playback().scope().clone(),
        run,
        pin: look.pin.clone(),
        receipt,
        first: cursor + 1,
        target: link.target.clone(),
        kinds,
        message,
        pictures,
        ids: events.iter().map(|c| c.event.id.clone()).collect(),
        span: span.map(|(a, b)| (a.0, b.0)),
        oldest: ends.min(),
        what: if opening {
            What::Opening(Box::new(link.header.clone()))
        } else {
            What::Batch(Box::new(controls))
        },
    }))
}

/// The last check and the start in one step of the owner. A seek, a stop or a lost connection
/// is either seen here, or comes too late to take back what was handed over.
pub(crate) fn launch(
    v: &mut Viewing,
    plan: Plan,
    prepared: Box<dyn Prepared>,
    now: Instant,
) -> Launched {
    let playback = v.status(now).to_owned();
    let Some(link) = v.link.as_mut() else {
        return Launched::Withdrawn;
    };
    let Some(look) = v.joint.outlook(&v.domain, &playback) else {
        return Launched::Withdrawn;
    };
    let same = link.run == plan.run
        && link.target == plan.target
        && plan.scope == *v.domain.playback().scope()
        && Arc::ptr_eq(&look.pin, &plan.pin)
        && match &plan.what {
            What::Opening(h) => link.opened == Opened::Not && **h == link.header,
            What::Batch(c) => link.opened == Opened::Done && **c == link.controls(&look),
        };
    if !same || v.joint.in_flight() {
        return Launched::Withdrawn;
    }
    let notices = plan.receipt.last + 1 - plan.first - plan.ids.len() as u64;
    let batch = plan.receipt.batch.clone();
    // The domain checks every event against the gate and the freshness of this moment.
    let receipt = v
        .joint
        .commit(&mut v.domain, &batch, plan.ids, notices, now);
    let Some(receipt) = receipt else {
        return Launched::Withdrawn;
    };
    link.attempts += 1;
    let mut sent = Sent {
        batch: batch.as_str().into(),
        kinds: plan.kinds,
        state: Delivery::Sending,
        fault: None,
        at: stamp(),
        took: None,
    };
    // Nobody would accept the answer if both sides counted differently.
    let running = if receipt == plan.receipt {
        prepared.launch()
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    };
    let Ok(running) = running else {
        let _ = v.joint.finish(&mut v.domain, &batch, &Answer::NotSent);
        sent.state = Delivery::Failed;
        link.latest = Some(sent);
        v.joint
            .stop(&mut v.domain, Reason::DeliveryFailed("launch"));
        return Launched::Failed;
    };
    if let Some(end) = plan.oldest {
        link.lag = link.lag.max(look.position.0.saturating_sub(end.0));
    }
    link.latest = Some(sent);
    link.started = Some(now);
    link.ready = None;
    link.flight = Some(Flight {
        receipt,
        opening: matches!(plan.what, What::Opening(_)),
        span: plan.span,
        since: now,
        work: link.told.work.clone(),
    });
    match plan.what {
        What::Opening(_) => link.opened = Opened::Sending,
        What::Batch(c) => {
            link.resume = None;
            if c.seek.is_some() {
                (link.left, link.landed) = (None, None);
            }
            if let Some((_, work)) = c.content {
                link.told.work = work;
            }
            if let Some((_, rate, paused)) = c.playback {
                link.told.playback = (rate, paused);
            }
            link.told.health = look.health;
            link.told.lost = if plan.span.is_some() {
                look.lost
            } else {
                link.told.lost
            };
            link.told.end |= c.end.is_some();
        }
    }
    Launched::Running(running)
}

/// The end of a delivery, whatever became of the joint viewing meanwhile.
pub(crate) fn settle(
    v: &mut Viewing,
    batch: &BatchId,
    answer: Result<String, Fault>,
) -> Result<Delivery, Refusal> {
    let reply = match &answer {
        Ok(text) => Answer::Reply(text.clone()),
        Err(_) => Answer::Uncertain,
    };
    let state = v.joint.finish(&mut v.domain, batch, &reply)?;
    let session = v.domain.playback().scope().session.as_str().to_owned();
    let link = v.link.as_mut().ok_or(Refusal::NotLinked)?;
    let Some(flight) = link.flight.take() else {
        return Ok(state);
    };
    if let Some(sent) = link.latest.as_mut() {
        sent.state = state;
        sent.took = Some(flight.since.elapsed());
        sent.fault = match (&answer, state) {
            (Err(fault), _) => Some(fault.clone()),
            (Ok(_), Delivery::Unknown) => Some(Fault::Ack),
            _ => None,
        };
    }
    if state != Delivery::Acknowledged {
        link.told.work = flight.work;
        return Ok(state);
    }
    link.acknowledged += 1;
    if flight.opening {
        link.opened = Opened::Done;
    }
    let text = answer.ok();
    let text = text.as_deref().and_then(|t| flight.receipt.comment(t));
    if let Some((text, cut)) = text.and_then(clean) {
        link.said += 1;
        if link.comments.len() >= COMMENTS {
            link.comments.pop_front();
        }
        link.comments.push_back(Comment {
            id: link.said,
            session,
            batch: batch.as_str().into(),
            delivery: link.attempts,
            span: flight.span,
            received: stamp(),
            text,
            cut,
        });
    }
    Ok(state)
}
/// Text to show. No control characters, no endless remarks. None if nothing is left.
fn clean(text: &str) -> Option<(String, bool)> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut chars = text
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control());
    let kept: String = chars.by_ref().take(COMMENT).collect();
    let cut = chars.next().is_some();
    let kept = kept.trim();
    (!kept.is_empty()).then(|| (kept.to_owned(), cut))
}
/// Before a target is opened again: whoever used it so far never does again.
pub(crate) fn retire(v: &mut Viewing, target: &str) {
    let Some(link) = v.link.as_mut() else {
        return;
    };
    if link.target.as_deref() == Some(target) {
        link.retired = true;
        v.joint.stop(&mut v.domain, Reason::DeliveryUnknown);
    }
}
pub(crate) fn halt(v: &mut Viewing, run: u64, reason: Reason) {
    if v.link.as_ref().is_some_and(|l| l.run == run) {
        v.joint.stop(&mut v.domain, reason);
    }
}
/// The header a start would send now. Position, rate and size are those of this moment.
pub(crate) fn preview(v: &mut Viewing, context: ViewingContext) -> Result<SessionHeader, Refusal> {
    let language = v.link.as_ref().map(|l| l.header.asr.language.clone());
    let made = header(v, context, language.as_deref().unwrap_or(super::LANGUAGE))?;
    if v.link.as_ref().is_none_or(|l| l.opened == Opened::Not) {
        v.preview = Some(made.clone());
    }
    Ok(made)
}
/// The user says that another work begins here, within the same file.
pub(crate) fn content(v: &mut Viewing, work: Work) -> Result<(), Refusal> {
    let context = ViewingContext {
        work,
        ..ViewingContext::default()
    };
    let work = header(v, context, "")?.work;
    let at = v.last.as_ref().map_or(0, |p| p.current_time_ms);
    let running = v.joint.running();
    let link = v.link.as_mut().filter(|_| running);
    link.ok_or(Refusal::NotLinked)?.describe(at, work);
    Ok(())
}
fn stamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_are_plain_and_bounded() {
        assert_eq!(
            clean("a\r\nb\u{7}\u{1b}[31m"),
            Some(("a\nb[31m".into(), false))
        );
        assert_eq!(clean(" \n\u{0} "), None);
        let (text, cut) = clean(&"あ".repeat(COMMENT + 1)).unwrap();
        assert_eq!((text.chars().count(), cut), (COMMENT, true));
    }
}
