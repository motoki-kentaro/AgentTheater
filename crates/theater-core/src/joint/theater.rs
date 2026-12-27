use super::{Answer, Batch, Candidate, Entry, Refusal, Status, driver::intact};
use crate::{
    delivery::{
        self, Comment, Join, Linking, Report, SessionHeader, Standing, Target, ViewingContext, Work,
    },
    owner::{Ask, Owner},
};
use axum::http::StatusCode;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use theater_domain::{BatchId, Delivery, EventId};
use theater_media::{Error, Library};

/// Handle on everything a joint viewing can do. HTTP reaches `join`, `stop`, `preview`,
/// `describe` and what they report, the rest is internal.
#[derive(Clone)]
pub struct Theater {
    library: Arc<Library>,
    owner: Owner,
    delivery: Arc<delivery::Settings>,
}
impl Theater {
    pub(crate) fn new(
        library: Arc<Library>,
        owner: Owner,
        delivery: Arc<delivery::Settings>,
    ) -> Self {
        Self {
            library,
            owner,
            delivery,
        }
    }
    pub(crate) fn live(&self) -> bool {
        self.delivery.live.is_some()
    }
    pub fn library(&self) -> &Library {
        &self.library
    }
    /// Same as POST /api/session. Returns the session identifier.
    pub async fn open(&self, media: &str) -> Result<String, Refusal> {
        let (_, _, meta) = self.library.verified(media).map_err(|_| Refusal::Media)?;
        let create = crate::owner::Operation::Create(media.into(), meta);
        let view = self
            .owner
            .call(create)
            .await
            .map_err(|_| Refusal::Unavailable)?;
        Ok(view["session_id"].as_str().unwrap_or_default().into())
    }
    /// Same as POST /api/session/{sid}/playback.
    pub async fn playback(&self, session: &str, packet: Value) -> Result<Value, StatusCode> {
        self.owner
            .call(crate::owner::Operation::Update(session.into(), packet))
            .await
    }

    /// Explicit start at the position of the viewer. A seek does not need another one.
    /// Nothing is delivered, the events wait for `dispatch`.
    pub async fn start(&self, session: &str, audio_track: usize) -> Result<(), Refusal> {
        self.begin(session, audio_track, None).await.map(drop)
    }
    /// The same, with deliveries. The header goes first, and nothing seen or heard follows
    /// before it is acknowledged.
    pub async fn join(&self, session: &str, mut join: Join) -> Result<(), Refusal> {
        let checked = join.context.work.check();
        checked.map_err(|e| Refusal::Context(e.0))?;
        self.status(session).await?;
        let carrier = self.delivery.approve(session, &join).await?;
        let link = Linking {
            context: join.context,
            target: join.target,
            language: delivery::LANGUAGE.into(),
            pacing: self.delivery.pacing,
            epoch: join.epoch,
        };
        let run = self
            .begin(session, join.track, Some(Box::new(link)))
            .await?;
        tokio::spawn(delivery::drive(
            self.owner.clone(),
            self.library.clone(),
            carrier,
            session.into(),
            run,
            self.delivery.pacing.poll,
        ));
        Ok(())
    }
    /// The header `join` would send now.
    pub async fn preview(
        &self,
        session: &str,
        context: ViewingContext,
    ) -> Result<SessionHeader, Refusal> {
        self.owner
            .ask(|reply| Ask::Preview(session.into(), Box::new(context), reply))
            .await?
    }
    /// Another work begins here, says the user.
    pub async fn describe(&self, session: &str, work: Work) -> Result<(), Refusal> {
        self.owner
            .ask(|reply| Ask::Content(session.into(), Box::new(work), reply))
            .await?
    }
    /// The viewer says something to the companion. It waits for its turn, and is sent at most
    /// once. The same request again returns what it made the first time, and true.
    pub async fn say(
        &self,
        session: &str,
        target: Option<String>,
        request: String,
        text: String,
    ) -> Result<(Comment, bool), Refusal> {
        self.owner
            .ask(|reply| Ask::Say(session.into(), target, request, text, reply))
            .await?
    }
    pub(crate) async fn report(&self, session: &str) -> Result<Box<Report>, Refusal> {
        self.owner
            .ask(|reply| Ask::Report(session.into(), reply))
            .await?
    }
    /// Whether anything can be sent to this target.
    pub(crate) async fn target(&self, target: &str) -> Result<Target, Refusal> {
        self.delivery.target(target).await
    }
    /// Opens a target that was closed by the delivery `batch`, whose fate stays unknown. It is
    /// neither sent again nor does its session return. Watching on takes a new session with a
    /// new approval.
    pub async fn release(&self, target: &str, batch: &str) -> Result<(), Refusal> {
        match self.target(target).await?.standing {
            Standing::Quarantined(s, left) if s.batch == batch => {
                if !left.is_zero() {
                    return Err(Refusal::TargetBusy);
                }
            }
            Standing::UnderWay => return Err(Refusal::TargetBusy),
            _ => return Err(Refusal::NotQuarantined),
        }
        // While the target is still closed, so no session slips in between.
        let retire = |reply| Ask::Retire(target.into(), reply);
        self.owner.ask(retire).await?;
        self.delivery.release(target, batch).await
    }
    pub async fn comments(&self, session: &str) -> Result<Vec<Comment>, Refusal> {
        Ok(self.report(session).await?.comments)
    }
    /// Ends every joint viewing and waits for the answer that is still to come, because
    /// without it that delivery would count as unknown for good.
    pub async fn quit(&self) {
        while let Ok(true) = self.owner.ask(Ask::Quit).await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    async fn begin(
        &self,
        session: &str,
        audio_track: usize,
        link: Option<Box<Linking>>,
    ) -> Result<u64, Refusal> {
        let media = self.status(session).await?.scope.media;
        let prepared = self.library.prepare(media.as_str()).await;
        let (timeline, pin) = prepared.map_err(|e| match e {
            Error::Unsupported => Refusal::Timeline,
            _ => Refusal::Media,
        })?;
        self.owner
            .ask(|reply| Ask::Start {
                session: session.into(),
                timeline,
                pin: Arc::new(pin),
                track: audio_track,
                link,
                reply,
            })
            .await?
    }
    pub async fn stop(&self, session: &str) -> Result<(), Refusal> {
        self.owner
            .ask(|reply| Ask::Stop(session.into(), reply))
            .await?
    }
    pub async fn status(&self, session: &str) -> Result<Status, Refusal> {
        self.owner
            .ask(|reply| Ask::Status(session.into(), reply))
            .await?
    }
    /// What the viewer has fully seen and heard. Checks the file once more before answering.
    pub async fn candidates(&self, session: &str) -> Result<Vec<Candidate>, Refusal> {
        let pin = self
            .owner
            .ask(|reply| Ask::Pin(session.into(), reply))
            .await??;
        let Some(pin) = pin else {
            return Ok(vec![]);
        };
        if !intact(&self.library, pin, Duration::from_secs(5)).await {
            return Err(Refusal::Media);
        }
        self.owner
            .ask(|reply| Ask::Candidates(session.into(), reply))
            .await?
    }
    /// The next batch, chosen by priority and freshness, or None. One at a time: the next one
    /// only after `finish`. The file is checked immediately before.
    pub async fn dispatch(&self, session: &str) -> Result<Option<Batch>, Refusal> {
        let pin = self
            .owner
            .ask(|reply| Ask::Pin(session.into(), reply))
            .await??;
        let Some(pin) = pin else {
            return self
                .owner
                .ask(|reply| Ask::Dispatch(session.into(), reply))
                .await?;
        };
        if !intact(&self.library, pin, Duration::from_secs(5)).await {
            return Err(Refusal::Media);
        }
        self.owner
            .ask(|reply| Ask::Dispatch(session.into(), reply))
            .await?
    }
    /// How a batch ended. Accepted after seeks, restarts and stops too.
    pub async fn finish(
        &self,
        session: &str,
        batch: &BatchId,
        answer: Answer,
    ) -> Result<Delivery, Refusal> {
        self.owner
            .ask(|reply| Ask::Finish(session.into(), batch.clone(), answer, reply))
            .await?
    }
    /// The latest diagnostic entries of a joint viewing, oldest first.
    pub async fn notes(&self, session: &str) -> Result<Vec<Entry>, Refusal> {
        self.owner
            .ask(|reply| Ask::Notes(session.into(), reply))
            .await?
    }
    /// Other settings of the audio worker, for example its number of threads. They wait for
    /// the next explicit start of a joint viewing, because the models have to load again.
    pub async fn set_worker(&self, settings: crate::audio::Settings) -> Result<(), Refusal> {
        self.owner.ask(|reply| Ask::Worker(settings, reply)).await?
    }
    /// Removes candidates without delivering them. Each can be taken once.
    pub async fn take(&self, session: &str, ids: Vec<EventId>) -> Result<(), Refusal> {
        self.owner
            .ask(|reply| Ask::Take(session.into(), ids, reply))
            .await?
    }
}
