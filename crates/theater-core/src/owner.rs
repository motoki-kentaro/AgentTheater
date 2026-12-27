//! The one task that owns every viewing. It never waits for decoders or models.
use crate::{
    delivery::{
        self, Answered, Comment, Fault, Launched, Linking, Plan, Prepared, Report, SessionHeader,
        Step,
    },
    governor::{Governor, Level, Sample},
    joint::{
        Answer, Batch, Candidate, Drivers, Entry, Reason, Refusal, Settings, Signal, Start, State,
        Status,
    },
    viewing::{Offer, Viewing},
};
use axum::http::StatusCode as Code;
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};
use theater_domain::{BatchId, Delivery, EventId};
use theater_media::{Library, Pin, Timeline};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{MissedTickBehavior, interval, sleep},
};

pub enum Operation {
    Create(String, Value),
    Read(String),
    Update(String, Value),
}
type Response = Result<Value, Code>;
type Reply<T> = oneshot::Sender<Result<T, Refusal>>;
pub(crate) enum Ask {
    Start {
        session: String,
        timeline: Timeline,
        pin: Arc<Pin>,
        track: usize,
        /// None leaves the events to `Theater::dispatch`.
        link: Option<Box<Linking>>,
        reply: Reply<u64>,
    },
    Stop(String, Reply<()>),
    Status(String, Reply<Status>),
    Pin(String, Reply<Option<Arc<Pin>>>),
    Candidates(String, Reply<Vec<Candidate>>),
    Take(String, Vec<EventId>, Reply<()>),
    Dispatch(String, Reply<Option<Batch>>),
    Finish(String, BatchId, Answer, Reply<Delivery>),
    Notes(String, Reply<Vec<Entry>>),
    Worker(crate::audio::Settings, Reply<()>),
    Preview(String, Box<delivery::ViewingContext>, Reply<SessionHeader>),
    Content(String, Box<delivery::Work>, Reply<()>),
    /// Session, target, identifier of the request, and the words.
    Say(
        String,
        Option<String>,
        String,
        String,
        Reply<(Comment, bool)>,
    ),
    Report(String, Reply<Box<Report>>),
    /// The three steps of a delivery, for the run of that number only.
    Plan(String, u64, Reply<Step>),
    Launch(Box<Plan>, Box<dyn Prepared>, Reply<Launched>),
    Settle(String, BatchId, Result<Answered, Fault>, Reply<Delivery>),
    Halt(String, u64, Reason, Reply<()>),
    /// No session that used this target may use it again.
    Retire(String, oneshot::Sender<()>),
    /// Ends every joint viewing. True while an answer is awaited.
    Quit(oneshot::Sender<bool>),
}
enum Message {
    Http(Operation, oneshot::Sender<Response>),
    Joint(Ask),
}
#[derive(Clone)]
pub struct Owner(mpsc::Sender<Message>);

/// Without an engine nothing is published anyway.
const HOLD: Duration = Duration::from_millis(500);
struct Views {
    views: VecDeque<Viewing>,
    engine: Option<Engine>,
    offer: Offer,
    /// Number of the latest start.
    run: u64,
}
struct Engine {
    settings: Settings,
    drivers: Drivers,
    governor: Governor,
    /// The latest look at the host and when it was taken.
    looks: watch::Receiver<Look>,
}
type Look = Option<(Instant, Sample)>;
impl Engine {
    /// A look that is late tells nothing any more.
    fn sample(&self) -> Option<Sample> {
        let every = self.settings.governor.every;
        let look = self.looks.borrow();
        let (at, sample) = look.as_ref()?;
        (at.elapsed() < every * 5).then(|| sample.clone())
    }
}
/// One look after another, never two at a time, so a hanging file costs one thread at most.
async fn look(settings: crate::governor::Settings, out: watch::Sender<Look>) {
    while !out.is_closed() {
        let probe = settings.probe.clone();
        let Ok(sample) = tokio::task::spawn_blocking(move || (probe.0)()).await else {
            return;
        };
        out.send_replace(Some((Instant::now(), sample)));
        tokio::select! {
            _ = out.closed() => {}
            _ = sleep(settings.every) => {}
        }
    }
}
impl Owner {
    pub fn start(engine: Option<(Arc<Library>, Settings)>, live: bool) -> Self {
        let (tx, mut rx) = mpsc::channel(64);
        let (engine, mut signals) = match engine {
            Some((library, settings)) => {
                let (drivers, signals) = Drivers::spawn(&library, &settings);
                let (tx, looks) = watch::channel(None);
                tokio::spawn(look(settings.governor.clone(), tx));
                let governor = Governor::new(settings.governor.clone());
                let engine = Engine {
                    settings,
                    drivers,
                    governor,
                    looks,
                };
                (Some(engine), Some(signals))
            }
            None => (None, None),
        };
        tokio::spawn(async move {
            let mut views = Views {
                views: VecDeque::new(),
                offer: Offer {
                    joint: engine.is_some(),
                    live,
                },
                engine,
                run: 0,
            };
            let mut tick = interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    message = rx.recv() => match message {
                        Some(Message::Http(op, reply)) => {
                            let _ = reply.send(views.http(op));
                        }
                        Some(Message::Joint(ask)) => views.ask(ask),
                        None => break,
                    },
                    Some(signal) = next(&mut signals) => views.signal(signal),
                    _ = tick.tick(), if views.engine.is_some() => views.tick(),
                }
                // However a joint viewing ended just now, what waited is not sent later.
                views.views.iter_mut().for_each(delivery::sweep);
            }
        });
        Self(tx)
    }
    pub async fn call(&self, op: Operation) -> Response {
        let (tx, rx) = oneshot::channel();
        self.0
            .send(Message::Http(op, tx))
            .await
            .map_err(|_| Code::SERVICE_UNAVAILABLE)?;
        rx.await.map_err(|_| Code::SERVICE_UNAVAILABLE)?
    }
    pub(crate) async fn ask<T>(
        &self,
        ask: impl FnOnce(oneshot::Sender<T>) -> Ask,
    ) -> Result<T, Refusal> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send(Message::Joint(ask(tx)))
            .await
            .map_err(|_| Refusal::Unavailable)?;
        rx.await.map_err(|_| Refusal::Unavailable)
    }
}
async fn next(signals: &mut Option<mpsc::Receiver<Signal>>) -> Option<Signal> {
    signals.as_mut()?.recv().await
}

impl Views {
    fn find(&mut self, session: &str) -> Option<&mut Viewing> {
        self.views
            .iter_mut()
            .find(|v| v.domain.playback().scope().session.as_str() == session)
    }
    fn http(&mut self, op: Operation) -> Response {
        let now = Instant::now();
        let (sid, payload) = match op {
            Operation::Create(mid, meta) => {
                let hold = self.engine.as_ref().map_or(HOLD, |e| e.settings.hold);
                let mut v = Viewing::new(mid, meta, hold, now)?;
                v.offer = self.offer;
                let value = v.view(now);
                if self.views.len() >= 16 {
                    // The oldest one that nobody needs, else the oldest.
                    let busy = |v: &Viewing| v.joint.running() || v.joint.in_flight();
                    let i = self.views.iter().position(|v| !busy(v)).unwrap_or(0);
                    if let Some(mut old) = self.views.remove(i) {
                        old.joint.stop(&mut old.domain, Reason::Abandoned);
                    }
                }
                self.views.push_back(v);
                return Ok(value);
            }
            Operation::Read(id) => (id, None),
            Operation::Update(id, p) => (id, Some(p)),
        };
        let v = self.find(&sid).ok_or(Code::NOT_FOUND)?;
        if let Some(p) = payload {
            v.update(
                serde_json::from_value(p).map_err(|_| Code::BAD_REQUEST)?,
                now,
            )?;
        }
        Ok(v.view(now))
    }
    fn signal(&mut self, signal: Signal) {
        // Late results of a viewing that is gone are dropped with their reservation.
        if let Some(v) = self.find(signal.scope.session.as_str()) {
            v.joint.signal(&mut v.domain, signal, Instant::now());
        }
    }
    fn tick(&mut self) {
        let now = Instant::now();
        if let Some(e) = self.engine.as_mut() {
            let sample = e.sample();
            let v = self.views.iter().find(|v| v.joint.running());
            // Work left behind by an earlier viewing is no reason to hold back the next.
            let work = v.map(|v| v.joint.workload(now)).unwrap_or_default();
            let change = e.governor.assess(sample.as_ref(), &work, now);
            let verdict = (e.governor.level(), e.governor.cause());
            // After the end of the film there is no analysis left, but still a right to send.
            let bound = |v: &&mut Viewing| v.joint.running() || v.joint.state == State::Completed;
            for v in self.views.iter_mut().filter(bound) {
                v.joint.govern(&mut v.domain, verdict, change, now);
            }
        }
        for v in &mut self.views {
            if v.joint.abandoned(now.duration_since(v.at)) {
                v.joint.stop(&mut v.domain, Reason::Abandoned);
            }
        }
    }
    fn begin(
        &mut self,
        session: &str,
        timeline: Timeline,
        pin: Arc<Pin>,
        track: usize,
        link: Option<Box<Linking>>,
    ) -> Result<u64, Refusal> {
        let now = Instant::now();
        let engine = self.engine.as_ref().ok_or(Refusal::Unavailable)?;
        let level = engine.governor.level();
        let (settings, drivers) = (engine.settings.clone(), engine.drivers.clone());
        // There is one worker, so one viewing at a time.
        // Whoever opens another film leaves the old one first, and it makes room.
        let kept = |v: &Viewing| {
            v.joint.running()
                && (v.status(now) != "disconnected"
                    || v.domain.playback().scope().session.as_str() == session)
        };
        if self.views.iter().any(kept) {
            return Err(Refusal::Busy);
        }
        if level == Level::SafeStop {
            return Err(Refusal::Overloaded);
        }
        let v = self.find(session).ok_or(Refusal::Unknown)?;
        let link = link.map(|l| l.check(v)).transpose()?;
        for v in &mut self.views {
            let why = if v.joint.running() {
                Reason::Replaced
            } else {
                // A completed viewing gives up what it still holds.
                Reason::Requested
            };
            v.joint.stop(&mut v.domain, why);
        }
        self.run += 1;
        let run = self.run;
        let v = self.find(session).ok_or(Refusal::Unknown)?;
        let ready = matches!(v.status(now), "playing" | "pause");
        let last = v.last.as_ref().filter(|p| ready && !p.seeking);
        let start = Start {
            settings,
            drivers,
            timeline,
            pin,
            track,
            level,
        };
        let seen = v.first.zip(last).ok_or(Refusal::NotReady)?;
        v.joint.start(&mut v.domain, seen, start, now)?;
        if let Some(link) = link {
            link.establish(v, run);
        }
        Ok(run)
    }
    fn ask(&mut self, ask: Ask) {
        let now = Instant::now();
        // A receiver that is gone needs no answer.
        match ask {
            Ask::Start {
                session,
                timeline,
                pin,
                track,
                link,
                reply,
            } => drop(reply.send(self.begin(&session, timeline, pin, track, link))),
            Ask::Preview(id, context, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.and_then(|v| delivery::preview(v, *context)));
            }
            Ask::Content(id, work, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.and_then(|v| delivery::content(v, *work)));
            }
            Ask::Say(id, target, request, text, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.and_then(|v| delivery::say(v, target, request, &text)));
            }
            Ask::Report(id, reply) => {
                let sample = self.engine.as_ref().and_then(|e| e.sample());
                let services = self.engine.as_ref().map(|e| e.governor.services());
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| {
                    let status = Status {
                        sample,
                        services: services.unwrap_or_default(),
                        ..v.joint.status(&v.domain, v.status(now), now)
                    };
                    Box::new(delivery::report(v, status, now))
                }));
            }
            Ask::Plan(id, run, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| delivery::plan(v, run, now)));
            }
            Ask::Launch(plan, prepared, reply) => {
                let v = self.find(plan.session()).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| delivery::launch(v, *plan, prepared, now)));
            }
            Ask::Settle(id, batch, answer, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.and_then(|v| delivery::settle(v, &batch, answer)));
            }
            Ask::Halt(id, run, reason, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| delivery::halt(v, run, reason)));
            }
            Ask::Retire(target, reply) => {
                for v in &mut self.views {
                    delivery::retire(v, &target);
                }
                let _ = reply.send(());
            }
            Ask::Quit(reply) => {
                for v in &mut self.views {
                    v.joint.stop(&mut v.domain, Reason::Requested);
                }
                let _ = reply.send(self.views.iter().any(|v| v.joint.in_flight()));
            }
            Ask::Stop(id, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| v.joint.stop(&mut v.domain, Reason::Requested)));
            }
            Ask::Status(id, reply) => {
                let sample = self.engine.as_ref().and_then(|e| e.sample());
                let services = self.engine.as_ref().map(|e| e.governor.services());
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| Status {
                    sample,
                    services: services.unwrap_or_default(),
                    ..v.joint.status(&v.domain, v.status(now), now)
                }));
            }
            Ask::Pin(id, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| v.joint.pin()));
            }
            Ask::Candidates(id, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| v.joint.candidates(&v.domain, v.status(now))));
            }
            Ask::Dispatch(id, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.and_then(|v| {
                    // Never two ways out at once.
                    if v.link.is_some() {
                        return Err(Refusal::Busy);
                    }
                    let playback = v.status(now).to_owned();
                    v.joint.dispatch(&mut v.domain, &playback, now)
                }));
            }
            Ask::Finish(id, batch, answer, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let v = v.and_then(|v| v.link.is_none().then_some(v).ok_or(Refusal::NoBatch));
                let done = v.and_then(|v| v.joint.finish(&mut v.domain, &batch, &answer));
                let _ = reply.send(done);
            }
            Ask::Notes(id, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.map(|v| v.joint.notes()));
            }
            Ask::Worker(settings, reply) => {
                let e = self.engine.as_ref().ok_or(Refusal::Unavailable);
                let _ = reply.send(e.map(|e| e.drivers.worker(settings)));
            }
            Ask::Take(id, ids, reply) => {
                let v = self.find(&id).ok_or(Refusal::Unknown);
                let _ = reply.send(v.and_then(|v| {
                    let playback = v.status(now).to_owned();
                    v.joint.take(&mut v.domain, &playback, &ids)
                }));
            }
        }
    }
}
