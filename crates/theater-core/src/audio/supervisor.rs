use super::{Error, Exit, Settings, Worker};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Starts a worker when one is needed, at most `limit` times per `period`.
/// Whether and when to try again is up to the scheduler that calls it.
pub struct Supervisor {
    settings: Settings,
    limit: usize,
    period: Duration,
    starts: VecDeque<Instant>,
    worker: Option<Worker>,
    last: Option<Exit>,
}
impl Supervisor {
    pub fn new(settings: Settings, limit: usize, period: Duration) -> Self {
        Self {
            settings,
            limit,
            period,
            starts: VecDeque::new(),
            worker: None,
            last: None,
        }
    }
    /// The running worker, or a new one. A failed start counts against the limit.
    pub async fn worker(&mut self) -> Result<&mut Worker, Error> {
        if self.worker.as_ref().is_none_or(|w| !w.alive()) {
            if let Some(dead) = self.worker.take() {
                self.last = Some(dead.stop().await);
            }
            let now = Instant::now();
            self.starts.retain(|t| now.duration_since(*t) < self.period);
            if self.starts.len() >= self.limit {
                let wait = self
                    .starts
                    .front()
                    .map(|t| self.period - t.elapsed().min(self.period));
                return Err(Error::Exhausted(wait.unwrap_or(self.period)));
            }
            self.starts.push_back(now);
            match Worker::launch(self.settings.clone()).await {
                Ok(worker) => self.worker = Some(worker),
                Err(exit) => {
                    let reason = exit.reason.clone();
                    self.last = Some(exit);
                    return Err(reason.into());
                }
            }
        }
        self.worker.as_mut().ok_or(Error::Busy)
    }
    /// Uses other settings, such as another number of threads, from the next start on. That
    /// start is asked for and does not count as a failure.
    pub async fn replace(&mut self, settings: Settings) {
        self.stop().await;
        self.settings = settings;
        self.starts.clear();
    }
    /// How the previous worker ended.
    pub fn last_exit(&self) -> Option<&Exit> {
        self.last.as_ref()
    }
    /// Unloads the models. A later `worker` call loads them again.
    pub async fn stop(&mut self) -> Option<Exit> {
        Some(self.worker.take()?.stop().await)
    }
}
