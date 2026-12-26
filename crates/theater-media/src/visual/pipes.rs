use super::{Error, Result, detector::SMALL, images::LARGE};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    sync::mpsc::{self, Receiver},
    task::JoinSet,
};

pub(crate) type Input<T> = Receiver<Result<T>>;
type Frame = (i64, Vec<u8>, Vec<u8>);

/// A clean boundary EOF is distinct from an incomplete frame.
async fn raw(r: &mut (impl AsyncRead + Unpin), size: usize) -> Result<Option<Vec<u8>>> {
    let mut data = vec![0; size];
    if r.read(&mut data[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut data[1..])
        .await
        .map_err(|_| Error::Truncated)?;
    Ok(Some(data))
}
async fn metadata(r: &mut (impl tokio::io::AsyncBufRead + Unpin), seq: u64) -> Result<Option<i64>> {
    let mut line = String::new();
    if (&mut *r).take(256).read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let field = |key: &str| {
        line.split_once(key)?
            .1
            .split_whitespace()
            .next()?
            .parse::<i64>()
            .ok()
    };
    let pts = field(" pts:").ok_or(Error::Timing)?;
    if !line.starts_with("frame:")
        || field("frame:") != i64::try_from(seq).ok()
        || !line.ends_with('\n')
        || pts < 0
    {
        return Err(Error::Timing);
    }
    line.clear();
    (&mut *r).take(256).read_line(&mut line).await?;
    if line != "r3=1\n" {
        return Err(Error::Timing);
    }
    Ok(Some(pts))
}

fn frames(
    mut r: impl AsyncRead + Unpin + Send + 'static,
    size: usize,
    tasks: &mut JoinSet<()>,
) -> Input<Vec<u8>> {
    let (tx, rx) = mpsc::channel(4);
    tasks.spawn(async move {
        loop {
            match raw(&mut r, size).await {
                Ok(Some(frame)) => {
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });
    rx
}
pub(crate) fn stamps(
    r: impl AsyncRead + Unpin + Send + 'static,
    tasks: &mut JoinSet<()>,
) -> Input<i64> {
    let (tx, rx) = mpsc::channel(8);
    tasks.spawn(async move {
        let mut r = BufReader::new(r);
        for seq in 0.. {
            match metadata(&mut r, seq).await {
                Ok(Some(pts)) => {
                    if tx.send(Ok(pts)).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });
    rx
}

pub(super) struct Pipes {
    low: Input<Vec<u8>>,
    high: Input<Vec<u8>>,
    a: Input<i64>,
    b: Input<i64>,
    last: Option<i64>,
    readers: JoinSet<()>,
}
impl Pipes {
    pub fn new<R: AsyncRead + Unpin + Send + 'static>(
        low: impl AsyncRead + Unpin + Send + 'static,
        high: R,
        a: R,
        b: R,
    ) -> Self {
        let mut readers = JoinSet::new();
        Self {
            low: frames(low, SMALL, &mut readers),
            high: frames(high, LARGE, &mut readers),
            a: stamps(a, &mut readers),
            b: stamps(b, &mut readers),
            last: None,
            readers,
        }
    }
    pub async fn next(&mut self) -> Result<Option<Frame>> {
        let (low, high, a, b) = tokio::join!(
            self.low.recv(),
            self.high.recv(),
            self.a.recv(),
            self.b.recv()
        );
        match (
            low.transpose()?,
            high.transpose()?,
            a.transpose()?,
            b.transpose()?,
        ) {
            (None, None, None, None) => {
                while let Some(status) = self.readers.join_next().await {
                    status?;
                }
                Ok(None)
            }
            (Some(s), Some(l), Some(p), Some(q)) if p == q && self.last.is_none_or(|x| p > x) => {
                self.last = Some(p);
                Ok(Some((p, s, l)))
            }
            _ => Err(Error::Timing),
        }
    }
    pub async fn close(&mut self) {
        self.readers.shutdown().await;
    }
}

/// Read a child's log to its end, keeping the last 16 KiB.
pub async fn drain(mut r: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    const MAX: usize = 16 * 1024;
    let mut tail = Vec::with_capacity(MAX);
    let mut buffer = [0; 4096];
    loop {
        let n = r.read(&mut buffer).await?;
        if n == 0 {
            return Ok(tail);
        }
        tail.drain(..(tail.len() + n).saturating_sub(MAX));
        tail.extend_from_slice(&buffer[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tokio::io::AsyncWriteExt;
    fn input(small: usize, large: usize, a: &str, b: &str) -> Pipes {
        Pipes::new(
            Cursor::new(vec![0; small]),
            Cursor::new(vec![0; large]),
            Cursor::new(a.as_bytes().to_vec()),
            Cursor::new(b.as_bytes().to_vec()),
        )
    }
    const STAMP: &str = "frame:0 pts:500 pts_time:0.5\nr3=1\n";
    #[tokio::test]
    async fn missing_partial_and_mismatched() {
        for mut pipes in [
            input(SMALL, LARGE, STAMP, ""),
            input(SMALL, LARGE, STAMP, &STAMP.replace("500", "501")),
            input(SMALL, LARGE, STAMP, &STAMP.replace("frame:0", "frame:1")),
            input(SMALL, 0, STAMP, STAMP),
            input(SMALL - 1, LARGE, STAMP, STAMP),
            input(SMALL, LARGE - 1, STAMP, STAMP),
            input(SMALL, LARGE, STAMP, &"x".repeat(4096)),
        ] {
            assert!(pipes.next().await.is_err());
        }
    }
    #[tokio::test]
    async fn no_duplicate_or_regressing_pts() {
        let stamps = format!("{STAMP}{}", STAMP.replace("frame:0", "frame:1"));
        let mut pipes = input(2 * SMALL, 2 * LARGE, &stamps, &stamps);
        assert_eq!(pipes.next().await.unwrap().unwrap().0, 500);
        assert!(matches!(pipes.next().await, Err(Error::Timing)));
    }
    #[tokio::test]
    async fn stderr_keeps_draining_after_cap() {
        let (mut tx, rx) = tokio::io::duplex(512);
        let writer = tokio::spawn(async move {
            tx.write_all(&vec![1; 256 * 1024]).await.unwrap();
            tx.write_all(b"tail").await.unwrap();
        });
        let tail = tokio::time::timeout(std::time::Duration::from_secs(3), drain(rx))
            .await
            .unwrap()
            .unwrap();
        writer.await.unwrap();
        assert_eq!(tail.len(), 16384);
        assert!(tail.ends_with(b"tail"));
    }
}
