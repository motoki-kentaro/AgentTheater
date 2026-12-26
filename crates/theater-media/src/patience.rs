//! Tells a decoder that is slow on a busy host from one that is stuck.
use std::{fs, time::Duration};
use tokio::time::timeout;

/// Periods granted while the process is still getting somewhere.
pub const PERIODS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Late {
    /// It neither ran nor wanted to run.
    Stuck,
    /// It worked, or waited for a CPU or a disk, all the time that could be allowed.
    Slow,
}
struct Usage {
    ticks: u64,
    state: char,
}
impl Usage {
    /// None when the process is gone.
    fn of(pid: u32) -> Option<Self> {
        Self::parse(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }
    fn parse(line: &str) -> Option<Self> {
        // The name in parentheses may contain anything.
        let mut fields = line.rsplit_once(") ")?.1.split(' ');
        let state = fields.next()?.chars().next()?;
        let user: u64 = fields.nth(10)?.parse().ok()?;
        let system: u64 = fields.next()?.parse().ok()?;
        Some(Self {
            ticks: user + system,
            state,
        })
    }
    fn alive(&self, before: &Option<Self>) -> bool {
        matches!(self.state, 'R' | 'D') || before.as_ref().is_some_and(|b| self.ticks > b.ticks)
    }
}

/// Waits for `f`, which process `pid` has to bring about. One period without any sign of work
/// is enough to give up. The total stays limited in any case.
pub(crate) async fn patient<F: Future>(
    period: Duration,
    pid: u32,
    f: F,
) -> Result<F::Output, Late> {
    tokio::pin!(f);
    let mut before = Usage::of(pid);
    for _ in 0..PERIODS {
        if let Ok(done) = timeout(period, &mut f).await {
            return Ok(done);
        }
        let now = Usage::of(pid);
        if !now.as_ref().is_some_and(|n| n.alive(&before)) {
            return Err(Late::Stuck);
        }
        before = now;
    }
    Err(Late::Slow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn stat_is_read_behind_the_name() {
        let line = "42 (a) R b) S 1 42 42 0 -1 4 5 6 7 8 90 10 0 0 30 10 1 0 5";
        let u = Usage::parse(line).unwrap();
        assert_eq!((u.ticks, u.state), (100, 'S'));
        assert!(Usage::parse("").is_none());
    }
    #[tokio::test]
    async fn busy_is_slow_and_idle_is_stuck() {
        let period = Duration::from_millis(150);
        for (script, late, periods) in [
            ("exec sleep 9", Late::Stuck, 1),
            ("while :; do :; done", Late::Slow, PERIODS),
        ] {
            let mut child = Command::new("nice")
                .args(["sh", "-c", script])
                .spawn()
                .unwrap();
            // Starting counts as work.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let now = std::time::Instant::now();
            let result = patient(period, child.id(), std::future::pending::<()>()).await;
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(result, Err(late), "{script}");
            assert!(now.elapsed() >= period * periods);
            assert!(
                now.elapsed() < period * (periods + 1),
                "{:?}",
                now.elapsed()
            );
        }
        assert_eq!(patient(period, 1, async { 7 }).await, Ok(7));
    }
}
