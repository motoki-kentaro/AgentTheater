//! Protocol side of the worker. The calling thread reads, one other thread infers.
//!
//! Everything that is written goes out under the state lock together with the check
//! that its analysis is still current. After `Cancelled` nothing old can follow.
use crate::{
    Result,
    engine::{Asr, Engine, Vad},
};
use std::{
    collections::VecDeque,
    io::Write,
    os::unix::net::UnixStream,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Instant,
};
use theater_domain::Scope;
use theater_ipc::{
    Command, Error, FaultKind, MAX_SAMPLE, Pcm, Positions, Reply, Utterance, VERSION, WINDOW,
};

/// Samples handed to the engine at once, half a second.
const SLICE: usize = 8000;

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Shutdown,
    /// The core is gone. Pending work has no receiver.
    Disconnected,
    /// The core broke the contract or the models could not be loaded.
    Fault,
}

struct Run {
    id: u64,
    scope: Scope,
    origin: u64,
    received: u64,
    credit: u64,
    pcm: VecDeque<f32>,
    ended: bool,
    /// Failed, and the core was told. PCM already under way is dropped until it cancels.
    failed: bool,
}
struct State {
    socket: UnixStream,
    ready: bool,
    closing: bool,
    runs: u64,
    run: Option<Run>,
    /// Start of the native call that is running now.
    busy: Option<Instant>,
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}
enum Stop {
    Superseded,
    Disconnected,
}

impl State {
    fn send(&mut self, reply: &Reply) -> std::result::Result<(), Stop> {
        let bytes = reply.encode().map_err(|_| Stop::Disconnected)?;
        self.socket
            .write_all(&bytes)
            .map_err(|_| Stop::Disconnected)
    }
    fn fault(&mut self, scope: Option<Scope>, kind: FaultKind, message: &str) {
        let message = message.chars().take(500).collect();
        let _ = self.send(&Reply::Fault {
            scope,
            kind,
            message,
        });
    }
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// Run `f` for the analysis `id` unless it was cancelled or replaced meanwhile.
    fn current<T>(
        &self,
        id: u64,
        f: impl FnOnce(&mut State) -> std::result::Result<T, Stop>,
    ) -> std::result::Result<T, Stop> {
        let mut state = self.lock();
        if state.run.as_ref().is_none_or(|r| r.id != id) {
            return Err(Stop::Superseded);
        }
        f(&mut state)
    }
}

/// Blocks until the connection is over. Loading happens after the handshake.
pub fn serve<V, A>(
    mut socket: UnixStream,
    load: impl FnOnce() -> Result<(V, A)> + Send + 'static,
) -> End
where
    V: Vad + 'static,
    A: Asr + 'static,
{
    let Ok(writer) = socket.try_clone() else {
        return End::Fault;
    };
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            socket: writer,
            ready: false,
            closing: false,
            runs: 0,
            run: None,
            busy: None,
        }),
        wake: Condvar::new(),
    });
    match receive(&mut socket) {
        Ok(Some(Command::Hello { version: VERSION })) => {}
        Ok(None) => return End::Disconnected,
        _ => {
            let text = format!("this worker speaks version {VERSION}");
            shared.lock().fault(None, FaultKind::Version, &text);
            return End::Fault;
        }
    }
    let engine = thread::spawn({
        let shared = shared.clone();
        move || infer(&shared, load)
    });
    let end = loop {
        let message = match receive(&mut socket) {
            Ok(Some(message)) => message,
            Ok(None) | Err(Error::Truncated | Error::Io(_)) => return End::Disconnected,
            Err(e) => {
                shared
                    .lock()
                    .fault(None, FaultKind::Protocol, &e.to_string());
                return End::Fault;
            }
        };
        let mut state = shared.lock();
        match accept(&mut state, message) {
            Ok(false) => shared.wake.notify_one(),
            Ok(true) => {
                state.closing = true;
                state.run = None;
                shared.wake.notify_one();
                break End::Shutdown;
            }
            Err(None) => return End::Disconnected,
            Err(Some(text)) => {
                let scope = state.run.take().map(|r| r.scope);
                state.fault(scope, FaultKind::Protocol, text);
                return End::Fault;
            }
        }
    };
    // Lets a running native call finish. The core limits how long it waits for this.
    match engine.join() {
        Ok(true) => end,
        _ => End::Fault,
    }
}
fn receive(socket: &mut UnixStream) -> theater_ipc::Result<Option<Command>> {
    theater_ipc::read(socket)?
        .map(|(kind, data)| Command::decode(kind, &data))
        .transpose()
}

/// True ends the session. An error text is a contract violation, None a lost connection.
fn accept(state: &mut State, message: Command) -> std::result::Result<bool, Option<&'static str>> {
    let lost = |_| None;
    match message {
        Command::Ping { seq } => {
            let busy_ms = state.busy.map(|t| t.elapsed().as_millis() as u64);
            state.send(&Reply::Pong { seq, busy_ms }).map_err(lost)?;
        }
        Command::Shutdown {} => return Ok(true),
        Command::Cancel { scope } => {
            if state.run.as_ref().is_some_and(|r| r.scope != scope) {
                return Err(Some("cancel for another scope"));
            }
            state.run = None;
            state.send(&Reply::Cancelled { scope }).map_err(lost)?;
        }
        _ if !state.ready => return Err(Some("models are not ready")),
        Command::Start { scope, origin } => {
            if state.run.is_some() {
                return Err(Some("an analysis is already running"));
            }
            if origin > MAX_SAMPLE {
                return Err(Some("origin out of range"));
            }
            state.runs += 1;
            let credit = origin + WINDOW;
            state.run = Some(Run {
                id: state.runs,
                scope: scope.clone(),
                origin,
                received: origin,
                credit,
                pcm: VecDeque::new(),
                ended: false,
                failed: false,
            });
            let positions = Positions {
                received: origin,
                vad: origin,
                open: None,
                recognized: origin,
                watermark: None,
            };
            let reply = Reply::Progress {
                scope,
                positions,
                credit,
            };
            state.send(&reply).map_err(lost)?;
        }
        Command::Pcm(Pcm {
            scope,
            start,
            samples,
        }) => {
            let Some(run) = state.run.as_mut().filter(|r| r.scope == scope) else {
                return Err(Some("PCM for another scope"));
            };
            if run.failed {
                return Ok(false);
            }
            let end = start.saturating_add(samples.len() as u64);
            if run.ended || start != run.received {
                return Err(Some("PCM is not contiguous"));
            }
            if end > run.credit || end > MAX_SAMPLE {
                return Err(Some("PCM beyond the granted window"));
            }
            run.pcm.extend(samples);
            run.received = end;
        }
        Command::End { scope, end } => {
            let Some(run) = state.run.as_mut().filter(|r| r.scope == scope) else {
                return Err(Some("end of another scope"));
            };
            if run.failed {
                return Ok(false);
            }
            if run.ended || end != run.received || end == run.origin {
                return Err(Some("end does not match the received PCM"));
            }
            run.ended = true;
        }
        Command::Hello { .. } => return Err(Some("unexpected hello")),
    }
    Ok(false)
}

/// Returns true after an orderly shutdown.
fn infer<V: Vad, A: Asr>(shared: &Shared, load: impl FnOnce() -> Result<(V, A)>) -> bool {
    let now = Instant::now();
    let mut engine = match load() {
        Ok((vad, asr)) => Engine::new(vad, asr),
        Err(e) => {
            let mut state = shared.lock();
            state.fault(None, FaultKind::Load, &e.to_string());
            // Ends the reader. The fault above stays readable for the core.
            let _ = state.socket.shutdown(std::net::Shutdown::Read);
            return false;
        }
    };
    {
        let mut state = shared.lock();
        let ready = Reply::Ready {
            version: VERSION,
            load_ms: now.elapsed().as_millis() as u64,
        };
        if state.send(&ready).is_err() {
            return false;
        }
        state.ready = true;
    }
    let mut running = 0;
    loop {
        let mut state = shared
            .wake
            .wait_while(shared.lock(), |s| {
                let idle = |r: &Run| r.failed || (r.pcm.is_empty() && !r.ended);
                !s.closing && s.run.as_ref().is_none_or(idle)
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.closing {
            return true;
        }
        let Some(run) = state.run.as_mut() else {
            continue;
        };
        let (id, scope, origin) = (run.id, run.scope.clone(), run.origin);
        let n = run.pcm.len().min(SLICE);
        let slice: Vec<f32> = run.pcm.drain(..n).collect();
        let last = run.ended && run.pcm.is_empty();
        state.busy = Some(Instant::now());
        drop(state);

        if id != running {
            running = id;
            engine.start(origin);
        }
        let result = work(shared, &mut engine, id, &scope, &slice, last);
        let mut state = shared.lock();
        state.busy = None;
        match result {
            Ok(Ok(())) | Ok(Err(Stop::Superseded)) => {}
            Ok(Err(Stop::Disconnected)) => return false,
            Err(e) => {
                if let Some(run) = state.run.as_mut().filter(|r| r.id == id) {
                    run.failed = true;
                    run.pcm.clear();
                    state.fault(Some(scope), FaultKind::Inference, &e.to_string());
                }
            }
        }
    }
}

fn work<V: Vad, A: Asr>(
    shared: &Shared,
    engine: &mut Engine<V, A>,
    id: u64,
    scope: &Scope,
    slice: &[f32],
    last: bool,
) -> Result<std::result::Result<(), Stop>> {
    let mut sent = Ok(());
    let mut speech = |utterance: Utterance| {
        let reply = Reply::Speech {
            scope: scope.clone(),
            utterance,
        };
        if sent.is_ok() {
            sent = shared.current(id, |s| s.send(&reply));
        }
    };
    engine.push(slice, &mut speech)?;
    let finished = if last {
        Some(engine.finish(&mut speech)?)
    } else {
        None
    };
    if sent.is_err() {
        return Ok(sent);
    }
    // Speech settled by this slice is already on its way, so the watermark may follow.
    Ok(shared.current(id, |state| {
        let scope = scope.clone();
        if let Some(positions) = finished {
            state.run = None;
            return state.send(&Reply::Finished { scope, positions });
        }
        let mut positions = engine.positions();
        let mut credit = 0;
        if let Some(run) = state.run.as_mut() {
            positions.received = run.received;
            run.credit = engine.received() + WINDOW;
            credit = run.credit;
        }
        state.send(&Reply::Progress {
            scope,
            positions,
            credit,
        })
    }))
}
