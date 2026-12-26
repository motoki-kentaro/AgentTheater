use super::{Error, Result, Selected, Update, images};
use std::time::Instant;
use theater_domain::{Content, Dependency, Event, EventId, MediaMs, Scope};

pub(super) const SMALL: usize = 64 * 36 * 3;
pub(super) struct Detector {
    scope: Scope,
    ticks: u32,
    first: Option<MediaMs>,
    previous: Vec<u8>,
    reference: Vec<u8>,
    anchor: i64,
}
fn mad(a: &[u8], b: &[u8]) -> f64 {
    let total: u32 = a
        .iter()
        .zip(b)
        .map(|(x, y)| u32::from(x.abs_diff(*y)))
        .sum();
    f64::from(total) / (255 * SMALL) as f64
}

impl Detector {
    pub fn new(scope: Scope, ticks: u32) -> Self {
        Self {
            scope,
            ticks,
            first: None,
            previous: vec![],
            reference: vec![],
            anchor: 0,
        }
    }
    pub fn process(&mut self, pts: i64, small: Vec<u8>, big: Vec<u8>) -> Result<Update> {
        let scaled = u128::try_from(pts).map_err(|_| Error::Timing)? * 1000;
        let hz = u128::from(self.ticks);
        let start = MediaMs((scaled / hz).try_into().map_err(|_| Error::Timing)?);
        let end = MediaMs(scaled.div_ceil(hz).try_into().map_err(|_| Error::Timing)?);
        let choice = if self.first.is_none() {
            Some(("initial", 0.))
        } else {
            let diff = mad(&small, &self.previous);
            let change = mad(&small, &self.reference);
            let age = (pts - self.anchor) as f64 / f64::from(self.ticks);
            if diff >= 0.25 {
                Some(("cut", diff))
            } else if age >= 5. {
                Some(("interval", diff))
            } else if age >= 2. && (diff >= 0.15 || change >= 0.14) {
                Some(("visual_change", change))
            } else {
                None
            }
        };
        // Decisions depend transitively on the anchor history since this decode began.
        let from = *self.first.get_or_insert(start);
        let selected = if let Some((reason, score)) = choice {
            let now = Instant::now();
            let jpeg = images::jpeg(&big)?;
            let encoding = now.elapsed();
            self.reference.clone_from(&small);
            self.anchor = pts;
            let id = EventId::new(format!("{}-v-{pts}", self.scope.media.as_str()))
                .ok_or(Error::Timing)?;
            let event = Event {
                id,
                scope: self.scope.clone(),
                complete: true,
                content: Content::Frame { pts },
                dependency: Dependency {
                    from,
                    start,
                    end,
                    required_until: end,
                },
            };
            Some(Selected {
                event,
                reason,
                score,
                jpeg,
                encoding,
            })
        } else {
            None
        };
        self.previous = small;
        Ok(Update {
            scope: self.scope.clone(),
            pts,
            ticks_per_second: self.ticks,
            selected,
            watermark: start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use theater_domain::{
        Epoch, Generation, MediaId, Observed, Progress, Session, SessionId, Track,
    };
    #[test]
    fn selection_history_rounding_and_gate() {
        let scope = Scope {
            media: MediaId::new("m").unwrap(),
            session: SessionId::new("s").unwrap(),
            epoch: Epoch(0),
            generation: Generation(1),
        };
        let mut d = Detector::new(scope.clone(), 30000);
        let mut session = Session::new(scope.clone());
        for (pts, value, expected) in [
            (1, 0, Some("initial")),
            (30001, 42, None),
            (60001, 42, Some("visual_change")),
            (61001, 255, Some("cut")),
            (211001, 255, Some("interval")),
        ] {
            let update = d
                .process(pts, vec![value; SMALL], vec![value; images::LARGE])
                .unwrap();
            assert_eq!(update.selected.as_ref().map(|s| s.reason), expected);
            if let Some(s) = update.selected {
                assert_eq!(s.event.dependency.from, MediaMs(0));
                assert_eq!(
                    s.event.dependency.required_until,
                    MediaMs(update.watermark.0 + 1)
                );
                session.register(s.event).unwrap();
            }
            session
                .report(&scope, Track::Video, Progress::Through(update.watermark))
                .unwrap();
        }
        let id = EventId::new("m-v-61001").unwrap();
        assert!(session.eligible(&id).is_none());
        session
            .observe(
                &scope,
                Observed {
                    start: MediaMs(1000),
                    end: MediaMs(3000),
                },
            )
            .unwrap();
        assert!(session.eligible(&id).is_none());
        session
            .observe(
                &scope,
                Observed {
                    start: MediaMs(0),
                    end: MediaMs(1000),
                },
            )
            .unwrap();
        assert!(session.eligible(&id).is_some());
    }
}
