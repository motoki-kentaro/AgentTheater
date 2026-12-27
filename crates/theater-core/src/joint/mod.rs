//! Joint viewing: analysis that follows one viewer. Results go no further than `Theater`.
//!
//! `Joint` is plain state inside the single owner task. It never waits: decoders and models
//! live in the tasks of `driver`, which receive the latest job and send signals back.
mod driver;
mod store;
mod theater;
pub(crate) use driver::{Body, Drivers, Job, Signal, intact};
pub use store::{Answer, Backlog, Batch, Class, Dropped, Loss};
pub use theater::Theater;

use crate::{
    audio,
    delivery::message::{Health, Omitted},
    governor::{self, Cause, Change, Level, Sample, Workload},
    viewing::Packet,
};
use driver::Reserved;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use store::{Held, Store};
use theater_domain::{
    Event, EventId, Generation, MediaMs, Observed, Progress, Scope, Session, Track,
};
use theater_media::{
    Pin, Timeline,
    visual::{Backend, DEVICE},
};
use tokio::sync::watch;

#[derive(Clone, Debug)]
pub struct Settings {
    /// Analysis may run this far ahead of the viewer.
    pub target: Duration,
    /// Once the remaining lead has fallen to this, it is raised to `target` again.
    pub resume: Duration,
    /// The same two under `Throttled` and under `Degraded`.
    pub throttled: (Duration, Duration),
    pub degraded: (Duration, Duration),
    /// A result from beyond this lead is a defect and ends the joint viewing.
    pub max: Duration,
    pub backend: Backend,
    /// The device of the GPU decoder.
    pub device: PathBuf,
    /// Try the CPU once when the GPU decoder fails before its first frame.
    pub cpu_fallback: bool,
    pub audio: audio::Settings,
    /// Worker starts allowed per period.
    pub worker_starts: (usize, Duration),
    /// Loaded models are dropped after this long without an analysis.
    pub idle: Duration,
    pub stall: Duration,
    /// Events and image bytes held for delivery. When full, analysis waits.
    pub events: usize,
    pub bytes: usize,
    /// Undelivered events are given up once the viewer is this much film past them.
    pub fresh_low: Duration,
    pub fresh: Duration,
    /// Under `Degraded` a picture of low priority is kept only this long after another one.
    pub thin: Duration,
    /// Events per batch, and pictures among them. A contact sheet takes eight.
    pub batch: usize,
    pub batch_frames: usize,
    /// What counts as watched becomes public only after playing this much longer, because the
    /// clock of the player runs ahead of the picture. Real time, whatever the rate.
    pub hold: Duration,
    /// Restarts after lost telemetry allowed per period.
    pub restarts: (usize, Duration),
    /// Analysis starts over at the viewer when it is this far behind.
    pub behind: Duration,
    /// Such restarts, and those after a lost decoder, allowed per period.
    pub catch_ups: (usize, Duration),
    /// A GPU decoder that failed is tried again after this.
    pub gpu_retry: Duration,
    pub governor: governor::Settings,
    /// Ends the joint viewing after this long without telemetry.
    pub abandon: Duration,
    /// Interval of the media identity check.
    pub check: Duration,
    /// Identities of attempted events that may be kept. The domain compresses them long
    /// before, so reaching this is a defect.
    pub history: usize,
}
impl Settings {
    pub fn new(audio: audio::Settings) -> Self {
        let s = Duration::from_secs;
        Self {
            target: s(15),
            resume: s(10),
            throttled: (s(5), s(3)),
            degraded: (s(3), s(2)),
            max: s(30),
            backend: Backend::Vaapi,
            device: DEVICE.into(),
            cpu_fallback: true,
            audio,
            worker_starts: (3, s(600)),
            idle: s(300),
            stall: s(10),
            events: 128,
            bytes: 64 << 20,
            fresh_low: s(30),
            fresh: s(60),
            thin: s(10),
            batch: 16,
            batch_frames: 8,
            hold: Duration::from_millis(500),
            restarts: (10, s(60)),
            behind: s(10),
            catch_ups: (5, s(300)),
            gpu_retry: s(300),
            governor: governor::Settings::new(governor::Probe::host(&[], DEVICE.as_ref())),
            abandon: s(60),
            check: s(1),
            history: 16_384,
        }
    }
    pub fn check(&self) -> Result<(), Refusal> {
        let lead = |(target, resume): (Duration, Duration)| resume < target;
        let valid = self.resume < self.target
            && lead(self.throttled)
            && lead(self.degraded)
            && self.degraded.0 <= self.throttled.0
            && self.throttled.0 <= self.target
            && self.fresh_low <= self.fresh
            && !self.behind.is_zero()
            && (1..=8).contains(&self.batch_frames)
            && self.batch >= self.batch_frames
            && self.hold <= Duration::from_secs(10)
            && self.governor.check()
            && self.target <= self.max
            && self.max <= Duration::from_secs(3600)
            && !self.stall.is_zero()
            && !self.check.is_zero()
            && self.events >= 2 * self.batch
            // A quarter always stays free, and has to hold the largest picture.
            && self.bytes >= 4 * theater_media::visual::MAX_BYTES
            && self.bytes <= u32::MAX as usize;
        valid.then_some(()).ok_or(Refusal::Settings)
    }
}
fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("invalid settings")]
    Settings,
    #[error("no such viewing")]
    Unknown,
    #[error("joint viewing is not available")]
    Unavailable,
    #[error("a joint viewing is already running")]
    Busy,
    #[error("the viewer is not playing or paused")]
    NotReady,
    #[error("media missing or changed")]
    Media,
    #[error("the clock of this file is not supported")]
    Timeline,
    #[error("no such audio track")]
    Track,
    #[error("event is not a candidate")]
    NotCandidate,
    #[error("the host cannot bear a joint viewing now")]
    Overloaded,
    /// Only a new viewing session leaves this state.
    #[error("the fate of an earlier delivery is unknown")]
    Blocked,
    #[error("the previous batch is still under way")]
    InFlight,
    #[error("no such batch")]
    NoBatch,
    /// The name of the field.
    #[error("invalid {0}")]
    Context(&'static str),
    #[error("the target is not a lower case UUID with hyphens")]
    Target,
    #[error("sending to this target was not approved")]
    Approval,
    #[error("the target of a session cannot be changed")]
    TargetFixed,
    #[error("no adapter for real deliveries is configured")]
    NoAdapter,
    /// No session leaves this state. Only an explicit release does.
    #[error("the fate of an earlier delivery to this target is unknown")]
    Quarantined,
    #[error("a delivery to this target is under way, or its program may still run")]
    TargetBusy,
    #[error("this target is not quarantined because of that delivery")]
    NotQuarantined,
    #[error("the delivery journal cannot be used")]
    Journal,
    #[error("the viewer has moved on")]
    Epoch,
    #[error("nothing is delivered in this session")]
    NotLinked,
    #[error("there is nothing in this comment")]
    CommentEmpty,
    #[error("the comment is too long")]
    CommentLong,
    #[error("this session sends to another target")]
    TargetMismatch,
    #[error("the identifier of this request was used for other words")]
    RequestConflict,
    #[error("too many comments are waiting")]
    QueueFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Requested,
    /// The file is no longer the one that was opened.
    MediaChanged,
    /// No perception is left.
    AnalysisFailed,
    /// Telemetry is lost too often to follow the viewer.
    Unstable,
    Abandoned,
    HistoryFull,
    /// The host, or the pace of the analysis, does not allow it any more.
    Overload(Cause),
    DeliveryUnknown,
    /// Provably nothing was sent, and the next attempt would fare no better.
    DeliveryFailed(&'static str),
    /// Another viewing took over after the viewer had left this one.
    Replaced,
    /// An internal rule was broken.
    Defect(&'static str),
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Off,
    Active,
    /// The viewer is seeking. Nothing is public, and analysis starts over by itself where the
    /// seek ends.
    Interrupted,
    /// The viewer reached the end and every track is finished.
    Completed,
    Stopped(Reason),
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TrackState {
    #[default]
    Idle,
    /// The file has no such stream.
    Absent,
    Starting,
    /// Everything before `examined` is analysed. Silence counts, a missing stream does not.
    Running {
        settled: Option<MediaMs>,
        examined: Option<MediaMs>,
    },
    /// Normal end of the stream. There is nothing after it.
    Ended,
    Failed(String),
}
impl TrackState {
    fn finished(&self) -> bool {
        matches!(self, Self::Absent | Self::Ended | Self::Failed(_))
    }
}

/// What a candidate consists of besides its domain event.
#[derive(Clone)]
pub enum Detail {
    Frame {
        reason: &'static str,
        score: f64,
        jpeg: Arc<Vec<u8>>,
    },
    Speech(Arc<theater_ipc::Utterance>),
}
impl Detail {
    pub(crate) fn bytes(&self) -> usize {
        match self {
            Self::Frame { jpeg, .. } => jpeg.len(),
            Self::Speech(u) => {
                let tokens: usize = u.tokens.iter().map(|t| t.len() + 32).sum();
                u.text.len() + tokens
            }
        }
    }
}
/// Pictures do not belong in logs.
impl std::fmt::Debug for Detail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frame { reason, jpeg, .. } => write!(f, "Frame({reason}, {} bytes)", jpeg.len()),
            Self::Speech(u) => write!(f, "Speech({} tokens)", u.tokens.len()),
        }
    }
}
#[derive(Debug, Clone)]
pub struct Candidate {
    pub event: Event,
    pub detail: Detail,
    pub class: Class,
    /// The viewer went back by a seek, and this part of the film was delivered before that.
    /// Never set because analysis started over, whatever the reason.
    pub again: bool,
}

/// Counts of things that must be visible but change nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub registered: u64,
    pub taken: u64,
    /// Late results of an earlier scope.
    pub stale: u64,
    pub duplicate: u64,
    pub provisional: u64,
    /// After lost telemetry.
    pub restarts: u64,
    /// Because analysis fell behind or lost its decoder.
    pub catch_ups: u64,
}
/// Why analysis started over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    Telemetry,
    Seek,
    Behind,
    Decoder,
}
#[derive(Debug, Clone, PartialEq)]
pub enum Note {
    Started,
    Level(Change),
    /// Milliseconds the analysis may be ahead.
    Lead(u64),
    /// Too many events held, or no longer, with everything dropped so far.
    Pressure(bool, Dropped),
    Again(Again),
    /// The decoder chosen for the current scope.
    Backend(Backend),
    Failed(Track, String),
    /// The result differs from that of the batch before.
    Delivery(theater_domain::Delivery),
    Stopped(Reason),
}
/// Kept in memory only, without anything said or shown in the film.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Since the joint viewing was started.
    pub at: Duration,
    pub note: Note,
}
/// Latest entries kept.
pub const NOTES: usize = 256;

#[derive(Debug, Clone)]
pub struct Status {
    pub state: State,
    pub scope: Scope,
    /// Telemetry state, separate from the joint viewing.
    pub playback: String,
    pub position: MediaMs,
    pub limit: MediaMs,
    pub watched: Vec<Observed>,
    pub video: TrackState,
    pub audio: TrackState,
    pub backend: Option<Backend>,
    pub held: usize,
    pub held_bytes: usize,
    pub candidates: usize,
    /// No room for another event, so analysis is waiting.
    pub suppressed: bool,
    pub counts: Counts,
    pub level: Level,
    pub cause: Option<Cause>,
    pub sample: Option<Sample>,
    pub services: Vec<governor::Service>,
    /// Look-ahead granted at this level.
    pub lead: Duration,
    /// Seconds of playback by which analysis is behind the viewer.
    pub behind: f64,
    pub released: Option<MediaMs>,
    pub pressed: bool,
    pub dropped: Dropped,
    pub backlog: Backlog,
    /// Identities of attempted events kept, and compressed.
    pub history: (usize, u64),
}

struct Active {
    settings: Settings,
    drivers: Drivers,
    timeline: Timeline,
    pin: Arc<Pin>,
    track: Option<usize>,
    /// End of the uninterrupted span watched since the analysis started.
    front: MediaMs,
    position: MediaMs,
    ended: bool,
    /// The viewer moved on without proof. Nothing runs until watching is proven again.
    lost: bool,
    limit: watch::Sender<MediaMs>,
    restarts: VecDeque<Instant>,
    catch_ups: VecDeque<Instant>,
    /// Where the analysis of this scope began.
    begun: MediaMs,
    rate: f64,
    first: bool,
    /// Latest picture kept, for thinning.
    picture: Option<MediaMs>,
}
impl Active {
    fn lead(&self, level: Level) -> (Duration, Duration) {
        let s = &self.settings;
        match level {
            Level::Normal => (s.target, s.resume),
            Level::Throttled => s.throttled,
            Level::Degraded | Level::SafeStop => s.degraded,
        }
    }
}
#[derive(Default)]
pub(crate) struct Joint {
    pub state: State,
    video: TrackState,
    audio: TrackState,
    backend: Option<Backend>,
    /// End of the latest event per track, in this scope.
    last: [Option<MediaMs>; 2],
    store: Store,
    counts: Counts,
    level: Level,
    cause: Option<Cause>,
    since: Option<Instant>,
    notes: VecDeque<Entry>,
    active: Option<Active>,
}

pub(crate) struct Start {
    pub settings: Settings,
    pub drivers: Drivers,
    pub timeline: Timeline,
    pub pin: Arc<Pin>,
    pub track: usize,
    pub level: Level,
}

impl Joint {
    fn note(&mut self, note: Note) {
        let Some(since) = self.since else {
            return;
        };
        if self.notes.len() >= NOTES {
            self.notes.pop_front();
        }
        self.notes.push_back(Entry {
            at: since.elapsed(),
            note,
        });
    }
    pub fn notes(&self) -> Vec<Entry> {
        self.notes.iter().cloned().collect()
    }
    pub fn running(&self) -> bool {
        matches!(self.state, State::Active | State::Interrupted)
    }
    pub fn start(
        &mut self,
        domain: &mut Session,
        (first, last): (MediaMs, &Packet),
        start: Start,
        now: Instant,
    ) -> Result<(), Refusal> {
        let Start {
            settings,
            drivers,
            timeline,
            pin,
            track,
            level,
        } = start;
        if domain.blocked() {
            return Err(Refusal::Blocked);
        }
        let track = match (timeline.audio.len(), track) {
            (0, 0) => None,
            (n, t) if t < n => Some(t),
            _ => return Err(Refusal::Track),
        };
        if !same_clock(&timeline, first) {
            return Err(Refusal::Timeline);
        }
        let position = MediaMs(last.current_time_ms);
        self.store.reset();
        self.counts = Counts::default();
        self.level = level;
        self.since = Some(now);
        self.notes.clear();
        self.note(Note::Started);
        self.active = Some(Active {
            settings,
            drivers,
            timeline,
            pin,
            track,
            front: position,
            position,
            ended: false,
            lost: false,
            limit: watch::Sender::new(position),
            restarts: VecDeque::new(),
            catch_ups: VecDeque::new(),
            begun: position,
            rate: 1.,
            first: true,
            picture: None,
        });
        self.state = State::Active;
        self.begin(domain, position, now);
        Ok(())
    }

    /// Fresh detector, VAD and speech state in a new scope, from a watched position on.
    fn begin(&mut self, domain: &mut Session, from: MediaMs, now: Instant) {
        self.retire(domain, Loss::Restarted);
        self.last = [None, None];
        let level = self.level;
        let Some(a) = self.active.as_mut() else {
            return;
        };
        a.lost = false;
        a.front = from;
        a.begun = from;
        a.picture = None;
        a.limit = watch::Sender::new(MediaMs(a.position.0 + ms(a.lead(level).0)));
        let scope = domain.playback().scope().clone();
        let job = Job {
            scope: scope.clone(),
            start: from,
            track: 0,
            limit: a.limit.subscribe(),
            first: std::mem::take(&mut a.first),
        };
        // Before its first sample a stream is analysed like any other. After its last there
        // is nothing to start.
        let state = |over| {
            if over {
                TrackState::Ended
            } else {
                TrackState::Starting
            }
        };
        self.video = state(a.timeline.video.over(from));
        a.drivers
            .video((self.video == TrackState::Starting).then(|| job.clone()));
        self.audio = a.track.map_or(TrackState::Absent, |t| {
            state(a.timeline.audio[t].over(from))
        });
        a.drivers
            .audio((self.audio == TrackState::Starting).then(|| Job {
                track: a.track.unwrap_or(0),
                ..job
            }));
        a.drivers.watch(Some((scope, a.pin.clone())));
        a.restarts
            .retain(|t| now.duration_since(*t) < a.settings.restarts.1);
        for track in [Track::Video, Track::Audio] {
            if *self.track(track) == TrackState::Ended {
                self.report(domain, track, Progress::Through(MediaMs(u64::MAX)));
            }
        }
        self.settle(domain);
    }
    /// Ends the current scope: nothing of it can be published or accepted any more.
    fn retire(&mut self, domain: &mut Session, why: Loss) {
        self.store.clear(why);
        let next = Generation(domain.playback().scope().generation.0 + 1);
        // Generations only grow here, so this cannot be refused.
        let _ = domain.restart_analysis(next);
    }
    fn track(&mut self, track: Track) -> &mut TrackState {
        match track {
            Track::Video => &mut self.video,
            Track::Audio => &mut self.audio,
        }
    }
    fn report(&mut self, domain: &mut Session, track: Track, progress: Progress) {
        let scope = domain.playback().scope().clone();
        if domain.report(&scope, track, progress).is_err() {
            self.stop(domain, Reason::Defect("progress"));
        }
    }

    /// The viewer jumped and the domain already dropped the old epoch. The joint viewing
    /// itself, with its settings and its file, stays.
    pub fn interrupt(&mut self, domain: &Session) {
        if matches!(self.state, State::Active | State::Completed) {
            self.state = State::Interrupted;
        }
        if self.state == State::Interrupted {
            self.store.clear(Loss::Seek);
            self.halt(domain);
        }
    }
    /// The seek is over. A joint viewing that was stopped stays stopped.
    pub fn resume(&mut self, domain: &mut Session, position: MediaMs, now: Instant) {
        if self.state != State::Interrupted {
            return;
        }
        if let Some(a) = self.active.as_mut() {
            a.position = position;
            a.ended = false;
            self.state = State::Active;
            self.note(Note::Again(Again::Seek));
            self.begin(domain, position, now);
        }
    }
    /// Cancels both tracks. The file stays under watch.
    fn halt(&mut self, domain: &Session) {
        self.video = TrackState::Idle;
        self.audio = TrackState::Idle;
        if let Some(a) = self.active.as_ref() {
            a.drivers.video(None);
            a.drivers.audio(None);
            let scope = domain.playback().scope().clone();
            a.drivers.watch(Some((scope, a.pin.clone())));
        }
    }
    /// Cancels the drivers. Whatever they still send belongs to no current job.
    fn clear(&mut self) {
        if let Some(a) = self.active.take() {
            a.drivers.clear();
        }
        self.video = TrackState::Idle;
        self.audio = TrackState::Idle;
    }
    pub fn stop(&mut self, domain: &mut Session, reason: Reason) {
        if !self.running() && self.state != State::Completed {
            return;
        }
        self.state = State::Stopped(reason);
        self.note(Note::Stopped(reason));
        self.retire(domain, Loss::Stopped);
        self.clear();
    }

    /// A newly proven span. A pause leaves no gap, lost telemetry does.
    pub fn watched(&mut self, domain: &mut Session, span: Observed, now: Instant) {
        let Some(a) = self.active.as_mut().filter(|_| self.state == State::Active) else {
            return;
        };
        if !a.lost && span.start <= a.front {
            a.front = a.front.max(span.end);
            return;
        }
        // Nothing that depends on the unproven part may be used, and the detectors have
        // already taken it in. So they start over where watching is proven again.
        if a.restarts.len() >= a.settings.restarts.0 {
            return self.stop(domain, Reason::Unstable);
        }
        a.restarts.push_back(now);
        a.position = a.position.max(span.start);
        self.counts.restarts += 1;
        self.note(Note::Again(Again::Telemetry));
        self.begin(domain, span.start, now);
        if let Some(a) = self.active.as_mut() {
            a.front = span.end;
        }
    }
    /// Follows the viewer again instead of working off what is past. The new scope begins
    /// inside the watched span, with fresh detectors.
    fn catch_up(&mut self, domain: &mut Session, why: Again, now: Instant) {
        let Some(a) = self.active.as_mut().filter(|_| self.state == State::Active) else {
            return;
        };
        let (limit, period) = a.settings.catch_ups;
        a.catch_ups.retain(|t| now.duration_since(*t) < period);
        if a.catch_ups.len() >= limit {
            return self.stop(
                domain,
                match why {
                    Again::Decoder => Reason::AnalysisFailed,
                    _ => Reason::Overload(Cause::Behind),
                },
            );
        }
        a.catch_ups.push_back(now);
        let front = a.front;
        self.counts.catch_ups += 1;
        self.note(Note::Again(why));
        self.begin(domain, front, now);
    }
    /// Seconds of playback between the viewer and the slowest running track.
    fn behind(&self) -> f64 {
        let Some(a) = self.active.as_ref().filter(|a| !a.lost) else {
            return 0.;
        };
        let reached = |t: &TrackState| match t {
            TrackState::Starting | TrackState::Running { examined: None, .. } => Some(a.begun),
            TrackState::Running { examined, .. } => *examined,
            _ => None,
        };
        let slowest = [&self.video, &self.audio].into_iter().filter_map(reached);
        slowest.min().map_or(0., |t| {
            a.position.0.saturating_sub(t.0) as f64 / 1000. / a.rate.max(1.)
        })
    }
    pub fn workload(&self, now: Instant) -> Workload {
        Workload {
            behind: self.behind(),
            backlog: self.store.pressed,
            waiting: self.store.strain(now).as_secs_f64(),
        }
    }
    /// Called at regular intervals with the verdict of the governor.
    pub fn govern(
        &mut self,
        domain: &mut Session,
        (level, cause): (Level, Option<Cause>),
        change: Option<Change>,
        now: Instant,
    ) {
        (self.level, self.cause) = (level, cause);
        if let Some(change) = change {
            self.note(Note::Level(change));
            if let Some(a) = self.active.as_ref() {
                let lead = ms(a.lead(level).0);
                self.note(Note::Lead(lead));
            }
        }
        if level == Level::SafeStop {
            return self.stop(domain, Reason::Overload(cause.unwrap_or(Cause::Blind)));
        }
        let limit = self.active.as_ref().map(|a| a.settings.behind);
        if limit.is_some_and(|l| self.behind() >= l.as_secs_f64()) {
            self.catch_up(domain, Again::Behind, now);
        }
    }
    /// Moves the look-ahead. The player itself is never held back.
    /// While a resume is `pending`, the part it jumped over is neither watched nor lost.
    pub fn moved(&mut self, domain: &mut Session, m: Moved) {
        let Moved {
            position,
            rate,
            ended,
            pending,
        } = m;
        let level = self.level;
        let Some(a) = self.active.as_mut() else {
            return;
        };
        a.position = position;
        a.ended = ended;
        a.rate = rate;
        if self.state == State::Active && position > a.front && !a.lost && !pending {
            a.lost = true;
            self.retire(domain, Loss::Restarted);
            self.halt(domain);
            return self.complete(domain);
        }
        // What was granted before stays granted. A shorter lead takes effect as the viewer
        // uses it up.
        let limit = *a.limit.borrow();
        let (target, resume) = a.lead(level);
        if limit.0.saturating_sub(position.0) <= ms(resume) {
            a.limit
                .send_replace(MediaMs(position.0 + ms(target)).max(limit));
        }
        self.store.expire(domain, position, &a.settings);
        self.relieve(domain);
        self.complete(domain);
    }
    fn relieve(&mut self, domain: &mut Session) {
        let Some(a) = self.active.as_ref() else {
            return;
        };
        let before = self.store.pressed;
        self.store.relieve(domain, a.position, &a.settings);
        if self.store.pressed != before {
            self.note(Note::Pressure(!before, self.store.dropped));
        }
    }
    fn complete(&mut self, domain: &mut Session) {
        if self.state == State::Active
            && self.active.as_ref().is_some_and(|a| {
                a.ended && (a.lost || self.video.finished() && self.audio.finished())
            })
        {
            self.state = State::Completed;
            // No playback follows that could open the rest. Only a seek leads on from here.
            self.store.withhold(domain);
        }
    }
    /// One failed track leaves the other in use. Without any there is no joint viewing.
    fn settle(&mut self, domain: &mut Session) {
        let gone = |t: &TrackState| matches!(t, TrackState::Absent | TrackState::Failed(_));
        if gone(&self.video) && gone(&self.audio) {
            self.stop(domain, Reason::AnalysisFailed);
        }
        self.complete(domain);
    }

    pub fn signal(&mut self, domain: &mut Session, signal: Signal, now: Instant) {
        let expected = self.state == State::Active
            || self.state == State::Interrupted && matches!(signal.body, Body::MediaChanged);
        if !expected || signal.scope != *domain.playback().scope() {
            self.counts.stale += 1;
            return;
        }
        let track = signal.track;
        match signal.body {
            Body::Backend(b) => {
                self.backend = Some(b);
                self.note(Note::Backend(b));
            }
            // The scope ends with its decoder. Another one never continues it.
            Body::Lost(why, message) => {
                self.note(Note::Failed(track, message));
                self.catch_up(domain, why, now);
            }
            Body::Event {
                event,
                detail,
                reserved,
            } => self.register(domain, track, event, detail, reserved),
            Body::Provisional => self.counts.provisional += 1,
            Body::Progress { settled, examined } => {
                if self.beyond(examined) {
                    return self.stop(domain, Reason::Defect("look-ahead"));
                }
                *self.track(track) = TrackState::Running {
                    settled,
                    examined: Some(examined),
                };
                if let Some(settled) = settled {
                    let progress = Progress::Split { settled, examined };
                    self.report(domain, track, progress);
                }
            }
            Body::Ended => {
                *self.track(track) = TrackState::Ended;
                // The decoder confirmed the end, so no later event of this track exists.
                self.report(domain, track, Progress::Through(MediaMs(u64::MAX)));
                self.settle(domain);
            }
            Body::Failed(message) => {
                self.note(Note::Failed(track, message.clone()));
                *self.track(track) = TrackState::Failed(message);
                self.report(domain, track, Progress::Failed);
                // They can never pass the gate in this generation.
                self.store.clear_track(track, Loss::Failed);
                self.settle(domain);
            }
            Body::MediaChanged => self.stop(domain, Reason::MediaChanged),
        }
    }
    fn beyond(&self, time: MediaMs) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| time.0 > a.position.0 + ms(a.settings.max))
    }
    fn register(
        &mut self,
        domain: &mut Session,
        track: Track,
        mut event: Event,
        detail: Detail,
        reserved: Reserved,
    ) {
        let level = self.level;
        let Some(a) = self.active.as_mut() else {
            return;
        };
        // The player rounds its clock to the nearest millisecond, so ask for one more.
        let until = &mut event.dependency.required_until;
        *until = MediaMs(until.0 + 1)
            .min(a.timeline.end().unwrap_or(*until))
            .max(*until);
        if event.dependency.end.0 > a.position.0 + ms(a.settings.max) {
            return self.stop(domain, Reason::Defect("look-ahead"));
        }
        // Within one scope every track moves forward. Anything else is the same perception
        // under another identity.
        let last = &mut self.last[usize::from(track == Track::Audio)];
        if event.track() != track || last.is_some_and(|t| event.dependency.start < t) {
            self.counts.duplicate += 1;
            return;
        }
        *last = Some(event.dependency.end);
        let (start, end) = (event.dependency.start, event.dependency.end);
        let class = Class::of(&detail);
        if track == Track::Video {
            let load = (level, self.store.pressed);
            if store::spare(a.picture, start, class, load, &a.settings) {
                self.store.dropped.add(Loss::Thinned, class);
                return;
            }
            a.picture = Some(start);
        }
        // Watching again after a seek is intended, repeating an analysis is not.
        let id = format!("e{}-{}", event.scope.epoch.0, event.id.as_str());
        let Some(id) = EventId::new(id) else {
            return self.stop(domain, Reason::Defect("event id"));
        };
        event.id = id.clone();
        // Starting over never leads back behind what was sent. Should it do so all the same,
        // another identity does not make it new.
        if self.store.repeats(event.scope.epoch, track, start) {
            self.counts.duplicate += 1;
            return;
        }
        match domain.register(event) {
            Ok(()) => {
                self.counts.registered += 1;
                let held = Held {
                    track,
                    start,
                    end,
                    class,
                    bytes: detail.bytes(),
                    detail,
                    _reserved: reserved,
                };
                self.store.insert(id, held);
                self.relieve(domain);
            }
            Err(theater_domain::DispatchError::Duplicate) => self.counts.duplicate += 1,
            Err(_) => self.stop(domain, Reason::Defect("event")),
        }
    }

    pub fn pin(&self) -> Option<Arc<Pin>> {
        self.active.as_ref().map(|a| a.pin.clone())
    }
    fn open(&self, playback: &str) -> bool {
        matches!(self.state, State::Active | State::Completed)
            && !matches!(playback, "disconnected" | "error" | "seeking")
    }
    /// Events the viewer has fully seen, oldest first. For internal checks only.
    pub fn candidates(&self, domain: &Session, playback: &str) -> Vec<Candidate> {
        if self.open(playback) {
            self.store.candidates(domain)
        } else {
            vec![]
        }
    }
    /// What delivery may look at now, or None while nothing may be sent.
    pub fn outlook(&self, domain: &Session, playback: &str) -> Option<Outlook> {
        if domain.blocked() || !self.open(playback) {
            return None;
        }
        let a = self.active.as_ref()?;
        let events = self.store.propose(domain, a.position, &a.settings);
        let end = events.iter().map(|c| c.event.dependency.end).max();
        let speech = events.iter().any(|c| c.event.track() == Track::Audio);
        // Held, but not public yet or without room in this batch.
        let open = end.is_some_and(|t| self.store.speech_before(t));
        let audio = match &self.audio {
            TrackState::Absent => "absent",
            TrackState::Failed(_) => "failed",
            TrackState::Idle | TrackState::Starting => "pending",
            TrackState::Running { settled, .. } if *settled < end => "pending",
            _ if speech => "speech",
            _ if open => "pending",
            _ => "none",
        };
        let state = |t: &TrackState| match t {
            TrackState::Absent => "absent",
            TrackState::Failed(_) => "failed",
            _ => "ok",
        };
        let frames = events.iter().filter(|c| c.event.track() == Track::Video);
        let full = frames.count() >= a.settings.batch_frames || events.len() >= a.settings.batch;
        let d = self.store.dropped;
        Some(Outlook {
            pin: a.pin.clone(),
            position: a.position,
            sent: self.store.sent_until(domain.playback().scope().epoch),
            full,
            audio,
            health: Health {
                video: state(&self.video),
                audio: state(&self.audio),
                reduced: self.level >= Level::Degraded,
            },
            lost: Omitted {
                stale: d.stale + d.crowded,
                load: d.thinned,
                gaps: self.counts.restarts + self.counts.catch_ups,
            },
            events,
            ended: self.state == State::Completed,
        })
    }
    /// Begins a delivery made from an earlier `outlook`. Everything is checked again.
    pub fn commit(
        &mut self,
        domain: &mut Session,
        batch: &theater_domain::BatchId,
        ids: Vec<EventId>,
        notices: u64,
        now: Instant,
    ) -> Option<theater_domain::Receipt> {
        let receipt = self.store.commit(domain, batch, ids, notices, now).ok();
        self.remember(domain);
        receipt
    }
    /// Begins a delivery of words of the viewer. It holds no events.
    pub fn commit_comment(
        &mut self,
        domain: &mut Session,
        batch: &theater_domain::BatchId,
        now: Instant,
    ) -> Option<theater_domain::Receipt> {
        self.store.commit_comment(domain, batch, now).ok()
    }
    /// The next batch for delivery, or None when there is nothing to send now.
    pub fn dispatch(
        &mut self,
        domain: &mut Session,
        playback: &str,
        now: Instant,
    ) -> Result<Option<Batch>, Refusal> {
        if domain.blocked() {
            return Err(Refusal::Blocked);
        }
        if self.store.in_flight() {
            return Err(Refusal::InFlight);
        }
        let open = self.open(playback);
        let Some(a) = self.active.as_ref().filter(|_| open) else {
            return Ok(None);
        };
        let batch = self.store.dispatch(domain, a.position, &a.settings, now);
        self.remember(domain);
        Ok(batch)
    }
    /// The answer to a batch, whatever happened to the joint viewing in the meantime.
    pub fn finish(
        &mut self,
        domain: &mut Session,
        batch: &theater_domain::BatchId,
        answer: &Answer,
    ) -> Result<theater_domain::Delivery, Refusal> {
        let before = self.store.last;
        let state = self
            .store
            .finish(domain, batch, answer)
            .ok_or(Refusal::NoBatch)?;
        // One entry per batch would push everything else out.
        if before != Some(state) && state != theater_domain::Delivery::Accepted {
            self.note(Note::Delivery(state));
        }
        if domain.blocked() {
            self.stop(domain, Reason::DeliveryUnknown);
        }
        Ok(state)
    }
    pub fn in_flight(&self) -> bool {
        self.store.in_flight()
    }
    fn remember(&mut self, domain: &mut Session) {
        let limit = self.active.as_ref().map(|a| a.settings.history);
        if limit.is_some_and(|l| domain.history().0 > l) {
            self.stop(domain, Reason::HistoryFull);
        }
    }
    /// Takes candidates out without a delivery. For internal checks only.
    pub fn take(
        &mut self,
        domain: &mut Session,
        playback: &str,
        ids: &[EventId],
    ) -> Result<(), Refusal> {
        let open = self.candidates(domain, playback);
        if !ids.iter().all(|id| open.iter().any(|c| c.event.id == *id)) {
            return Err(Refusal::NotCandidate);
        }
        for id in ids {
            if domain.discard(id).is_ok() {
                self.store.remove(id);
                self.counts.taken += 1;
            }
        }
        self.remember(domain);
        Ok(())
    }
    pub fn abandoned(&self, silent: Duration) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| silent > a.settings.abandon)
    }
    pub fn status(&self, domain: &Session, playback: &str, now: Instant) -> Status {
        let a = self.active.as_ref();
        let position = a.map_or(MediaMs(0), |a| a.position);
        Status {
            state: self.state,
            scope: domain.playback().scope().clone(),
            playback: playback.into(),
            position,
            limit: a.map_or(MediaMs(0), |a| *a.limit.borrow()),
            watched: domain.playback().watched().to_vec(),
            video: self.video.clone(),
            audio: self.audio.clone(),
            backend: self.backend,
            held: self.store.len(),
            held_bytes: self.store.bytes(),
            candidates: self.candidates(domain, playback).len(),
            suppressed: a.is_some_and(|a| a.drivers.full()),
            counts: self.counts,
            level: self.level,
            cause: self.cause,
            sample: None,
            services: vec![],
            lead: a.map_or(Duration::ZERO, |a| a.lead(self.level).0),
            behind: self.behind(),
            released: domain.playback().released(),
            pressed: self.store.pressed,
            dropped: self.store.dropped,
            backlog: self.store.backlog(domain, position, now),
            history: domain.history(),
        }
    }
}
pub(crate) struct Outlook {
    pub pin: Arc<Pin>,
    pub position: MediaMs,
    /// Highest end of what was sent before in this epoch.
    pub sent: Option<MediaMs>,
    pub events: Vec<Candidate>,
    pub full: bool,
    pub audio: &'static str,
    pub health: Health,
    /// Everything lost since the joint viewing was started.
    pub lost: Omitted,
    pub ended: bool,
}
/// The latest word of the player.
pub(crate) struct Moved {
    pub position: MediaMs,
    pub rate: f64,
    pub ended: bool,
    /// A resume whose first part is not proven yet.
    pub pending: bool,
}

/// Chromium starts at the first PTS of the file and keeps counting from there. A player that
/// moves the first stream to zero begins earlier than the file does. Its duration does not
/// tell them apart: Chromium leaves out the start there, and corrects it while playing.
fn same_clock(timeline: &Timeline, first: MediaMs) -> bool {
    first >= timeline.start()
}

#[cfg(test)]
mod tests {
    use super::*;
    use theater_media::Span;

    #[test]
    fn a_shifted_player_clock_is_refused() {
        let start = |v, a| Timeline {
            video: Span {
                start: MediaMs(v),
                end: None,
            },
            audio: vec![Span {
                start: MediaMs(a),
                end: None,
            }],
        };
        assert!(same_clock(&start(2000, 1213), MediaMs(1213)));
        assert!(!same_clock(&start(2000, 1213), MediaMs(0)));
        assert!(same_clock(&start(0, 500), MediaMs(0)));
    }
    #[test]
    fn late_results_of_an_old_epoch_are_refused() {
        let scope = |epoch| Scope {
            media: theater_domain::MediaId::new("m").unwrap(),
            session: theater_domain::SessionId::new("s").unwrap(),
            epoch: theater_domain::Epoch(epoch),
            generation: Generation(0),
        };
        let mut domain = Session::new(scope(0));
        let mut joint = Joint {
            state: State::Active,
            ..Joint::default()
        };
        domain.seek(theater_domain::Epoch(1)).unwrap();
        let event = Event {
            id: EventId::new("x").unwrap(),
            scope: scope(0),
            dependency: theater_domain::Dependency {
                from: MediaMs(0),
                start: MediaMs(0),
                end: MediaMs(0),
                required_until: MediaMs(0),
            },
            complete: true,
            content: theater_domain::Content::Frame { pts: 0 },
        };
        let late = || {
            [
                Body::Event {
                    event: event.clone(),
                    detail: Detail::Frame {
                        reason: "initial",
                        score: 0.,
                        jpeg: Arc::default(),
                    },
                    reserved: Reserved::free(),
                },
                Body::Progress {
                    settled: Some(MediaMs(9)),
                    examined: MediaMs(9),
                },
                Body::Ended,
                Body::Failed("x".into()),
                Body::MediaChanged,
            ]
        };
        // Right after the seek as well as while seeking.
        for state in [State::Active, State::Interrupted] {
            joint.state = state;
            for body in late() {
                let signal = Signal {
                    scope: scope(0),
                    track: Track::Video,
                    body,
                };
                joint.signal(&mut domain, signal, Instant::now());
            }
            assert_eq!(joint.state, state);
        }
        assert_eq!((joint.counts.stale, joint.counts.registered), (10, 0));
        assert!(joint.store.len() == 0);
        assert_eq!(domain.playback().progress(Track::Video), Progress::Pending);
        // The file is watched during a seek too.
        let signal = Signal {
            scope: scope(1),
            track: Track::Video,
            body: Body::MediaChanged,
        };
        joint.signal(&mut domain, signal, Instant::now());
        assert_eq!(joint.state, State::Stopped(Reason::MediaChanged));
    }
    #[test]
    fn settings_are_checked() {
        let good = Settings::new(audio::Settings::new("x".into(), vec![]));
        good.check().unwrap();
        for f in [
            (|s| s.resume = s.target) as fn(&mut Settings),
            |s| s.target = s.max + Duration::from_millis(1),
            |s| s.events = 0,
            |s| s.bytes = 1000,
            |s| s.stall = Duration::ZERO,
            |s| s.throttled.0 = s.target * 2,
            |s| s.fresh_low = s.fresh * 2,
            |s| s.batch_frames = 9,
            |s| s.events = 31,
            |s| s.governor.celsius_stop = 1.,
        ] {
            let mut s = good.clone();
            f(&mut s);
            assert_eq!(s.check(), Err(Refusal::Settings));
        }
    }
}
