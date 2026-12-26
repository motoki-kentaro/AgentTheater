//! The worker is a separate program: nothing it says is trusted unchecked.
use super::{Eof, Progress, Speech, Update};
use theater_domain::{Content, Dependency, Event, EventId, MediaMs, Scope};
use theater_ipc::{Positions, Utterance, WINDOW, ceil_ms, floor_ms};

pub(super) struct Check {
    pub scope: Scope,
    track: usize,
    origin: u64,
    /// PCM written so far.
    pub sent: u64,
    pub credit: u64,
    last: Positions,
    /// End of the last utterance. Later ones cannot overlap it.
    spoken: u64,
}
type Checked<T> = Result<T, &'static str>;

impl Check {
    pub fn new(scope: Scope, track: usize, origin: u64) -> Self {
        Self {
            scope,
            track,
            origin,
            sent: origin,
            credit: origin,
            last: Positions {
                received: origin,
                vad: origin,
                open: None,
                recognized: origin,
                watermark: None,
            },
            spoken: origin,
        }
    }

    fn positions(&mut self, p: Positions) -> Checked<Progress> {
        let old = self.last;
        let mark = p.watermark.unwrap_or(self.origin);
        if p.received > self.sent
            || p.received < old.received
            || p.vad > p.received
            || p.vad < old.vad
            || p.recognized > p.vad
            || p.recognized < old.recognized
            || p.open
                .is_some_and(|o| o < self.origin || o >= p.vad || o < mark)
        {
            return Err("inconsistent positions");
        }
        if p.watermark < old.watermark {
            return Err("watermark moved backwards");
        }
        if mark > p.recognized {
            return Err("watermark ahead of recognition");
        }
        self.last = p;
        Ok(Progress {
            samples: p,
            watermark: p.watermark.map(|w| MediaMs(floor_ms(w))),
            examined: MediaMs(floor_ms(p.vad)),
        })
    }
    pub fn progress(&mut self, p: Positions, credit: u64) -> Checked<Update> {
        let out = self.positions(p)?;
        if credit < self.credit || credit > self.sent + WINDOW {
            return Err("invalid credit");
        }
        self.credit = credit;
        Ok(Update::Progress(out))
    }
    pub fn finished(&mut self, p: Positions, end: Option<u64>) -> Checked<Eof> {
        if end != Some(self.sent) || p.received != self.sent || p.vad != self.sent {
            return Err("finished before all PCM was analysed");
        }
        if p.watermark != Some(p.open.unwrap_or(self.sent)).filter(|w| *w > self.origin) {
            return Err("wrong final watermark");
        }
        self.positions(p)?;
        let ms = |s| MediaMs(floor_ms(s));
        Ok(Eof {
            first: ms(self.origin),
            end: MediaMs(ceil_ms(self.sent)),
            // Everything up to the last sample is settled, so the partial millisecond counts.
            watermark: match p.open {
                Some(_) => p.watermark.map(ms),
                None => p.watermark.map(|w| MediaMs(ceil_ms(w))),
            },
            open: p.open.map(ms),
        })
    }
    pub fn speech(&mut self, u: Utterance) -> Checked<Update> {
        if u.from != self.origin
            || u.start < self.spoken
            || u.start >= u.end
            || u.end > u.ready
            || u.ready > self.sent
        {
            return Err("invalid utterance span");
        }
        if self.last.watermark.is_some_and(|w| u.start < w) {
            return Err("utterance behind the watermark");
        }
        let (start, end) = (floor_ms(u.start), ceil_ms(u.end));
        // The model works in 80 ms frames, so the last one may reach past the audio.
        let limit = end + 80;
        if u.text.trim().is_empty()
            || u.tokens.is_empty()
            || u.tokens.len() != u.token_ms.len()
            || !u.token_ms.is_sorted()
            || !u.token_ms.iter().all(|t| (start..=limit).contains(t))
        {
            return Err("invalid utterance content");
        }
        self.spoken = u.end;
        if u.provisional {
            return Ok(Update::Provisional(u));
        }
        let id = format!(
            "{}-a{}-{}-{}",
            self.scope.media.as_str(),
            self.track,
            u.start,
            u.end
        );
        let event = Event {
            id: EventId::new(id).ok_or("invalid event id")?,
            scope: self.scope.clone(),
            dependency: Dependency {
                from: MediaMs(floor_ms(u.from)),
                start: MediaMs(start),
                end: MediaMs(end),
                required_until: MediaMs(ceil_ms(u.ready)),
            },
            complete: true,
            content: Content::Speech {
                text: u.text.clone(),
                provisional: false,
            },
        };
        Ok(Update::Speech(Speech { event, detail: u }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use theater_domain::{Epoch, Generation, MediaId, Observed, Session, SessionId, Track};

    fn check() -> Check {
        let mut c = Check::new(
            Scope {
                media: MediaId::new("m").unwrap(),
                session: SessionId::new("s").unwrap(),
                epoch: Epoch(1),
                generation: Generation(2),
            },
            1,
            1600,
        );
        c.sent = 100_000;
        c
    }
    fn at(vad: u64, open: Option<u64>, watermark: Option<u64>) -> Positions {
        Positions {
            received: 100_000,
            vad,
            open,
            recognized: open.unwrap_or(vad),
            watermark,
        }
    }
    fn said(start: u64, end: u64, ready: u64) -> Utterance {
        Utterance {
            from: 1600,
            start,
            end,
            ready,
            provisional: false,
            text: "音".into(),
            tokens: vec!["音".into()],
            token_ms: vec![ceil_ms(start)],
        }
    }

    #[test]
    fn rejects_untrue_progress() {
        for (p, credit) in [
            (at(100_001, None, None), 0),
            (at(50_000, Some(40_000), Some(40_001)), 0),
            (at(50_000, None, Some(50_001)), 0),
            (at(50_000, Some(50_000), None), 0),
            (at(50_000, None, None), 260_001),
        ] {
            assert!(check().progress(p, credit.max(1600)).is_err(), "{p:?}");
        }
        let mut c = check();
        c.progress(at(50_000, None, Some(45_000)), 200_000).unwrap();
        assert!(c.progress(at(50_000, None, Some(44_999)), 200_000).is_err());
        assert!(c.progress(at(50_000, None, None), 200_000).is_err());
        assert!(c.progress(at(49_999, None, Some(45_000)), 200_000).is_err());
        assert!(c.progress(at(50_000, None, Some(45_000)), 199_999).is_err());
        // An utterance the watermark had already ruled out.
        assert!(c.speech(said(44_999, 48_000, 50_000)).is_err());
        assert!(c.speech(said(45_000, 48_000, 50_000)).is_ok());
        assert!(c.speech(said(47_999, 60_000, 70_000)).is_err());
        assert!(c.finished(at(100_000, None, Some(100_000)), None).is_err());
        assert!(
            c.finished(at(99_999, None, Some(99_999)), Some(100_000))
                .is_err()
        );
        assert!(
            c.finished(at(100_000, Some(90_000), Some(100_000)), Some(100_000))
                .is_err()
        );
    }

    #[test]
    fn rejects_malformed_speech() {
        let good = said(20_000, 30_000, 40_000);
        assert!(check().speech(good.clone()).is_ok());
        let bad = |f: fn(&mut Utterance)| {
            let mut u = good.clone();
            f(&mut u);
            assert!(check().speech(u.clone()).is_err(), "{u:?}");
        };
        bad(|u| u.from = 1601);
        bad(|u| u.start = 1599);
        bad(|u| u.end = u.start);
        bad(|u| u.ready = u.end - 1);
        bad(|u| u.ready = 100_001);
        bad(|u| u.text = " ".into());
        bad(|u| u.token_ms = vec![]);
        bad(|u| u.token_ms = vec![1249]);
        bad(|u| u.token_ms = vec![1956]);
    }

    /// The gate needs the viewer to have seen everything the detector used.
    #[test]
    fn gate_uses_detector_origin_and_closing_silence() {
        let mut c = check();
        let Update::Speech(s) = c.speech(said(20_001, 30_001, 40_001)).unwrap() else {
            panic!()
        };
        let d = s.event.dependency;
        assert_eq!(
            [d.from.0, d.start.0, d.end.0, d.required_until.0],
            [100, 1250, 1876, 2501]
        );
        assert_eq!(s.event.id.as_str(), "m-a1-20001-30001");
        let scope = c.scope.clone();
        let mut session = Session::new(scope.clone());
        let id = s.event.id.clone();
        session.register(s.event).unwrap();
        let mut see = |a, b| {
            session
                .observe(
                    &scope,
                    Observed {
                        start: MediaMs(a),
                        end: MediaMs(b),
                    },
                )
                .unwrap();
            session
                .report(
                    &scope,
                    Track::Audio,
                    theater_domain::Progress::Through(MediaMs(2501)),
                )
                .unwrap();
            session.eligible(&id).is_some()
        };
        assert!(!see(101, 2501));
        assert!(!see(3000, 4000));
        assert!(see(100, 101));
    }
    #[test]
    fn provisional_speech_is_never_an_event() {
        let mut u = said(20_000, 30_000, 40_000);
        u.provisional = true;
        assert!(matches!(check().speech(u), Ok(Update::Provisional(_))));
    }
}
