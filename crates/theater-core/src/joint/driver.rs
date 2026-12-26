//! Tasks that own decoders and the audio worker. Each follows the latest job and finishes
//! the previous one first, so there is at most one decoder per track.
use super::{Again, Detail, Settings};
use crate::audio::{self, Error as AudioError, Supervisor, Update};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use theater_domain::{Event, MediaMs, Scope, Track};
use theater_media::{Library, Pin, audio as pcm, visual, visual::Backend};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    time::{sleep, timeout},
};

/// Signals on their way to the owner. Senders wait when it is full.
const SIGNALS: usize = 32;

#[derive(Clone)]
pub(crate) struct Job {
    pub scope: Scope,
    pub start: MediaMs,
    pub track: usize,
    pub limit: watch::Receiver<MediaMs>,
    /// The first one of a joint viewing. Only then may the worker be replaced.
    pub first: bool,
}
pub(crate) struct Signal {
    /// Set when the job was made and never changed afterwards.
    pub scope: Scope,
    pub track: Track,
    pub body: Body,
}
pub(crate) enum Body {
    Backend(Backend),
    Event {
        event: Event,
        detail: Detail,
        reserved: Reserved,
    },
    Provisional,
    Progress {
        settled: Option<MediaMs>,
        examined: MediaMs,
    },
    Ended,
    Failed(String),
    /// The decoder is gone in the middle of the scope. A new scope may do better.
    Lost(Again, String),
    MediaChanged,
}
/// Room for one event. Freed when the event is dropped, wherever that happens.
pub(crate) struct Reserved {
    _event: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}
#[cfg(test)]
impl Reserved {
    pub fn free() -> Self {
        let one = || Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        Self {
            _event: one(),
            _bytes: one(),
        }
    }
}
struct Budget {
    events: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}
impl Budget {
    async fn reserve(&self, bytes: usize) -> Option<Reserved> {
        Some(Reserved {
            _event: self.events.clone().acquire_owned().await.ok()?,
            _bytes: self
                .bytes
                .clone()
                .acquire_many_owned(bytes.try_into().ok()?)
                .await
                .ok()?,
        })
    }
}

type Jobs = watch::Receiver<Option<Job>>;
type Watched = Option<(Scope, Arc<Pin>)>;
#[derive(Clone)]
pub(crate) struct Drivers {
    video: Arc<watch::Sender<Option<Job>>>,
    audio: Arc<watch::Sender<Option<Job>>>,
    watched: Arc<watch::Sender<Watched>>,
    worker: Arc<watch::Sender<audio::Settings>>,
    budget: Arc<Budget>,
}
impl Drivers {
    pub fn spawn(library: &Arc<Library>, s: &Settings) -> (Self, mpsc::Receiver<Signal>) {
        let (out, signals) = mpsc::channel(SIGNALS);
        let budget = Arc::new(Budget {
            events: Arc::new(Semaphore::new(s.events)),
            bytes: Arc::new(Semaphore::new(s.bytes)),
        });
        let common = |track| Common {
            library: library.clone(),
            settings: s.clone(),
            budget: budget.clone(),
            out: out.clone(),
            track,
        };
        let (video, jobs) = watch::channel(None);
        tokio::spawn(follow_video(common(Track::Video), jobs));
        let (audio, jobs) = watch::channel(None);
        let (worker, wanted) = watch::channel(s.audio.clone());
        tokio::spawn(follow_audio(common(Track::Audio), jobs, wanted));
        let (watched, pins) = watch::channel(None);
        tokio::spawn(guard(common(Track::Video), pins));
        let drivers = Self {
            video: video.into(),
            audio: audio.into(),
            watched: watched.into(),
            worker: worker.into(),
            budget,
        };
        (drivers, signals)
    }
    pub fn video(&self, job: Option<Job>) {
        self.video.send_replace(job);
    }
    pub fn audio(&self, job: Option<Job>) {
        self.audio.send_replace(job);
    }
    pub fn worker(&self, settings: audio::Settings) {
        self.worker.send_replace(settings);
    }
    pub fn watch(&self, pin: Watched) {
        self.watched.send_replace(pin);
    }
    pub fn clear(&self) {
        self.video(None);
        self.audio(None);
        self.watch(None);
    }
    pub fn full(&self) -> bool {
        self.budget.events.available_permits() == 0
            || self.budget.bytes.available_permits() < visual::MAX_BYTES
    }
}

struct Common {
    library: Arc<Library>,
    settings: Settings,
    budget: Arc<Budget>,
    out: mpsc::Sender<Signal>,
    track: Track,
}
impl Common {
    async fn send(&self, job: &Job, body: Body) {
        let signal = Signal {
            scope: job.scope.clone(),
            track: self.track,
            body,
        };
        let _ = self.out.send(signal).await;
    }
    async fn event(&self, job: &Job, event: Event, detail: Detail) {
        if let Some(reserved) = self.budget.reserve(detail.bytes()).await {
            let body = Body::Event {
                event,
                detail,
                reserved,
            };
            self.send(job, body).await;
        }
    }
}
/// Resolves when another job, none, or no owner takes the place of the current one.
async fn replaced(jobs: &mut Jobs) {
    let _ = jobs.changed().await;
}
/// None when the owner is gone.
fn current(jobs: &mut Jobs) -> Option<Option<Job>> {
    jobs.has_changed().ok()?;
    Some(jobs.borrow_and_update().clone())
}

async fn follow_video(c: Common, mut jobs: Jobs) {
    // Off since the last failure of the GPU decoder.
    let mut off: Option<Instant> = None;
    while let Some(job) = current(&mut jobs) {
        if let Some(job) = job {
            off = off.filter(|t| t.elapsed() < c.settings.gpu_retry);
            // Chosen once per scope: detector state and timing never cross decoders.
            let mut backend = match off {
                Some(_) => Backend::Cpu,
                None => c.settings.backend,
            };
            let gpu = matches!(backend, Backend::Vaapi) && c.settings.cpu_fallback;
            let mut end = video(&c, &job, backend, &mut jobs).await;
            if gpu && matches!(end, Some(End::Failed { .. })) {
                off = Some(Instant::now());
            }
            if let Some(End::Failed { fresh: true, .. }) = end
                && gpu
            {
                backend = Backend::Cpu;
                end = video(&c, &job, backend, &mut jobs).await;
            } else if let Some(End::Failed { message, .. }) = &end
                && gpu
            {
                end = Some(End::Lost(Again::Decoder, message.clone()));
            }
            match end {
                Some(End::Normal) => c.send(&job, Body::Ended).await,
                Some(End::Failed { message, .. }) => c.send(&job, Body::Failed(message)).await,
                Some(End::Lost(why, message)) => c.send(&job, Body::Lost(why, message)).await,
                Some(End::Media) => c.send(&job, Body::MediaChanged).await,
                None => continue,
            }
        }
        replaced(&mut jobs).await;
    }
}
enum End {
    Normal,
    /// Says nothing against the file or the decoder as such.
    Lost(Again, String),
    Media,
    Failed {
        message: String,
        /// Nothing had been analysed yet.
        fresh: bool,
    },
}
/// None when replaced.
async fn video(c: &Common, job: &Job, backend: Backend, jobs: &mut Jobs) -> Option<End> {
    let mut limit = job.limit.clone();
    let config = visual::Config {
        backend,
        device: c.settings.device.clone(),
        start: job.start,
        through: (*limit.borrow_and_update()).max(job.start),
        stall: c.settings.stall,
    };
    let failed = |e: visual::Error, fresh| match e {
        visual::Error::Media => End::Media,
        e @ visual::Error::Slow => End::Lost(Again::Behind, e.to_string()),
        e => End::Failed {
            message: e.to_string(),
            fresh,
        },
    };
    let mut stream = match c.library.visual(job.scope.clone(), config).await {
        Ok(stream) => stream,
        Err(e) => return Some(failed(e, true)),
    };
    let mut fresh = true;
    let done = async {
        loop {
            tokio::select! {
                biased;
                Ok(()) = limit.changed() => {
                    let _ = stream.advance(*limit.borrow_and_update());
                }
                update = stream.next() => {
                    let Some(u) = update else { break };
                    if std::mem::take(&mut fresh) {
                        c.send(job, Body::Backend(backend)).await;
                    }
                    if let Some(s) = u.selected {
                        let detail = Detail::Frame {
                            reason: s.reason,
                            score: s.score,
                            jpeg: s.jpeg.into(),
                        };
                        c.event(job, s.event, detail).await;
                    }
                    let progress = Body::Progress { settled: Some(u.watermark), examined: u.watermark };
                    c.send(job, progress).await;
                }
            }
        }
    };
    let done = tokio::select! {
        biased;
        _ = replaced(jobs) => false,
        _ = done => true,
    };
    if !done {
        stream.cancel();
    }
    let report = stream.finish().await;
    done.then(|| match report.and_then(|r| r.outcome) {
        Ok(_) => End::Normal,
        Err(e) => failed(e, fresh),
    })
}

async fn follow_audio(c: Common, mut jobs: Jobs, mut wanted: watch::Receiver<audio::Settings>) {
    let (limit, period) = c.settings.worker_starts;
    let mut workers = Supervisor::new(c.settings.audio.clone(), limit, period);
    while let Some(job) = current(&mut jobs) {
        let Some(job) = job else {
            // Models outlive seeks and restarts, but not a long pause between viewings.
            if timeout(c.settings.idle, jobs.changed()).await.is_err() {
                workers.stop().await;
                replaced(&mut jobs).await;
            }
            continue;
        };
        // Loading the models again takes seconds, so never because of the load of the moment.
        if job.first && wanted.has_changed().unwrap_or(false) {
            let settings = wanted.borrow_and_update().clone();
            workers.replace(settings).await;
        }
        match listen(&c, &job, &mut workers, &mut jobs).await {
            Some(End::Normal) => c.send(&job, Body::Ended).await,
            Some(End::Failed { message, .. }) => c.send(&job, Body::Failed(message)).await,
            Some(End::Lost(why, message)) => c.send(&job, Body::Lost(why, message)).await,
            Some(End::Media) => c.send(&job, Body::MediaChanged).await,
            None => continue,
        }
        replaced(&mut jobs).await;
    }
    workers.stop().await;
}
async fn listen(c: &Common, job: &Job, workers: &mut Supervisor, jobs: &mut Jobs) -> Option<End> {
    let failed = |message: String| {
        Some(End::Failed {
            message,
            fresh: false,
        })
    };
    // Loading is not interrupted: the next job needs the same models.
    let worker = match workers.worker().await {
        Ok(worker) => worker,
        Err(e) => return failed(e.to_string()),
    };
    if !matches!(jobs.has_changed(), Ok(false)) {
        return None;
    }
    let mut limit = job.limit.clone();
    let config = pcm::Config {
        track: job.track,
        start: job.start,
        through: (*limit.borrow_and_update()).max(job.start),
        stall: c.settings.stall,
    };
    let source = match c.library.audio(job.scope.clone(), config).await {
        Ok(source) => source,
        Err(pcm::Error::Media) => return Some(End::Media),
        Err(e) => return failed(e.to_string()),
    };
    let mut analysis = match worker.analyze(source) {
        Ok(analysis) => analysis,
        Err(e) => return failed(e.to_string()),
    };
    let done = async {
        loop {
            tokio::select! {
                biased;
                Ok(()) = limit.changed() => {
                    let _ = analysis.advance(*limit.borrow_and_update());
                }
                update = analysis.next() => match update {
                    None => break,
                    Some(Update::Speech(s)) => {
                        c.event(job, s.event, Detail::Speech(s.detail.into())).await;
                    }
                    Some(Update::Provisional(_)) => c.send(job, Body::Provisional).await,
                    Some(Update::Progress(p)) => {
                        let progress = Body::Progress { settled: p.watermark, examined: p.examined };
                        c.send(job, progress).await;
                    }
                }
            }
        }
    };
    let done = tokio::select! {
        biased;
        _ = replaced(jobs) => false,
        _ = done => true,
    };
    if !done {
        analysis.cancel();
    }
    let report = analysis.finish().await;
    if !done {
        return None;
    }
    let source = report.source.map(|r| r.outcome);
    match (report.outcome, source) {
        (Ok(_), _) => Some(End::Normal),
        // Started behind the last sample.
        (Err(AudioError::Source), Some(Ok(_))) => Some(End::Normal),
        (Err(AudioError::Source), Some(Err(e @ pcm::Error::Slow))) => {
            Some(End::Lost(Again::Behind, format!("audio source: {e}")))
        }
        (Err(AudioError::Source), Some(Err(e))) => failed(format!("audio source: {e}")),
        (Err(e), _) => failed(e.to_string()),
    }
}

/// Looks at the file again and again while a joint viewing runs.
async fn guard(c: Common, mut pins: watch::Receiver<Watched>) {
    while pins.has_changed().is_ok() {
        let Some((scope, pin)) = pins.borrow_and_update().clone() else {
            if pins.changed().await.is_err() {
                return;
            }
            continue;
        };
        if !intact(&c.library, pin, c.settings.stall).await {
            let signal = Signal {
                scope,
                track: c.track,
                body: Body::MediaChanged,
            };
            let _ = c.out.send(signal).await;
            if pins.changed().await.is_err() {
                return;
            }
            continue;
        }
        tokio::select! {
            _ = pins.changed() => {}
            _ = sleep(c.settings.check) => {}
        }
    }
}
/// A file system that does not answer counts as a change.
pub(crate) async fn intact(library: &Arc<Library>, pin: Arc<Pin>, limit: Duration) -> bool {
    let library = library.clone();
    let check = tokio::task::spawn_blocking(move || library.unchanged(&pin));
    matches!(timeout(limit, check).await, Ok(Ok(true)))
}
