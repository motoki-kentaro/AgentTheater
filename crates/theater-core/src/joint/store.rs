//! Events between perception and delivery: how long they stay, and which one goes first.
//! The domain decides what may be public. Nothing here can widen that.
use super::{Candidate, Detail, Settings, driver::Reserved};
use crate::governor::Level;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use theater_domain::{
    BatchId, Delivery, DispatchError, Epoch, EventId, MediaMs, Observed, Receipt, Session, Track,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Regular pictures and ordinary movement.
    Low,
    /// First pictures, cuts and strong changes.
    Normal,
    /// Finished speech.
    High,
}
/// A change this strong counts as important.
const STRONG: f64 = 0.25;
impl Class {
    pub(super) fn of(detail: &Detail) -> Self {
        match detail {
            Detail::Speech(_) => Self::High,
            Detail::Frame { reason, score, .. } => match *reason {
                "interval" => Self::Low,
                "visual_change" if *score < STRONG => Self::Low,
                _ => Self::Normal,
            },
        }
    }
}

/// Why events that were perceived never reached delivery. Not perceived at all, or failed, is
/// the business of `TrackState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    /// The viewer is too far past it.
    Stale,
    /// Room was needed for something else.
    Crowded,
    /// Low priority under load.
    Thinned,
    /// Analysis started over.
    Restarted,
    Seek,
    /// Its track failed.
    Failed,
    Stopped,
    /// The film ended before the safety margin behind it was over.
    Withheld,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dropped {
    pub stale: u64,
    pub crowded: u64,
    pub thinned: u64,
    pub restarted: u64,
    pub seek: u64,
    pub failed: u64,
    pub stopped: u64,
    pub withheld: u64,
    /// How many of all these were speech.
    pub speech: u64,
}
impl Dropped {
    pub(super) fn add(&mut self, why: Loss, class: Class) {
        *match why {
            Loss::Stale => &mut self.stale,
            Loss::Crowded => &mut self.crowded,
            Loss::Thinned => &mut self.thinned,
            Loss::Restarted => &mut self.restarted,
            Loss::Seek => &mut self.seek,
            Loss::Failed => &mut self.failed,
            Loss::Stopped => &mut self.stopped,
            Loss::Withheld => &mut self.withheld,
        } += 1;
        self.speech += u64::from(class == Class::High);
    }
}

/// Answer of the transport to one batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Everything the other side replied after a clean transport exit.
    Reply(String),
    /// It arrived, and no ACK was asked for.
    Accepted,
    /// Provably nothing was sent.
    NotSent,
    /// Anything else. Ends the joint viewing for good.
    Uncertain,
}
/// A batch to send. Its pictures stay in memory until it is finished.
#[derive(Debug, Clone)]
pub struct Batch {
    pub id: BatchId,
    /// First line the reply must have.
    pub header: String,
    /// In the order of the film.
    pub events: Vec<Candidate>,
}
/// What delivery and everybody who watches it needs to know.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backlog {
    pub in_flight: bool,
    /// How long the batch under way has been waiting for its answer.
    pub waiting: Duration,
    /// Events held and not sent, public or not.
    pub pending: usize,
    /// By how much film the viewer is past the oldest of them.
    pub oldest: Duration,
    pub acknowledged: u64,
    pub last: Option<Delivery>,
    /// The fate of a batch is unknown. Nothing is sent any more in this session.
    pub blocked: bool,
}

pub(super) struct Held {
    pub track: Track,
    pub start: MediaMs,
    pub end: MediaMs,
    pub class: Class,
    pub detail: Detail,
    pub bytes: usize,
    pub _reserved: Reserved,
}
impl Held {
    /// Film between the end of this event and the viewer.
    fn age(&self, position: MediaMs) -> u64 {
        position.0.saturating_sub(self.end.0)
    }
}
struct Flight {
    since: Instant,
    epoch: Epoch,
    batch: BatchId,
    items: Vec<Held>,
    /// Words of the viewer. The other side may take its time, or not answer at all.
    comment: bool,
}
#[derive(Default)]
pub(super) struct Store {
    held: HashMap<EventId, Held>,
    bytes: usize,
    flight: Option<Flight>,
    /// Film delivered in earlier epochs, per track.
    seen: [Vec<Observed>; 2],
    /// Film delivered in the latest epoch with a delivery. It becomes part of `seen` with the
    /// first delivery of a later one.
    recent: (Epoch, [Vec<Observed>; 2]),
    /// Start and end of the last event sent per track, whatever became of it.
    sent: (Epoch, [Option<(MediaMs, MediaMs)>; 2]),
    pub dropped: Dropped,
    acknowledged: u64,
    pub last: Option<Delivery>,
    /// Too much is held. Ends well below the point where it began.
    pub pressed: bool,
}
/// Spans of delivered film kept per track. When exceeded, the closest two become one.
const SEEN: usize = 256;
/// A picture stands for this much film around it, half the interval of regular pictures.
const AROUND: u64 = 2500;

impl Store {
    pub fn insert(&mut self, id: EventId, held: Held) {
        self.bytes += held.bytes;
        self.held.insert(id, held);
    }
    pub fn len(&self) -> usize {
        self.held.len()
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn remove(&mut self, id: &EventId) -> Option<Held> {
        let held = self.held.remove(id)?;
        self.bytes -= held.bytes;
        Some(held)
    }
    fn drop_all(&mut self, why: Loss, which: impl Fn(&Held) -> bool) {
        let (dropped, bytes) = (&mut self.dropped, &mut self.bytes);
        self.held.retain(|_, h| {
            let gone = which(h);
            if gone {
                dropped.add(why, h.class);
                *bytes -= h.bytes;
            }
            !gone
        });
    }
    /// The domain has already forgotten these, or will never let them through.
    pub fn clear(&mut self, why: Loss) {
        self.drop_all(why, |_| true);
        self.pressed = false;
    }
    pub fn clear_track(&mut self, track: Track, why: Loss) {
        self.drop_all(why, |h| h.track == track);
    }
    /// A new joint viewing counts from zero. What was delivered, or is under way, stays.
    pub fn reset(&mut self) {
        self.clear(Loss::Stopped);
        self.dropped = Dropped::default();
    }
    fn discard(&mut self, domain: &mut Session, ids: Vec<EventId>, why: Loss) {
        for id in ids {
            let _ = domain.discard(&id);
            if let Some(h) = self.remove(&id) {
                self.dropped.add(why, h.class);
            }
        }
    }
    /// Measured in film, so a pause makes nothing old.
    pub fn expire(&mut self, domain: &mut Session, position: MediaMs, s: &Settings) {
        let limit = |h: &Held| match h.class {
            Class::Low => super::ms(s.fresh_low),
            _ => super::ms(s.fresh),
        };
        let old = self
            .held
            .iter()
            .filter(|(_, h)| h.age(position) > limit(h))
            .map(|(id, _)| id.clone())
            .collect();
        self.discard(domain, old, Loss::Stale);
    }
    /// What is under way still needs its room.
    fn above(&self, s: &Settings, share: (usize, usize)) -> bool {
        let sending = self.flight.iter().flat_map(|f| &f.items);
        let (n, bytes) = sending.fold((0, 0), |(n, b), h| (n + 1, b + h.bytes));
        (self.held.len() + n) * share.1 >= s.events * share.0
            || (self.bytes + bytes) * share.1 >= s.bytes * share.0
    }
    /// Keeps a quarter free, so that analysis never has to wait for delivery. Gives up what
    /// the viewer has passed before what is still ahead, low priority before high, old
    /// before new. Speech loses its privilege with age.
    pub fn relieve(&mut self, domain: &mut Session, position: MediaMs, s: &Settings) {
        while self.above(s, (3, 4)) {
            self.pressed = true;
            let rank = |h: &Held| {
                let tier = match h.class {
                    Class::High if h.age(position) > super::ms(s.fresh_low) => Class::Normal,
                    c => c,
                };
                (h.end > position, tier, h.start)
            };
            let first = self.held.iter().min_by_key(|(_, h)| rank(h));
            let Some(id) = first.map(|(id, _)| id.clone()) else {
                break;
            };
            self.discard(domain, vec![id], Loss::Crowded);
        }
        if !self.above(s, (1, 2)) {
            self.pressed = false;
        }
    }

    /// Ends with the film: what the gate still holds back can never become public.
    pub fn withhold(&mut self, domain: &mut Session) {
        let closed = |id: &&EventId| domain.eligible(id).is_none();
        let rest = self.held.keys().filter(closed).cloned().collect();
        self.discard(domain, rest, Loss::Withheld);
    }
    /// Whether this track was already sent up to here in this epoch.
    pub fn repeats(&self, epoch: Epoch, track: Track, start: MediaMs) -> bool {
        let last = self.sent.1[usize::from(track == Track::Audio)];
        self.sent.0 == epoch && last.is_some_and(|(s, e)| start <= s || start < e)
    }
    /// Only a seek begins an epoch. Events of the present one are never seen again, even if
    /// analysis started over in between.
    fn again(&self, epoch: Epoch, h: &Held) -> bool {
        let track = usize::from(h.track == Track::Audio);
        let earlier = (self.recent.0 != epoch).then_some(&self.recent.1[track]);
        self.seen[track]
            .iter()
            .chain(earlier.into_iter().flatten())
            .any(|r| r.start <= h.end && h.start <= r.end)
    }
    fn remember(&mut self, epoch: Epoch, h: &Held) {
        if self.recent.0 != epoch {
            for (seen, spans) in self.seen.iter_mut().zip(&mut self.recent.1) {
                spans.drain(..).for_each(|r| include(seen, r));
            }
            self.recent.0 = epoch;
        }
        let around = if h.track == Track::Video { AROUND } else { 0 };
        let new = Observed {
            start: MediaMs(h.start.0.saturating_sub(around)),
            end: MediaMs(h.end.0 + around),
        };
        include(
            &mut self.recent.1[usize::from(h.track == Track::Audio)],
            new,
        );
    }
    /// Everything the gate lets through now, in the order of the film.
    pub fn candidates(&self, domain: &Session) -> Vec<Candidate> {
        let mut out: Vec<_> = self
            .held
            .iter()
            .filter_map(|(id, h)| {
                Some(Candidate {
                    event: domain.eligible(id)?.clone(),
                    detail: h.detail.clone(),
                    class: h.class,
                    again: self.again(domain.playback().scope().epoch, h),
                })
            })
            .collect();
        out.sort_by_key(|c| (c.event.dependency.start, c.event.dependency.end));
        out
    }
    /// What the next batch would hold. Nothing is taken yet.
    pub fn propose(&self, domain: &Session, position: MediaMs, s: &Settings) -> Vec<Candidate> {
        choose(self.candidates(domain), position, s)
    }
    /// Takes these events out of the store, if the domain still lets every one of them
    /// through. They keep their room until the batch is finished.
    pub fn commit(
        &mut self,
        domain: &mut Session,
        batch: &BatchId,
        ids: Vec<EventId>,
        notices: u64,
        now: Instant,
    ) -> Result<Receipt, DispatchError> {
        let scope = domain.playback().scope().clone();
        let receipt = domain.begin_with(&scope, batch.clone(), ids.clone(), notices)?;
        let items: Vec<_> = ids.iter().filter_map(|id| self.remove(id)).collect();
        if self.sent.0 != scope.epoch {
            self.sent = (scope.epoch, [None; 2]);
        }
        for h in &items {
            let last = &mut self.sent.1[usize::from(h.track == Track::Audio)];
            *last = (*last).max(Some((h.start, h.end)));
        }
        self.flight = Some(Flight {
            since: now,
            epoch: scope.epoch,
            batch: batch.clone(),
            items,
            comment: false,
        });
        Ok(receipt)
    }
    /// The same flight, for words of the viewer. Nothing that was perceived is touched.
    pub fn commit_comment(
        &mut self,
        domain: &mut Session,
        batch: &BatchId,
        now: Instant,
    ) -> Result<Receipt, DispatchError> {
        let scope = domain.playback().scope().clone();
        let receipt = domain.begin_comment(&scope, batch.clone())?;
        self.flight = Some(Flight {
            since: now,
            epoch: scope.epoch,
            batch: batch.clone(),
            items: vec![],
            comment: true,
        });
        Ok(receipt)
    }
    /// End of what was sent in this epoch, whatever became of it.
    pub fn sent_until(&self, epoch: Epoch) -> Option<MediaMs> {
        let ends = self.sent.1.iter().flatten().map(|(_, end)| *end);
        ends.max().filter(|_| self.sent.0 == epoch)
    }
    /// Whether speech is held that begins before `end`.
    pub fn speech_before(&self, end: MediaMs) -> bool {
        let speech = |h: &Held| h.track == Track::Audio && h.start <= end;
        self.held.values().any(speech)
    }
    /// Takes the next batch out of the store.
    pub fn dispatch(
        &mut self,
        domain: &mut Session,
        position: MediaMs,
        s: &Settings,
        now: Instant,
    ) -> Option<Batch> {
        let events = self.propose(domain, position, s);
        if events.is_empty() {
            return None;
        }
        let ids: Vec<_> = events.iter().map(|c| c.event.id.clone()).collect();
        let batch = domain.issue()?;
        let receipt = self.commit(domain, &batch, ids, 0, now).ok()?;
        Some(Batch {
            id: batch,
            header: receipt.header(),
            events,
        })
    }
    pub fn in_flight(&self) -> bool {
        self.flight.is_some()
    }
    /// Valid across seeks, restarts and stops.
    pub fn finish(
        &mut self,
        domain: &mut Session,
        batch: &BatchId,
        answer: &Answer,
    ) -> Option<Delivery> {
        let state = domain
            .finish(
                batch,
                match answer {
                    Answer::Reply(text) => theater_domain::Outcome::Reply(text),
                    Answer::Accepted => theater_domain::Outcome::Accepted,
                    Answer::NotSent => theater_domain::Outcome::NotSent,
                    Answer::Uncertain => theater_domain::Outcome::Uncertain,
                },
            )
            .ok()?;
        if let Some(f) = self.flight.take_if(|f| f.batch == *batch)
            && state == Delivery::Acknowledged
        {
            self.acknowledged += f.items.len() as u64;
            for h in &f.items {
                self.remember(f.epoch, h);
            }
        }
        // Says nothing about the batches, which `last` is about.
        if state != Delivery::Accepted {
            self.last = Some(state);
        }
        Some(state)
    }
    pub fn waiting(&self, now: Instant) -> Duration {
        self.flight
            .as_ref()
            .map_or(Duration::ZERO, |f| now.duration_since(f.since))
    }
    /// The part of `waiting` that tells something about the load. Silence after words of the
    /// viewer is nothing unusual.
    pub fn strain(&self, now: Instant) -> Duration {
        let comment = self.flight.as_ref().is_some_and(|f| f.comment);
        if comment {
            Duration::ZERO
        } else {
            self.waiting(now)
        }
    }
    pub fn backlog(&self, domain: &Session, position: MediaMs, now: Instant) -> Backlog {
        let oldest = self.held.values().map(|h| h.age(position)).max();
        Backlog {
            in_flight: self.in_flight(),
            waiting: self.waiting(now),
            pending: self.held.len(),
            oldest: Duration::from_millis(oldest.unwrap_or(0)),
            acknowledged: self.acknowledged,
            last: self.last,
            blocked: domain.blocked(),
        }
    }
}

fn include(spans: &mut Vec<Observed>, mut new: Observed) {
    spans.retain(|r| {
        let apart = r.end < new.start || new.end < r.start;
        if !apart {
            new.start = new.start.min(r.start);
            new.end = new.end.max(r.end);
        }
        apart
    });
    let at = spans.partition_point(|r| r.start < new.start);
    spans.insert(at, new);
    if spans.len() > SEEN {
        let gap = |i: &usize| spans[i + 1].start.0 - spans[*i].end.0;
        if let Some(i) = (0..spans.len() - 1).min_by_key(gap) {
            spans[i].end = spans.remove(i + 1).end;
        }
    }
}

/// Whether a picture may be left out. A flickering film cuts many times a second, which
/// nobody can use later.
pub(super) fn spare(
    last: Option<MediaMs>,
    start: MediaMs,
    class: Class,
    (level, pressed): (Level, bool),
    s: &Settings,
) -> bool {
    let space = match class {
        Class::Low if level >= Level::Degraded => super::ms(s.thin),
        _ if pressed => 1000,
        _ => 0,
    };
    last.is_some_and(|t| start.0 < t.0 + space)
}

/// Newest first within a priority, because the current scene matters most, and old speech
/// ranks with pictures. The newest picture always comes along, so speech alone cannot hide
/// the scene.
fn choose(mut all: Vec<Candidate>, position: MediaMs, s: &Settings) -> Vec<Candidate> {
    let age = |c: &Candidate| position.0.saturating_sub(c.event.dependency.end.0);
    let frame = |c: &Candidate| c.event.track() == Track::Video;
    let tier = |c: &Candidate| match c.class {
        Class::High if age(c) > super::ms(s.fresh_low) / 2 => Class::Normal,
        class => class,
    };
    let newest = all
        .iter()
        .filter(|c| frame(c))
        .max_by_key(|c| c.event.dependency.start)
        .map(|c| c.event.id.clone());
    all.sort_by_key(|c| {
        let first = Some(&c.event.id) != newest.as_ref();
        (first, std::cmp::Reverse(tier(c)), age(c))
    });
    let (mut frames, mut total, mut bytes) = (0, 0, 0);
    all.retain(|c| {
        // A quarter of all the room holds the largest picture.
        let size = c.detail.bytes();
        let fits = total < s.batch
            && (!frame(c) || frames < s.batch_frames)
            && bytes + size <= s.bytes / 4;
        total += usize::from(fits);
        bytes += if fits { size } else { 0 };
        frames += usize::from(fits && frame(c));
        fits
    });
    all.sort_by_key(|c| (c.event.dependency.start, c.event.dependency.end));
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audio, joint::driver::Reserved};
    use std::sync::Arc;
    use theater_domain::*;

    fn settings() -> Settings {
        let mut s = Settings::new(audio::Settings::new("x".into(), vec![]));
        s.events = 16;
        s
    }
    struct Bench {
        store: Store,
        domain: Session,
        s: Settings,
        n: u64,
    }
    impl Bench {
        fn new() -> Self {
            let mut domain = Session::new(Scope {
                media: MediaId::new("m").unwrap(),
                session: SessionId::new("s").unwrap(),
                epoch: Epoch(0),
                generation: Generation(0),
            });
            let scope = domain.playback().scope().clone();
            for t in [Track::Video, Track::Audio] {
                let all = Progress::Through(MediaMs(u64::MAX));
                domain.report(&scope, t, all).unwrap();
            }
            Self {
                store: Store::default(),
                domain,
                s: settings(),
                n: 0,
            }
        }
        fn watch(&mut self, end: u64) {
            let scope = self.domain.playback().scope().clone();
            let span = Observed {
                start: MediaMs(0),
                end: MediaMs(end),
            };
            self.domain.observe(&scope, span).unwrap();
        }
        fn put(&mut self, kind: &'static str, second: u64) -> EventId {
            self.n += 1;
            let id = EventId::new(format!("e0-{}", self.n)).unwrap();
            let at = MediaMs(second * 1000);
            let detail = match kind {
                "speech" => Detail::Speech(Arc::new(theater_ipc::Utterance {
                    from: 0,
                    start: 0,
                    end: 0,
                    ready: 0,
                    provisional: false,
                    text: "x".into(),
                    tokens: vec![],
                    token_ms: vec![],
                })),
                reason => Detail::Frame {
                    reason,
                    score: 0.1,
                    jpeg: Arc::new(vec![0; 1000]),
                },
            };
            let speech = kind == "speech";
            let content = if speech {
                Content::Speech {
                    text: "x".into(),
                    provisional: false,
                }
            } else {
                Content::Frame { pts: self.n as i64 }
            };
            let event = Event {
                id: id.clone(),
                scope: self.domain.playback().scope().clone(),
                complete: true,
                content,
                dependency: Dependency {
                    from: MediaMs(0),
                    start: at,
                    end: at,
                    required_until: at,
                },
            };
            let held = Held {
                track: event.track(),
                start: at,
                end: at,
                class: Class::of(&detail),
                detail,
                bytes: 1000,
                _reserved: Reserved::free(),
            };
            self.domain.register(event).unwrap();
            self.store.insert(id.clone(), held);
            id
        }
        fn has(&self, id: &EventId) -> bool {
            assert_eq!(
                self.store.held.contains_key(id),
                self.domain.state(id) == Some(Delivery::Pending)
            );
            self.store.held.contains_key(id)
        }
    }

    #[test]
    fn age_is_measured_in_film_and_differs_by_class() {
        let mut b = Bench::new();
        let (low, cut, word) = (b.put("interval", 10), b.put("cut", 10), b.put("speech", 10));
        let at = |b: &mut Bench, second: u64| {
            b.store.expire(&mut b.domain, MediaMs(second * 1000), &b.s);
        };
        // However often it is asked, only film counts.
        for _ in 0..100 {
            at(&mut b, 40);
        }
        assert!(b.has(&low) && b.has(&cut) && b.has(&word));
        at(&mut b, 41);
        assert!(!b.has(&low) && b.has(&cut) && b.has(&word));
        at(&mut b, 71);
        assert!(!b.has(&cut) && !b.has(&word));
        let d = b.store.dropped;
        assert_eq!((d.stale, d.speech), (3, 1));
        assert_eq!(b.store.bytes(), 0);
        assert_eq!(b.domain.state(&word), Some(Delivery::Discarded));
    }
    #[test]
    fn room_is_made_from_the_least_important() {
        let mut b = Bench::new();
        let position = MediaMs(50_000);
        let ahead = b.put("interval", 55);
        let old_word = b.put("speech", 5);
        let word = b.put("speech", 45);
        let cut = b.put("cut", 30);
        let low: Vec<_> = (31..39).map(|n| b.put("interval", n)).collect();
        assert_eq!(b.store.len(), 12);
        b.store.relieve(&mut b.domain, position, &b.s);
        assert!(b.store.pressed);
        assert!(!b.has(&low[0]) && low[1..].iter().all(|id| b.has(id)));
        // Every newcomer now costs one. Speech goes last, except when it is old.
        let mut gone = vec![];
        for n in 0..10 {
            b.put("speech", 46 + n % 4);
            b.store.relieve(&mut b.domain, position, &b.s);
            for id in low[1..].iter().chain([&old_word, &cut, &word, &ahead]) {
                if !b.has(id) && !gone.contains(id) {
                    gone.push(id.clone());
                }
            }
        }
        assert_eq!(gone[..7], low[1..]);
        assert_eq!(gone[7..], [old_word, cut, word]);
        assert!(b.has(&ahead));
        assert_eq!(b.store.len(), 11);
        // Pressure ends only below half.
        let all: Vec<_> = b.store.held.keys().cloned().collect();
        for (i, id) in all.iter().enumerate() {
            b.store.remove(id);
            b.store.relieve(&mut b.domain, position, &b.s);
            assert_eq!(b.store.pressed, 11 - i > 8, "{i}");
        }
    }
    #[test]
    fn a_batch_under_way_needs_room_too() {
        let mut b = Bench::new();
        b.s.batch = 6;
        b.s.batch_frames = 6;
        b.watch(60_000);
        for n in 0..8 {
            b.put("cut", 40 + n);
        }
        let (s, position) = (b.s.clone(), MediaMs(60_000));
        let now = Instant::now();
        let sent = b.store.dispatch(&mut b.domain, position, &s, now).unwrap();
        assert_eq!(sent.events.len(), 6);
        for n in 0..20 {
            b.put("cut", 50 + n % 5);
            b.store.relieve(&mut b.domain, position, &s);
            assert!(b.store.len() + 6 < 12);
        }
        let first = &sent.events[0].event.id;
        assert_eq!(b.domain.state(first), Some(Delivery::Sending));
        // Large pictures make small batches.
        let end = b.store.finish(&mut b.domain, &sent.id, &Answer::NotSent);
        end.unwrap();
        b.s.bytes = 8000;
        let s = b.s.clone();
        let sent = b.store.dispatch(&mut b.domain, position, &s, now).unwrap();
        assert_eq!(sent.events.len(), 2);
    }
    #[test]
    fn pictures_are_thinned_by_priority() {
        let s = settings();
        let kept = |class, level, pressed| {
            let mut last = None;
            let times = (0..60_u64).map(|n| MediaMs(n * 500));
            times
                .filter(|start| {
                    let keep = !spare(last, *start, class, (level, pressed), &s);
                    if keep {
                        last = Some(*start);
                    }
                    keep
                })
                .count()
        };
        assert_eq!(kept(Class::Low, Level::Throttled, false), 60);
        assert_eq!(kept(Class::Low, Level::Degraded, false), 3);
        assert_eq!(kept(Class::Normal, Level::Degraded, false), 60);
        assert_eq!(kept(Class::Normal, Level::Normal, true), 30);
    }
    #[test]
    fn bytes_count_like_events() {
        let mut b = Bench::new();
        b.s.bytes = 4000;
        for n in 0..50 {
            b.put("cut", n);
            b.store.relieve(&mut b.domain, MediaMs(50_000), &b.s);
            assert!(b.store.bytes() < 3000);
        }
        assert_eq!(b.store.dropped.crowded, 48);
    }
    #[test]
    fn a_dropped_picture_is_freed() {
        let mut b = Bench::new();
        let id = b.put("cut", 1);
        let Detail::Frame { jpeg, .. } = &b.store.held[&id].detail else {
            panic!()
        };
        let weak = Arc::downgrade(jpeg);
        // Under way it is needed, whatever happens to the store.
        b.watch(2000);
        let s = b.s.clone();
        let batch = b
            .store
            .dispatch(&mut b.domain, MediaMs(2000), &s, Instant::now())
            .unwrap();
        drop(batch.events);
        b.store.clear(Loss::Seek);
        assert!(weak.upgrade().is_some());
        b.store
            .finish(&mut b.domain, &batch.id, &Answer::NotSent)
            .unwrap();
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn silence_after_a_comment_is_no_strain() {
        let mut b = Bench::new();
        let id = b.put("cut", 1);
        b.watch(2000);
        let (now, s) = (Instant::now(), b.s.clone());
        let later = now + Duration::from_secs(30);
        let batch = b.domain.issue().unwrap();
        b.store.commit_comment(&mut b.domain, &batch, now).unwrap();
        assert_eq!(b.store.waiting(later), Duration::from_secs(30));
        assert_eq!(b.store.strain(later), Duration::ZERO);
        // One flight for both kinds, and the event is untouched.
        let next = b.store.dispatch(&mut b.domain, MediaMs(2000), &s, now);
        assert!(next.is_none() && b.domain.state(&id) == Some(Delivery::Pending));
        let done = b.store.finish(&mut b.domain, &batch, &Answer::Accepted);
        assert_eq!((done, b.store.last), (Some(Delivery::Accepted), None));
        let batch = b
            .store
            .dispatch(&mut b.domain, MediaMs(2000), &s, now)
            .unwrap();
        assert_eq!(b.store.strain(later), Duration::from_secs(30));
        // Its arrival alone is not enough for a batch.
        let done = b.store.finish(&mut b.domain, &batch.id, &Answer::Accepted);
        assert_eq!(done, Some(Delivery::Unknown));
        assert!(b.domain.blocked());
    }
    #[test]
    fn a_batch_holds_the_current_scene() {
        let mut b = Bench::new();
        b.s.events = 128;
        b.s.batch = 6;
        b.s.batch_frames = 3;
        b.watch(60_000);
        // More speech than fits, some of it old.
        let words: Vec<_> = (0..20).map(|n| b.put("speech", 3 * n)).collect();
        let cuts: Vec<_> = (0..5).map(|n| b.put("cut", 10 * n)).collect();
        let last = b.put("interval", 59);
        let (now, position, s) = (Instant::now(), MediaMs(60_000), b.s.clone());
        let batch = b.store.dispatch(&mut b.domain, position, &s, now).unwrap();
        let ids: Vec<_> = batch.events.iter().map(|c| c.event.id.clone()).collect();
        assert_eq!(ids.len(), 6);
        // The newest picture and the speech of the last 15 s, in the order of the film.
        assert_eq!(ids[..5], words[15..]);
        assert_eq!(ids[5], last);
        assert!(b.store.dispatch(&mut b.domain, position, &s, now).is_none());
        // Under way it neither ages nor makes room.
        b.store.expire(&mut b.domain, MediaMs(10_000_000), &s);
        assert_eq!(b.store.len(), 0);
        assert_eq!(b.domain.state(&last), Some(Delivery::Sending));
        let later = now + Duration::from_secs(9);
        let state = b.store.backlog(&b.domain, position, later);
        assert!(state.in_flight && state.waiting == Duration::from_secs(9));
        let reply = Answer::Reply(batch.header.clone());
        let done = b.store.finish(&mut b.domain, &batch.id, &reply);
        assert_eq!(done, Some(Delivery::Acknowledged));
        assert_eq!(b.domain.state(&cuts[0]), Some(Delivery::Discarded));
        // The same film once more, after a seek for example.
        // Without a seek it is no other viewing, however close it is.
        let mut check = |kind, second| {
            let id = b.put(kind, second);
            let held = b.store.remove(&id).unwrap();
            [0, 1].map(|epoch| b.store.again(Epoch(epoch), &held))
        };
        assert_eq!(check("speech", 57), [false, true]);
        assert_eq!(check("speech", 9), [false, false]);
        assert_eq!(check("cut", 57), [false, true]);
        assert_eq!(check("cut", 50), [false, false]);
        // Starting over within the epoch cannot repeat what was sent.
        let (v, a) = (Track::Video, Track::Audio);
        for (epoch, track, start, repeats) in [
            (0, v, 59_000, true),
            (0, v, 59_001, false),
            (0, a, 57_000, true),
            (0, a, 57_001, false),
            (1, v, 59_000, false),
            (1, a, 3000, false),
        ] {
            let found = b.store.repeats(Epoch(epoch), track, MediaMs(start));
            assert_eq!(found, repeats, "{epoch} {track:?} {start}");
        }
    }
    #[test]
    fn delivered_film_is_remembered_in_little_space() {
        let mut b = Bench::new();
        for n in 0..5000 {
            let id = b.put("speech", n * 2);
            let h = b.store.remove(&id).unwrap();
            // Two viewings of the film take no more room than one.
            b.store.remember(Epoch(n / 2500), &h);
        }
        assert_eq!(b.store.recent.1[1].len(), SEEN);
        assert_eq!(b.store.seen[1].len(), SEEN);
        for n in 0..5000 {
            let id = b.put("speech", n * 2);
            let h = b.store.remove(&id).unwrap();
            assert!(b.store.again(Epoch(2), &h));
        }
    }
}
