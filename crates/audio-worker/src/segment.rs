//! Speech spans from detector probabilities. Same rules as `windows(mode=0)` in
//! core/audio/asr.py, but fed one block at a time with absolute positions.
pub const BLOCK: usize = 512;
/// 300 ms added on both sides of speech.
pub const PAD: u64 = 4800;
/// 500 ms without speech settles an utterance.
const SILENCE: u64 = 8000;
/// 20 s of unbroken speech is cut. Both sides of the cut stay provisional.
pub const LONGEST: u64 = 20 * 16_000;
const ENTER: f64 = 0.35;
const LEAVE: f64 = 0.20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub end: u64,
    /// Last sample examined before the span was settled.
    pub ready: u64,
    pub provisional: bool,
}

#[derive(Debug)]
pub struct Segmenter {
    origin: u64,
    at: u64,
    floor: u64,
    start: Option<u64>,
    silence: Option<u64>,
    forced: bool,
}
impl Segmenter {
    pub fn new(origin: u64) -> Self {
        Self {
            origin,
            at: origin,
            floor: origin,
            start: None,
            silence: None,
            forced: false,
        }
    }
    pub fn position(&self) -> u64 {
        self.at
    }
    pub fn open(&self) -> Option<u64> {
        self.start
    }
    /// The earliest sample any later span can contain.
    pub fn settled(&self) -> u64 {
        self.start
            .unwrap_or_else(|| self.floor.max(self.at.saturating_sub(PAD)))
    }
    /// `n` is BLOCK except for the last block of the media.
    pub fn step(&mut self, probability: f32, n: usize) -> Option<Span> {
        let p = f64::from(probability);
        let at = self.at;
        let end = at + n as u64;
        self.at = end;
        if p >= ENTER {
            self.start
                .get_or_insert(self.floor.max(at.saturating_sub(PAD)));
            self.silence = None;
        }
        let start = self.start?;
        if p < LEAVE {
            self.silence.get_or_insert(at);
        }
        let (last, forced) = match self.silence {
            Some(quiet) if end - quiet >= SILENCE => (quiet + PAD, false),
            _ if end - start >= LONGEST => (end, true),
            _ => return None,
        };
        let span = Span {
            start,
            end: last,
            ready: end,
            provisional: forced || self.forced || start == self.origin,
        };
        *self = Self {
            origin: self.origin,
            at: end,
            floor: last,
            start: None,
            silence: None,
            forced,
        };
        Some(span)
    }
    /// End of media. Speech still open there was never settled by silence.
    pub fn finish(&mut self) -> Option<Span> {
        let start = self.start.take()?;
        self.floor = self.at;
        Some(Span {
            start,
            end: self.at,
            ready: self.at,
            provisional: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(origin: u64, blocks: &[(f32, usize)]) -> (Vec<Span>, Segmenter) {
        let mut seg = Segmenter::new(origin);
        let mut out: Vec<Span> = vec![];
        let mut settled = 0;
        for &(p, count) in blocks {
            for _ in 0..count {
                let span = seg.step(p, BLOCK);
                // Nothing may appear behind the position that was already declared settled.
                if let Some(s) = span {
                    assert!(s.start >= settled, "{s:?} {settled}");
                    out.push(s);
                }
                assert!(seg.settled() >= settled);
                settled = seg.settled();
            }
        }
        (out, seg)
    }

    #[test]
    fn padding_silence_and_watermark() {
        let (spans, seg) = run(1000, &[(0., 20), (0.9, 10), (0.1, 16), (0., 4)]);
        let at = |n: u64| 1000 + n * 512;
        assert_eq!(
            spans,
            [Span {
                start: at(20) - PAD,
                end: at(30) + PAD,
                ready: at(46),
                provisional: false
            }]
        );
        assert_eq!(seg.settled(), at(50) - PAD);
    }
    #[test]
    fn hysteresis_keeps_weak_speech_together() {
        // Between the thresholds nothing starts and nothing ends.
        assert!(run(0, &[(0.34, 100)]).0.is_empty());
        let (spans, seg) = run(0, &[(0., 20), (0.36, 1), (0.21, 40)]);
        assert!(spans.is_empty());
        assert_eq!(seg.open(), Some(20 * 512 - PAD));
        // Weak speech does not cancel a silence that has begun.
        let (spans, _) = run(0, &[(0., 20), (0.9, 1), (0.1, 1), (0.3, 15)]);
        assert_eq!(spans.len(), 1);
    }
    #[test]
    fn long_first_and_last_speech_stay_provisional() {
        let (spans, mut seg) = run(0, &[(0.9, 700), (0., 16), (0., 20), (0.9, 5), (0., 16)]);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].end, 625 * 512);
        assert_eq!(spans[1].start, spans[0].end);
        assert_eq!(
            spans.iter().map(|s| s.provisional).collect::<Vec<_>>(),
            [true, true, false]
        );
        assert!(seg.finish().is_none());
        let (_, mut seg) = run(0, &[(0., 20), (0.9, 5)]);
        assert!(seg.finish().unwrap().provisional);
        assert_eq!(seg.settled(), 25 * 512);
    }
}
