//! Bounded framed connection to the worker.
use super::Lost;
use std::os::unix::net::UnixStream as Std;
use theater_ipc::{Command, HEADER, Header, Reply};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::mpsc,
    task::JoinSet,
};

/// Frames decoded but not handled. When full the worker has to wait.
const REPLIES: usize = 4;
/// Frames accepted but not written, at most about 26 KB of PCM.
const COMMANDS: usize = 4;

pub(super) struct Link {
    pub replies: mpsc::Receiver<Result<Reply, Lost>>,
    pub commands: mpsc::Sender<Command>,
    _tasks: JoinSet<()>,
}
impl Link {
    pub fn new(socket: Std) -> std::io::Result<Self> {
        socket.set_nonblocking(true)?;
        let (r, w) = UnixStream::from_std(socket)?.into_split();
        let (tx, replies) = mpsc::channel(REPLIES);
        let (commands, rx) = mpsc::channel(COMMANDS);
        let mut tasks = JoinSet::new();
        tasks.spawn(receive(r, tx));
        tasks.spawn(write(w, rx));
        Ok(Self {
            replies,
            commands,
            _tasks: tasks,
        })
    }
}
async fn receive(mut r: OwnedReadHalf, tx: mpsc::Sender<Result<Reply, Lost>>) {
    loop {
        let reply = one(&mut r).await;
        let last = reply.is_err();
        if tx.send(reply).await.is_err() || last {
            return;
        }
    }
}
async fn one(r: &mut OwnedReadHalf) -> Result<Reply, Lost> {
    let bad = |e: theater_ipc::Error| Lost::Contract(e.to_string());
    let mut head = [0; HEADER];
    r.read_exact(&mut head).await.map_err(|_| Lost::Closed)?;
    let head = Header::parse(head).map_err(bad)?;
    let mut data = vec![0; head.len];
    r.read_exact(&mut data).await.map_err(|_| Lost::Closed)?;
    Reply::decode(head.kind, &data).map_err(bad)
}
async fn write(mut w: OwnedWriteHalf, mut rx: mpsc::Receiver<Command>) {
    while let Some(command) = rx.recv().await {
        let Ok(bytes) = command.encode() else { return };
        if w.write_all(&bytes).await.is_err() {
            return;
        }
    }
}
