//! Decides how much analysis the host and the delivery can bear. Plain state with a clock
//! from outside. It never touches playback, and the playback gate does not know about it.
mod host;
mod services;
pub use host::{Probe, Sample, groups};
pub use services::Service;

use services::Services;
use std::{
    fmt,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[default]
    Normal,
    /// Shorter look-ahead.
    Throttled,
    /// Shortest look-ahead, and few pictures of low priority.
    Degraded,
    /// No joint viewing. The film goes on.
    SafeStop,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Cpu,
    Load,
    Memory,
    Temperature,
    Gpu,
    /// A service stopped, and things have not been calm since.
    Service,
    /// Memory or temperature cannot be read.
    Blind,
    /// Analysis falls behind the viewer.
    Behind,
    /// Events pile up.
    Backlog,
    /// Delivery takes long to answer.
    Delivery,
}
impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

/// From which value on a level applies, and below which it ends. For memory the other way.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub throttle: f64,
    pub degrade: f64,
    /// Leaving a level needs this distance from its limit.
    pub back: f64,
}
#[derive(Debug, Clone)]
pub struct Settings {
    pub probe: Probe,
    /// Time between two looks at the host.
    pub every: Duration,
    /// A level rises after its cause lasted this long, and falls by one after there was none
    /// for `down`. Stopping does not wait.
    pub up: Duration,
    pub down: Duration,
    /// The trouble of a stopped service ends once no service changed for this long, whether
    /// it came back or not, and nothing else speaks against it.
    pub settle: Duration,
    /// So many stops within the period count as repeated. Then it takes until they are past.
    pub stops: (usize, Duration),
    /// Busy share of the CPUs and load per CPU.
    pub cpu: Limits,
    pub load: Limits,
    pub gpu: Limits,
    pub celsius: Limits,
    pub celsius_stop: f64,
    pub memory_kib: Limits,
    pub memory_stop_kib: u64,
    /// Seconds.
    pub behind: Limits,
    pub delivery: Limits,
}
impl Settings {
    pub fn new(probe: Probe) -> Self {
        let limits = |throttle, degrade, back| Limits {
            throttle,
            degrade,
            back,
        };
        Self {
            probe,
            every: Duration::from_secs(1),
            up: Duration::from_secs(3),
            down: Duration::from_secs(10),
            settle: Duration::from_secs(60),
            stops: (3, Duration::from_secs(600)),
            cpu: limits(0.85, 0.95, 0.15),
            load: limits(1.25, 2., 0.25),
            gpu: limits(0.9, f64::INFINITY, 0.2),
            celsius: limits(80., 85., 5.),
            celsius_stop: 90.,
            memory_kib: limits(4e6, 3e6, 5e5),
            memory_stop_kib: 2_000_000,
            behind: limits(5., f64::INFINITY, 3.),
            delivery: limits(15., 60., 5.),
        }
    }
    pub fn check(&self) -> bool {
        // With a wider step back a level would never end.
        let rising = |l: &Limits| l.throttle <= l.degrade && l.back >= 0. && l.back < l.throttle;
        !self.every.is_zero()
            && self.stops.0 > 0
            && [&self.cpu, &self.load, &self.gpu, &self.celsius]
                .into_iter()
                .chain([&self.behind, &self.delivery])
                .all(rising)
            && self.celsius.degrade <= self.celsius_stop
            && self.memory_kib.degrade <= self.memory_kib.throttle
            && self.memory_stop_kib as f64 <= self.memory_kib.degrade
            && self.memory_kib.back >= 0.
    }
}
/// What the joint viewing contributes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Workload {
    /// Seconds of playback by which analysis is behind the viewer.
    pub behind: f64,
    /// Too many events or bytes are held.
    pub backlog: bool,
    /// Seconds the batch under way has been waiting for its answer.
    pub waiting: f64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub from: Level,
    pub to: Level,
    /// None when the last cause is gone.
    pub cause: Option<Cause>,
}

pub struct Governor {
    settings: Settings,
    level: Level,
    cause: Option<Cause>,
    services: Services,
    /// Since when the assessment is above, or below, the level.
    above: Option<Instant>,
    below: Option<Instant>,
}
impl Governor {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            level: Level::Normal,
            cause: None,
            services: Services::default(),
            above: None,
            below: None,
        }
    }
    pub fn level(&self) -> Level {
        self.level
    }
    pub fn cause(&self) -> Option<Cause> {
        self.cause
    }
    pub fn services(&self) -> Vec<Service> {
        self.services.list()
    }
    /// The highest level any cause but the services asks for. A cause of the current level or below keeps
    /// asking until it is clear of its limit.
    fn demand(&self, sample: Option<&Sample>, work: &Workload) -> (Level, Option<Cause>) {
        let s = &self.settings;
        let held = self.level;
        let mut worst = (Level::Normal, None);
        let mut ask = |level, cause| {
            if level > worst.0 {
                worst = (level, Some(cause));
            }
        };
        let grade = |x: f64, l: &Limits| {
            let past = |level, limit| x >= if held >= level { limit - l.back } else { limit };
            if past(Level::Degraded, l.degrade) {
                Level::Degraded
            } else if past(Level::Throttled, l.throttle) {
                Level::Throttled
            } else {
                Level::Normal
            }
        };
        // Without a recent look nothing is known.
        let nothing = Sample::default();
        let sample = sample.unwrap_or(&nothing);
        if let Some(m) = sample.memory_kib {
            let l = &s.memory_kib;
            // Less is worse.
            let mirrored = Limits {
                throttle: -l.throttle,
                degrade: -l.degrade,
                back: l.back,
            };
            let stop = s.memory_stop_kib as f64;
            let back = if held == Level::SafeStop { l.back } else { 0. };
            if (m as f64) < stop + back {
                ask(Level::SafeStop, Cause::Memory);
            }
            ask(grade(-(m as f64), &mirrored), Cause::Memory);
        }
        if let Some(t) = sample.celsius {
            let back = if held == Level::SafeStop {
                s.celsius.back
            } else {
                0.
            };
            if t >= s.celsius_stop - back {
                ask(Level::SafeStop, Cause::Temperature);
            }
            ask(grade(t, &s.celsius), Cause::Temperature);
        }
        if sample.memory_kib.is_none() || sample.celsius.is_none() {
            ask(Level::Throttled, Cause::Blind);
        }
        for (x, limits, cause) in [
            (sample.cpu, &s.cpu, Cause::Cpu),
            (sample.load, &s.load, Cause::Load),
            (sample.gpu, &s.gpu, Cause::Gpu),
            (Some(work.behind), &s.behind, Cause::Behind),
            (Some(work.waiting), &s.delivery, Cause::Delivery),
        ] {
            if let Some(x) = x {
                ask(grade(x, limits), cause);
            }
        }
        if work.backlog {
            ask(Level::Throttled, Cause::Backlog);
        }
        worst
    }
    pub fn assess(
        &mut self,
        sample: Option<&Sample>,
        work: &Workload,
        now: Instant,
    ) -> Option<Change> {
        let (mut demand, mut cause) = self.demand(sample, work);
        let (most, window) = self.settings.stops;
        let seen = sample.map(|s| s.services.as_slice());
        self.services.look(seen, most, now);
        if self.services.troubled() {
            let calm = self.settings.settle;
            if demand == Level::Normal && self.services.settled(calm, most, window, now) {
                self.services.accept();
            } else if demand < Level::Degraded {
                (demand, cause) = (Level::Degraded, Some(Cause::Service));
            }
        }
        let from = self.level;
        if demand > from {
            self.below = None;
            let since = *self.above.get_or_insert(now);
            if demand < Level::SafeStop && now.duration_since(since) < self.settings.up {
                return None;
            }
            self.level = demand;
        } else if demand < from {
            self.above = None;
            let since = *self.below.get_or_insert(now);
            if now.duration_since(since) < self.settings.down {
                return None;
            }
            // One step at a time.
            self.level = match from {
                Level::SafeStop => Level::Degraded,
                Level::Degraded => Level::Throttled,
                _ => Level::Normal,
            };
        } else {
            (self.above, self.below) = (None, None);
            self.cause = cause;
            return None;
        }
        (self.above, self.below) = (None, None);
        self.cause = cause;
        Some(Change {
            from,
            to: self.level,
            cause,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calm() -> Sample {
        Sample {
            cpu: Some(0.2),
            load: Some(0.3),
            memory_kib: Some(20_000_000),
            celsius: Some(50.),
            gpu: None,
            services: vec![],
        }
    }
    /// Drives the governor every half second and lists the changes.
    struct Run {
        governor: Governor,
        now: Instant,
        start: Instant,
    }
    impl Run {
        fn new() -> Self {
            let probe = Probe(std::sync::Arc::new(Sample::default));
            let now = Instant::now();
            Self {
                governor: Governor::new(Settings::new(probe)),
                now,
                start: now,
            }
        }
        fn step(&mut self, seconds: f64, s: &Sample, w: &Workload) -> Vec<(f64, Level)> {
            let mut out = vec![];
            for _ in 0..(seconds * 2.) as usize {
                self.now += Duration::from_millis(500);
                if let Some(c) = self.governor.assess(Some(s), w, self.now) {
                    let at = self.now.duration_since(self.start).as_secs_f64();
                    out.push((at, c.to));
                }
            }
            out
        }
    }
    #[test]
    fn levels_rise_after_a_while_and_fall_step_by_step() {
        use Level::*;
        let mut r = Run::new();
        let idle = Workload::default();
        let with = |cpu| Sample {
            cpu: Some(cpu),
            ..calm()
        };
        assert_eq!(r.step(10., &calm(), &idle), []);
        // A short peak changes nothing.
        assert_eq!(r.step(2.5, &with(1.), &idle), []);
        assert_eq!(r.step(1., &calm(), &idle), []);
        assert_eq!(r.step(2.5, &with(1.), &idle), []);
        assert_eq!(r.step(1., &calm(), &idle), []);
        let zero = 17.;
        assert_eq!(r.step(4., &with(0.9), &idle), [(zero + 3.5, Throttled)]);
        assert_eq!(r.step(4., &with(1.), &idle), [(zero + 7.5, Degraded)]);
        // Just below the limit is not clear of it.
        assert_eq!(r.step(60., &with(0.82), &idle), []);
        assert_eq!(r.step(11., &with(0.75), &idle), [(zero + 78.5, Throttled)]);
        assert_eq!(r.step(60., &with(0.75), &idle), []);
        // A single bad look starts the calm time over.
        assert_eq!(r.step(9., &calm(), &idle), []);
        assert_eq!(r.step(0.5, &with(0.9), &idle), []);
        assert_eq!(r.step(10., &calm(), &idle), []);
        assert_eq!(r.step(1., &calm(), &idle).len(), 1);
        assert_eq!((r.governor.level(), r.governor.cause()), (Normal, None));
    }
    #[test]
    fn noise_around_a_limit_does_not_flap() {
        let mut r = Run::new();
        let mut changes = 0;
        for i in 0..1000 {
            let s = Sample {
                cpu: Some(if i % 2 == 0 { 0.8 } else { 0.9 }),
                ..calm()
            };
            changes += r.step(0.5, &s, &Workload::default()).len();
        }
        assert!(changes <= 1, "{changes}");
    }
    #[test]
    fn heat_and_memory_stop_at_once() {
        for (bad, near, cause) in [
            (
                Sample {
                    celsius: Some(90.),
                    ..calm()
                },
                Sample {
                    celsius: Some(86.),
                    ..calm()
                },
                Cause::Temperature,
            ),
            (
                Sample {
                    memory_kib: Some(1_999_999),
                    ..calm()
                },
                Sample {
                    memory_kib: Some(2_400_000),
                    ..calm()
                },
                Cause::Memory,
            ),
        ] {
            let mut r = Run::new();
            let idle = Workload::default();
            assert_eq!(r.step(1., &bad, &idle), [(0.5, Level::SafeStop)]);
            assert_eq!(r.governor.cause(), Some(cause));
            assert_eq!(r.step(60., &near, &idle), []);
            let back: Vec<_> = r.step(40., &calm(), &idle).iter().map(|c| c.1).collect();
            assert_eq!(back, [Level::Degraded, Level::Throttled, Level::Normal]);
        }
    }
    #[test]
    fn every_cause_counts_and_a_missing_gpu_does_not() {
        use Level::*;
        type Edit = fn(&mut Sample, &mut Workload);
        let cases: [(Edit, Level, Option<Cause>); 8] = [
            (|_, _| {}, Normal, None),
            (|s, _| s.load = Some(1.3), Throttled, Some(Cause::Load)),
            (|s, _| s.gpu = Some(1.), Throttled, Some(Cause::Gpu)),
            (|s, _| s.celsius = None, Throttled, Some(Cause::Blind)),
            (|s, _| s.cpu = None, Normal, None),
            (|_, w| w.backlog = true, Throttled, Some(Cause::Backlog)),
            (|_, w| w.behind = 6., Throttled, Some(Cause::Behind)),
            (|_, w| w.waiting = 61., Degraded, Some(Cause::Delivery)),
        ];
        for (edit, level, cause) in cases {
            let (mut s, mut w) = (calm(), Workload::default());
            edit(&mut s, &mut w);
            let mut r = Run::new();
            r.step(10., &s, &w);
            assert_eq!((r.governor.level(), r.governor.cause()), (level, cause));
        }
        // A look that never returns.
        let mut r = Run::new();
        for i in 0..20 {
            let now = r.now + Duration::from_millis(500 * i);
            r.governor.assess(None, &Workload::default(), now);
        }
        assert_eq!(r.governor.cause(), Some(Cause::Blind));
    }
    fn running(runs: &[(&str, Option<u64>)]) -> Sample {
        Sample {
            services: runs.iter().map(|(n, i)| ((*n).into(), *i)).collect(),
            ..calm()
        }
    }
    #[test]
    fn a_stopped_service_counts_until_things_are_calm() {
        use Level::*;
        let idle = Workload::default();
        // Gone for good, or back after ten seconds: the time since the last change counts.
        for back in [None, Some(2)] {
            let mut r = Run::new();
            let first = running(&[("a", Some(1)), ("off", None)]);
            assert_eq!(r.step(100., &first, &idle), []);
            let list = r.governor.services();
            assert!(list[1].absent_at_first && !list[1].troubled && !list[0].absent_at_first);
            let down = running(&[("a", None), ("off", None)]);
            assert_eq!(r.step(10., &down, &idle), [(103.5, Degraded)]);
            assert_eq!(r.governor.cause(), Some(Cause::Service));
            let zero = if back.is_some() { 110.5 } else { 100.5 };
            // The usual steps follow the calm minute.
            let s = running(&[("a", back), ("off", None)]);
            let falls = [(zero + 70., Throttled), (zero + 80.5, Normal)];
            assert_eq!(r.step(200., &s, &idle), falls, "{back:?}");
            let list = r.governor.services();
            assert_eq!((list[0].running, list[0].troubled), (back.is_some(), false));
        }
        // One that starts later is no trouble, and is watched from then on.
        let mut r = Run::new();
        r.step(5., &running(&[("a", None)]), &idle);
        assert_eq!(r.step(100., &running(&[("a", Some(1))]), &idle), []);
        assert_eq!(r.step(5., &running(&[("a", None)]), &idle).len(), 1);
    }
    #[test]
    fn a_stopped_service_stays_a_cause_beside_others() {
        let mut r = Run::new();
        let idle = Workload::default();
        r.step(1., &running(&[("a", Some(1))]), &idle);
        let mut s = running(&[("a", None)]);
        s.cpu = Some(0.9);
        assert_eq!(r.step(300., &s, &idle).len(), 1);
        assert_eq!(r.governor.level(), Level::Degraded);
        // Without a look nobody knows whether it was calm.
        for _ in 0..200 {
            r.now += Duration::from_millis(500);
            r.governor.assess(None, &idle, r.now);
        }
        s.cpu = Some(0.1);
        assert_eq!(r.step(59., &s, &idle), []);
        assert_eq!(r.step(30., &s, &idle).len(), 2);
    }
    #[test]
    fn a_service_that_keeps_stopping_keeps_the_level() {
        let idle = Workload::default();
        // Restarts faster than one look, and stops that are longer apart than the calm time.
        for period in [1., 20., 90., 150.] {
            let mut r = Run::new();
            r.step(1., &running(&[("a", Some(0))]), &idle);
            let mut changes = vec![];
            for n in 1..=(3000. / period) as u64 {
                changes.extend(r.step(period, &running(&[("a", Some(n))]), &idle));
            }
            assert_eq!(r.governor.level(), Level::Degraded, "{period}");
            // At most one recovery, before the stops count as repeated.
            assert!(changes.len() <= 7, "{period} {changes:?}");
            let last = running(&[("a", Some(9999))]);
            assert_eq!(r.step(300., &last, &idle), [], "{period}");
            r.step(400., &last, &idle);
            assert_eq!(r.governor.level(), Level::Normal, "{period}");
        }
    }
    #[test]
    fn settings_are_ordered() {
        let good = Settings::new(Probe(std::sync::Arc::new(Sample::default)));
        assert!(good.check());
        for f in [
            (|s| s.celsius_stop = 80.) as fn(&mut Settings),
            |s| s.memory_stop_kib = 9_000_000,
            |s| s.every = Duration::ZERO,
            |s| s.cpu.degrade = 0.1,
            |s| s.delivery.back = s.delivery.throttle,
        ] {
            let mut s = good.clone();
            f(&mut s);
            assert!(!s.check());
        }
    }
}
