use super::{
    Analysis, Eof, Error, Exit, Lost, OUTPUT_CAPACITY, Report, Settings, Update, check::Check,
    link::Link,
};
use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::Stdio,
    time::Duration,
};
use theater_domain::Scope;
use theater_ipc::{Command, Pcm, Reply, VERSION};
use theater_media::audio as media;
use tokio::{
    process::Child,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, Interval, MissedTickBehavior, interval, timeout, timeout_at},
};

/// Decoder output, then its report.
struct Source {
    stream: Option<media::Stream>,
    report: Option<media::Report>,
}
impl Source {
    async fn next(&mut self) -> Option<media::Chunk> {
        self.stream.as_mut()?.next().await
    }
    async fn finish(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.report = stream.finish().await.ok();
        }
    }
    /// After the last chunk: whether the media really ended there.
    async fn ended(&mut self) -> bool {
        self.finish().await;
        self.report.as_ref().is_some_and(|r| r.outcome.is_ok())
    }
}
struct Job {
    source: media::Stream,
    updates: mpsc::Sender<Update>,
    cancel: watch::Receiver<bool>,
    done: oneshot::Sender<Report>,
}
/// One resident process. Dropping the handle stops it.
pub struct Worker {
    jobs: mpsc::Sender<Job>,
    /// Its disappearance interrupts a running analysis.
    handle: watch::Sender<()>,
    task: JoinHandle<Exit>,
    pid: u32,
    load: Duration,
}
impl Worker {
    /// Returns once the models are loaded.
    pub async fn launch(settings: Settings) -> Result<Self, Exit> {
        let started = std::time::Instant::now();
        let mut process = Process::spawn(&settings).map_err(|e| Exit {
            reason: Lost::Spawn(e.to_string()),
            status: None,
            stderr_tail: vec![],
        })?;
        let hello = process.send(Command::Hello { version: VERSION });
        let ready = timeout(settings.ready, async {
            hello.await?;
            match process.link.replies.recv().await {
                Some(Ok(Reply::Ready {
                    version: VERSION, ..
                })) => Ok(()),
                Some(Ok(Reply::Fault { kind, message, .. })) => Err(Lost::Fault(kind, message)),
                Some(Ok(_)) => Err(Lost::Contract("expected ready".into())),
                Some(Err(e)) => Err(e),
                None => Err(Lost::Closed),
            }
        })
        .await
        .unwrap_or(Err(Lost::Unresponsive));
        if let Err(reason) = ready {
            return Err(process.kill(reason).await);
        }
        let pid = process.pid;
        // One waiting analysis: a seek may prepare the next while the old one is cancelled.
        let (jobs, queue) = mpsc::channel(1);
        let (handle, dropped) = watch::channel(());
        Ok(Self {
            jobs,
            handle,
            task: tokio::spawn(process.run(queue, dropped)),
            pid,
            load: started.elapsed(),
        })
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    /// Process start to ready.
    pub fn load_time(&self) -> Duration {
        self.load
    }
    pub fn alive(&self) -> bool {
        !self.jobs.is_closed()
    }
    /// The scope of the source stays attached to everything that comes out.
    pub fn analyze(&mut self, source: media::Stream) -> Result<Analysis, Error> {
        let (tx, updates) = mpsc::channel(OUTPUT_CAPACITY);
        let (cancel, stop) = watch::channel(false);
        let (done, report) = oneshot::channel();
        let analysis = Analysis {
            scope: source.scope().clone(),
            updates,
            window: source.window(),
            cancel,
            done: report,
        };
        self.jobs
            .try_send(Job {
                source,
                updates: tx,
                cancel: stop,
                done,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => Error::Busy,
                mpsc::error::TrySendError::Closed(_) => Lost::Closed.into(),
            })?;
        Ok(analysis)
    }
    /// Orderly shutdown, killed after the grace period. Cancels a running analysis.
    pub async fn stop(self) -> Exit {
        drop((self.jobs, self.handle));
        self.task.await.unwrap_or_else(|e| Exit {
            reason: Lost::Contract(e.to_string()),
            status: None,
            stderr_tail: vec![],
        })
    }
}

struct Process {
    settings: Settings,
    child: Child,
    pid: u32,
    link: Link,
    log: JoinHandle<theater_media::visual::Result<Vec<u8>>>,
    tick: Interval,
    seq: u64,
    /// Last frame from the worker, or the moment this side resumed reading.
    heard: Instant,
}
type Outcome = Result<Eof, Error>;

impl Process {
    fn spawn(s: &Settings) -> std::io::Result<Self> {
        let (ours, theirs) = UnixStream::pair()?;
        let mut child = tokio::process::Command::new("nice")
            .args(["-n", "10"])
            .arg(&s.program)
            .args(&s.args)
            .stdin(OwnedFd::from(theirs))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let stderr = child.stderr.take().ok_or(std::io::ErrorKind::Other)?;
        let pid = child.id().ok_or(std::io::ErrorKind::Other)?;
        let period = (s.respond / 4).max(Duration::from_millis(10));
        let mut tick = interval(period);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Self {
            settings: s.clone(),
            child,
            pid,
            link: Link::new(ours)?,
            log: tokio::spawn(theater_media::visual::drain(stderr)),
            tick,
            seq: 0,
            heard: Instant::now(),
        })
    }
    fn send(&self, command: Command) -> impl Future<Output = Result<(), Lost>> + use<> {
        let commands = self.link.commands.clone();
        let limit = self.settings.respond;
        async move {
            match timeout(limit, commands.send(command)).await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(_)) => Err(Lost::Closed),
                Err(_) => Err(Lost::Unresponsive),
            }
        }
    }
    async fn kill(mut self, reason: Lost) -> Exit {
        if let Some(group) = Pid::from_raw(self.pid as i32) {
            let _ = kill_process_group(group, Signal::KILL);
        }
        let _ = self.child.start_kill();
        self.reap(reason).await
    }
    async fn reap(mut self, reason: Lost) -> Exit {
        let status = self.child.wait().await.ok();
        let stderr_tail = match timeout(Duration::from_secs(1), &mut self.log).await {
            Ok(Ok(Ok(bytes))) => bytes,
            _ => {
                self.log.abort();
                vec![]
            }
        };
        Exit {
            reason,
            status,
            stderr_tail,
        }
    }

    async fn run(mut self, mut jobs: mpsc::Receiver<Job>, mut handle: watch::Receiver<()>) -> Exit {
        loop {
            self.heard = Instant::now();
            let job = loop {
                tokio::select! {
                    biased;
                    job = jobs.recv() => break Ok(job),
                    reply = self.link.replies.recv() => {
                        if let Err(e) = self.idle(reply) { break Err(e) }
                    }
                    _ = self.tick.tick() => {
                        if let Err(e) = self.ping() { break Err(e) }
                    }
                }
            };
            let lost = match job {
                Ok(Some(job)) => {
                    let Job {
                        source,
                        updates,
                        mut cancel,
                        done,
                    } = job;
                    let scope = source.scope().clone();
                    let track = source.source().track;
                    let mut source = Source {
                        stream: Some(source),
                        report: None,
                    };
                    // A dropped worker handle also ends the analysis it was running.
                    let result = tokio::select! {
                        biased;
                        _ = async { while handle.changed().await.is_ok() {} } => Err(Lost::Stopped),
                        r = self.analyze(&scope, track, &mut source, &updates, &mut cancel) => r,
                    };
                    let (outcome, lost) = match result {
                        Ok(outcome) => (outcome, None),
                        Err(e) => (Err(e.clone().into()), Some(e)),
                    };
                    // Stop the decoder first, unless it already ended by itself.
                    source.finish().await;
                    let report = Report {
                        scope,
                        outcome,
                        source: source.report,
                    };
                    let Some(reason) = lost else {
                        let _ = done.send(report);
                        drop(updates);
                        continue;
                    };
                    let exit = if reason == Lost::Stopped {
                        self.shutdown().await
                    } else {
                        self.kill(reason).await
                    };
                    // The consumer learns about the loss after the process is gone.
                    jobs.close();
                    let _ = done.send(report);
                    drop(updates);
                    return exit;
                }
                Ok(None) => return self.shutdown().await,
                Err(reason) => reason,
            };
            jobs.close();
            return self.kill(lost).await;
        }
    }
    async fn shutdown(mut self) -> Exit {
        let limit = self.settings.stop;
        let done = timeout(limit, async {
            self.send(Command::Shutdown {}).await?;
            // Keep reading so that the worker cannot block on a full socket.
            while let Some(Ok(_)) = self.link.replies.recv().await {}
            Ok::<_, Lost>(self.child.wait().await)
        })
        .await;
        match done {
            Ok(Ok(Ok(_))) => self.reap(Lost::Stopped).await,
            _ => self.kill(Lost::Stopped).await,
        }
    }

    fn pong(&mut self, seq: u64, busy_ms: Option<u64>) -> Result<(), Lost> {
        if seq > self.seq {
            return Err(Lost::Contract("unexpected pong".into()));
        }
        let limit = self.settings.inference.as_millis();
        if busy_ms.is_some_and(|ms| u128::from(ms) > limit) {
            return Err(Lost::Overrun);
        }
        Ok(())
    }
    fn idle(&mut self, reply: Option<Result<Reply, Lost>>) -> Result<(), Lost> {
        self.heard = Instant::now();
        match reply.ok_or(Lost::Closed)?? {
            Reply::Pong { seq, busy_ms } => self.pong(seq, busy_ms),
            Reply::Fault { kind, message, .. } => Err(Lost::Fault(kind, message)),
            _ => Err(Lost::Contract("message without an analysis".into())),
        }
    }
    /// Called only while this side is reading, so silence is the worker's fault.
    fn ping(&mut self) -> Result<(), Lost> {
        if self.heard.elapsed() > self.settings.respond {
            return Err(Lost::Unresponsive);
        }
        self.seq += 1;
        // A full queue means PCM is on its way. Its progress is an answer as well.
        match self.link.commands.try_send(Command::Ping { seq: self.seq }) {
            Err(mpsc::error::TrySendError::Closed(_)) => Err(Lost::Closed),
            _ => Ok(()),
        }
    }

    /// The outer error means that the worker cannot be used any more.
    async fn analyze(
        &mut self,
        scope: &Scope,
        track: usize,
        source: &mut Source,
        updates: &mpsc::Sender<Update>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Outcome, Lost> {
        let first = loop {
            tokio::select! {
                biased;
                _ = stopped(cancel, updates) => return Ok(Err(Error::Cancelled)),
                chunk = source.next() => break chunk,
                reply = self.link.replies.recv() => self.idle(reply)?,
                _ = self.tick.tick() => self.ping()?,
            }
        };
        let Some(first) = first else {
            // Ended without audio: the source report explains why.
            return Ok(Err(Error::Source));
        };
        let mut check = Check::new(scope.clone(), track, first.start);
        self.send(Command::Start {
            scope: scope.clone(),
            origin: first.start,
        })
        .await?;
        let outcome = self
            .stream(source, first, &mut check, updates, cancel)
            .await?;
        if outcome.is_err() {
            self.cancel(scope.clone()).await?;
        }
        Ok(outcome)
    }

    async fn stream(
        &mut self,
        source: &mut Source,
        first: media::Chunk,
        check: &mut Check,
        updates: &mpsc::Sender<Update>,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Outcome, Lost> {
        let commands = self.link.commands.clone();
        let mut pending: Option<Update> = None;
        let mut held = Some(first);
        let mut read = true;
        let mut end = None;
        let bad = |e: &str| Lost::Contract(e.into());
        loop {
            let fits = held.as_ref().is_some_and(|c| c.end() <= check.credit);
            tokio::select! {
                biased;
                _ = stopped(cancel, updates) => return Ok(Err(Error::Cancelled)),
                permit = updates.reserve(), if pending.is_some() => {
                    if let (Ok(permit), Some(update)) = (permit, pending.take()) {
                        permit.send(update);
                    }
                    // Not reading was our choice, so the worker owes nothing for that time.
                    self.heard = Instant::now();
                }
                reply = self.link.replies.recv(), if pending.is_none() => {
                    self.heard = Instant::now();
                    match reply.ok_or(Lost::Closed)?? {
                        Reply::Pong { seq, busy_ms } => self.pong(seq, busy_ms)?,
                        Reply::Progress { scope, positions, credit } if scope == check.scope => {
                            pending = Some(check.progress(positions, credit).map_err(bad)?);
                        }
                        Reply::Speech { scope, utterance } if scope == check.scope => {
                            pending = Some(check.speech(utterance).map_err(bad)?);
                        }
                        Reply::Finished { scope, positions } if scope == check.scope => {
                            return Ok(Ok(check.finished(positions, end).map_err(bad)?));
                        }
                        Reply::Fault { scope: Some(scope), kind: theater_ipc::FaultKind::Inference, message }
                            if scope == check.scope => return Ok(Err(Error::Inference(message))),
                        Reply::Fault { kind, message, .. } => return Err(Lost::Fault(kind, message)),
                        _ => return Err(bad("message for another scope")),
                    }
                }
                permit = commands.reserve(), if fits => {
                    let permit = permit.map_err(|_| Lost::Closed)?;
                    if let Some(chunk) = held.take() {
                        check.sent = chunk.end();
                        permit.send(Command::Pcm(Pcm {
                            scope: check.scope.clone(),
                            start: chunk.start,
                            samples: chunk.samples,
                        }));
                    }
                }
                permit = commands.reserve(), if !read && held.is_none() && end.is_none() => {
                    end = Some(check.sent);
                    permit.map_err(|_| Lost::Closed)?.send(Command::End {
                        scope: check.scope.clone(),
                        end: check.sent,
                    });
                }
                chunk = source.next(), if read && held.is_none() => match chunk {
                    Some(chunk) if chunk.start == check.sent => held = Some(chunk),
                    // Only a normal end of the decoder may settle the last speech.
                    None if source.ended().await => read = false,
                    _ => return Ok(Err(Error::Source)),
                },
                _ = self.tick.tick(), if pending.is_none() => self.ping()?,
            }
        }
    }

    /// Discards everything up to the acknowledgement.
    async fn cancel(&mut self, scope: Scope) -> Result<(), Lost> {
        let limit = Instant::now() + self.settings.stop;
        let ask = self.send(Command::Cancel {
            scope: scope.clone(),
        });
        let mut ask = std::pin::pin!(ask);
        let mut asked = false;
        timeout_at(limit, async {
            loop {
                tokio::select! {
                    r = &mut ask, if !asked => { r?; asked = true; }
                    reply = self.link.replies.recv() => match reply.ok_or(Lost::Closed)?? {
                        Reply::Cancelled { scope: s } if s == scope => return Ok(()),
                        Reply::Fault { kind, message, .. }
                            if kind != theater_ipc::FaultKind::Inference =>
                        {
                            return Err(Lost::Fault(kind, message));
                        }
                        Reply::Cancelled { .. } | Reply::Ready { .. } => {
                            return Err(Lost::Contract("wrong cancellation".into()));
                        }
                        _ => {}
                    },
                }
            }
        })
        .await
        .unwrap_or(Err(Lost::Unresponsive))
    }
}

async fn stopped(cancel: &mut watch::Receiver<bool>, updates: &mpsc::Sender<Update>) {
    tokio::select! {
        // An error means that the consumer dropped its handle.
        _ = cancel.wait_for(|c| *c) => {}
        _ = updates.closed() => {}
    }
}
