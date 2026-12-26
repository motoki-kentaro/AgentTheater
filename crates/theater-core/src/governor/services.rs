//! Watches services of the host for unexpected stops. Never touches them.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// What is known about one service, for diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    pub running: bool,
    /// It was not running when this program began, which is no trouble.
    pub absent_at_first: bool,
    /// It stopped or was replaced, and things have not been calm since.
    pub troubled: bool,
    /// Latest stops, at most as many as count as repeated.
    pub stops: usize,
}
struct Watch {
    name: String,
    /// Differs between two runs of the same service. None while it does not run.
    instance: Option<u64>,
    absent_at_first: bool,
    /// The last change, or the last moment without a look.
    since: Instant,
    stops: VecDeque<Instant>,
    troubled: bool,
}
#[derive(Default)]
pub(super) struct Services(Vec<Watch>);
impl Services {
    /// `most` stops are remembered.
    pub fn look(&mut self, seen: Option<&[(String, Option<u64>)]>, most: usize, now: Instant) {
        let Some(seen) = seen else {
            // Nobody saw whether they were stable.
            self.0.iter_mut().for_each(|w| w.since = now);
            return;
        };
        for (name, instance) in seen {
            let Some(w) = self.0.iter_mut().find(|w| w.name == *name) else {
                self.0.push(Watch {
                    name: name.clone(),
                    instance: *instance,
                    absent_at_first: instance.is_none(),
                    since: now,
                    stops: VecDeque::new(),
                    troubled: false,
                });
                continue;
            };
            if w.instance == *instance {
                continue;
            }
            // Another instance means that it stopped in between.
            if w.instance.is_some() {
                w.troubled = true;
                w.stops.push_back(now);
                if w.stops.len() > most {
                    w.stops.pop_front();
                }
            }
            (w.instance, w.since) = (*instance, now);
        }
    }
    pub fn troubled(&self) -> bool {
        self.0.iter().any(|w| w.troubled)
    }
    /// All of them, running or not, are the same for `calm`, and none stopped `most` times
    /// within `window`.
    pub fn settled(&self, calm: Duration, most: usize, window: Duration, now: Instant) -> bool {
        self.0.iter().filter(|w| w.troubled).all(|w| {
            let repeated = w.stops.len() >= most
                && w.stops
                    .front()
                    .is_some_and(|t| now.duration_since(*t) < window);
            now.duration_since(w.since) >= calm && !repeated
        })
    }
    /// The present state is the normal one from now on.
    pub fn accept(&mut self) {
        self.0.iter_mut().for_each(|w| w.troubled = false);
    }
    pub fn list(&self) -> Vec<Service> {
        let of = |w: &Watch| Service {
            name: w.name.clone(),
            running: w.instance.is_some(),
            absent_at_first: w.absent_at_first,
            troubled: w.troubled,
            stops: w.stops.len(),
        };
        self.0.iter().map(of).collect()
    }
}
