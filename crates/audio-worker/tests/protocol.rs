//! The worker side of the connection with fake models, driven byte by byte.
mod common;
use audio_worker::{
    Failure, Result,
    engine::{Asr, Text},
    serve::{End, serve},
};
use common::*;
use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use theater_domain::Scope;
use theater_ipc::*;

struct Client {
    socket: UnixStream,
    worker: JoinHandle<End>,
}
impl Client {
    fn new<A: Asr + Send + 'static>(asr: A) -> Self {
        let mut c = Self::raw(move || Ok((LoudVad, asr)));
        c.send(&Command::Hello { version: VERSION });
        assert!(matches!(
            c.next(),
            Reply::Ready {
                version: VERSION,
                ..
            }
        ));
        c
    }
    fn raw<A: Asr + Send + 'static>(
        load: impl FnOnce() -> Result<(LoudVad, A)> + Send + 'static,
    ) -> Self {
        let (socket, theirs) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Self {
            socket,
            worker: thread::spawn(|| serve(theirs, load)),
        }
    }
    fn send(&mut self, c: &Command) {
        self.socket.write_all(&c.encode().unwrap()).unwrap();
    }
    fn next(&mut self) -> Reply {
        let (kind, data) = read(&mut self.socket).unwrap().expect("open");
        Reply::decode(kind, &data).unwrap()
    }
    fn start(&mut self, scope: &Scope, origin: u64) {
        self.send(&Command::Start {
            scope: scope.clone(),
            origin,
        });
        assert!(matches!(self.next(), Reply::Progress { credit, .. } if credit == origin + WINDOW));
    }
    fn pcm(&mut self, scope: &Scope, start: u64, x: &[f32]) {
        for (i, part) in x.chunks(MAX_PCM).enumerate() {
            self.send(&Command::Pcm(Pcm {
                scope: scope.clone(),
                start: start + (i * MAX_PCM) as u64,
                samples: part.to_vec(),
            }));
        }
    }
    fn protocol_fault(mut self) {
        loop {
            match self.next() {
                Reply::Progress { .. } => {}
                Reply::Fault {
                    kind: FaultKind::Protocol,
                    ..
                } => break,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(self.worker.join().unwrap(), End::Fault);
    }
}
/// One second of silence, one of speech, one of silence.
fn word() -> Vec<f32> {
    let mut x = vec![0.; 48_000];
    x[16_000..32_000].fill(0.5);
    x
}

#[test]
fn speech_precedes_progress_and_the_worker_is_reused() {
    let mut c = Client::new(LengthAsr);
    for (epoch, origin) in [(1, 0), (2, 123_456)] {
        let scope = scope("m", epoch, 0);
        c.start(&scope, origin);
        c.pcm(&scope, origin, &word());
        c.send(&Command::End {
            scope: scope.clone(),
            end: origin + 48_000,
        });
        let mut heard = None;
        loop {
            match c.next() {
                Reply::Speech {
                    scope: s,
                    utterance,
                } => {
                    assert_eq!(s, scope);
                    heard = Some(utterance);
                }
                Reply::Progress {
                    scope: s,
                    positions: p,
                    credit,
                } => {
                    assert_eq!(s, scope);
                    assert!(credit <= p.received + WINDOW);
                    if p.watermark > Some(origin + 20_000) {
                        assert!(heard.is_some());
                    }
                }
                Reply::Finished { positions, .. } => {
                    assert_eq!(positions.watermark, Some(origin + 48_000));
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(!heard.unwrap().provisional);
    }
    c.send(&Command::Shutdown {});
    assert_eq!(c.worker.join().unwrap(), End::Shutdown);
}

struct GateAsr(mpsc::Sender<()>, mpsc::Receiver<()>);
impl Asr for GateAsr {
    fn recognize(&mut self, x: &[f32]) -> Result<Text> {
        self.0.send(()).unwrap();
        self.1.recv().unwrap();
        LengthAsr.recognize(x)
    }
}
#[test]
fn cancel_during_inference_drops_the_late_result() {
    let (entered, wait) = mpsc::channel();
    let (open, gate) = mpsc::channel();
    let mut c = Client::new(GateAsr(entered, gate));
    let (old, new) = (scope("m", 1, 1), scope("m", 1, 2));
    c.start(&old, 0);
    c.pcm(&old, 0, &word());
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    thread::sleep(Duration::from_millis(30));
    c.send(&Command::Ping { seq: 9 });
    loop {
        match c.next() {
            Reply::Pong { seq: 9, busy_ms } => break assert!(busy_ms.unwrap() >= 30),
            Reply::Progress { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    let now = Instant::now();
    c.send(&Command::Cancel { scope: old.clone() });
    assert_eq!(c.next(), Reply::Cancelled { scope: old });
    assert!(now.elapsed() < Duration::from_secs(1));
    // The next analysis may begin while the old native call still runs.
    c.start(&new, 700);
    c.pcm(&new, 700, &word());
    open.send(()).unwrap();
    open.send(()).unwrap();
    c.send(&Command::End {
        scope: new.clone(),
        end: 48_700,
    });
    let mut count = 0;
    loop {
        match c.next() {
            Reply::Speech { scope, utterance } => {
                assert_eq!((&scope, utterance.from), (&new, 700));
                count += 1;
            }
            Reply::Progress { scope, .. } => assert_eq!(scope, new),
            Reply::Finished { scope, .. } => break assert_eq!(scope, new),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(count, 1);
}

#[test]
fn contract_violations_end_the_worker() {
    let (a, b) = (scope("m", 1, 1), scope("m", 1, 2));
    let pcm = |scope: &Scope, start| {
        Command::Pcm(Pcm {
            scope: scope.clone(),
            start,
            samples: vec![0.; 100],
        })
    };
    let end = |scope: &Scope, end| Command::End {
        scope: scope.clone(),
        end,
    };
    for bad in [
        vec![pcm(&b, 0)],
        vec![pcm(&a, 1)],
        vec![pcm(&a, 0), pcm(&a, 0)],
        vec![pcm(&a, 0), end(&a, 101)],
        vec![end(&a, 0)],
        vec![pcm(&a, 0), end(&b, 100)],
        vec![pcm(&a, 0), end(&a, 100), pcm(&a, 100)],
        vec![Command::Cancel { scope: b.clone() }],
        vec![Command::Hello { version: VERSION }],
        vec![Command::Start {
            scope: b.clone(),
            origin: 0,
        }],
    ] {
        let mut c = Client::new(LengthAsr);
        c.start(&a, 0);
        // The worker may already have hung up after the first bad message.
        let bytes: Vec<u8> = bad.iter().flat_map(|m| m.encode().unwrap()).collect();
        c.socket.write_all(&bytes).unwrap();
        if matches!(bad.last(), Some(Command::Pcm(p)) if p.start == 100) {
            // A fast engine may have finished before the late PCM arrives.
            drop(c);
            continue;
        }
        c.protocol_fault();
    }
    // Bad length, unknown kind.
    for head in [[0, 0, 0, 0, 1], [255, 255, 255, 255, 2], [1, 0, 0, 0, 7]] {
        let mut c = Client::new(LengthAsr);
        c.socket.write_all(&head).unwrap();
        c.protocol_fault();
    }
}

#[test]
fn credit_bounds_pcm() {
    let (entered, wait) = mpsc::channel();
    let (_open, gate) = mpsc::channel();
    let mut c = Client::new(GateAsr(entered, gate));
    let a = scope("m", 1, 1);
    c.start(&a, 0);
    c.pcm(&a, 0, &word());
    wait.recv_timeout(Duration::from_secs(5)).unwrap();
    let mut credit = WINDOW;
    c.socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    while let Ok(Some((kind, data))) = read(&mut c.socket) {
        if let Reply::Progress { credit: now, .. } = Reply::decode(kind, &data).unwrap() {
            credit = now;
        }
    }
    assert!(credit <= WINDOW + 48_000);
    c.pcm(&a, 48_000, &vec![0.; credit as usize - 48_000]);
    c.pcm(&a, credit, &[0.]);
    let (kind, data) = read(&mut c.socket).unwrap().unwrap();
    assert!(matches!(
        Reply::decode(kind, &data).unwrap(),
        Reply::Fault {
            kind: FaultKind::Protocol,
            ..
        }
    ));
}

#[test]
fn disconnects_versions_and_failures() {
    let mut c = Client::new(LengthAsr);
    let a = scope("m", 1, 1);
    c.start(&a, 0);
    let half = Command::Ping { seq: 1 }.encode().unwrap();
    c.socket.write_all(&half[..7]).unwrap();
    drop(c.socket);
    assert_eq!(c.worker.join().unwrap(), End::Disconnected);

    let mut c = Client::raw(|| Ok((LoudVad, LengthAsr)));
    c.send(&Command::Hello { version: 2 });
    assert!(matches!(
        c.next(),
        Reply::Fault {
            kind: FaultKind::Version,
            ..
        }
    ));
    assert_eq!(c.worker.join().unwrap(), End::Fault);

    let mut c = Client::raw(|| Err::<(_, LengthAsr), _>(Failure("no model".into())));
    c.send(&Command::Hello { version: VERSION });
    assert!(matches!(
        c.next(),
        Reply::Fault {
            kind: FaultKind::Load,
            ..
        }
    ));

    // One failed analysis does not end the worker, and PCM under way is ignored.
    let mut c = Client::new(FailAsr);
    for generation in 1..3 {
        let s = scope("m", 1, generation);
        c.start(&s, 0);
        c.pcm(&s, 0, &word());
        loop {
            match c.next() {
                Reply::Progress { .. } => {}
                Reply::Fault { scope, kind, .. } => {
                    break assert_eq!((scope, kind), (Some(s.clone()), FaultKind::Inference));
                }
                other => panic!("{other:?}"),
            }
        }
        c.pcm(&s, 48_000, &[0.; 100]);
        c.send(&Command::Cancel { scope: s.clone() });
        assert_eq!(c.next(), Reply::Cancelled { scope: s });
    }
}
