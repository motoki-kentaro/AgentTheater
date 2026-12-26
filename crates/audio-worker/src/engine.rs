//! Speech state of one analysis on top of models that outlive it.
use crate::{
    Failure, Result,
    segment::{BLOCK, PAD, Segmenter, Span},
};
use std::collections::VecDeque;
use theater_ipc::{Positions, RATE, Utterance};

pub trait Vad {
    /// Forget the previous audio. Does not reload the model.
    fn reset(&mut self);
    /// Speech probability of up to BLOCK samples that follow the previous ones.
    fn probability(&mut self, block: &[f32]) -> Result<f32>;
}
pub trait Asr {
    fn recognize(&mut self, samples: &[f32]) -> Result<Text>;
}
pub struct Text {
    pub text: String,
    pub tokens: Vec<String>,
    /// Token times relative to the first sample.
    pub seconds: Vec<f32>,
}

pub struct Engine<V, A> {
    vad: V,
    asr: A,
    segments: Segmenter,
    origin: u64,
    /// Less than one block, waiting for the next PCM.
    partial: Vec<f32>,
    /// Audio a present or later utterance may still need, ending at the VAD position.
    kept: VecDeque<f32>,
    received: u64,
}
impl<V: Vad, A: Asr> Engine<V, A> {
    pub fn new(vad: V, asr: A) -> Self {
        Self {
            vad,
            asr,
            segments: Segmenter::new(0),
            origin: 0,
            partial: vec![],
            kept: VecDeque::new(),
            received: 0,
        }
    }
    pub fn start(&mut self, origin: u64) {
        self.vad.reset();
        self.segments = Segmenter::new(origin);
        self.origin = origin;
        self.partial.clear();
        self.kept.clear();
        self.received = origin;
    }
    /// Samples handed over so far. `positions` reports the same value as received.
    pub fn received(&self) -> u64 {
        self.received
    }
    pub fn kept(&self) -> usize {
        self.kept.len() + self.partial.len()
    }
    pub fn positions(&self) -> Positions {
        let (vad, open) = (self.segments.position(), self.segments.open());
        Positions {
            received: self.received,
            vad,
            open,
            recognized: self.segments.settled(),
            watermark: Some(self.segments.settled()).filter(|w| *w > self.origin),
        }
    }
    /// Input sizes are arbitrary: a chunk border has no meaning for speech.
    pub fn push(&mut self, samples: &[f32], out: &mut impl FnMut(Utterance)) -> Result<()> {
        self.received += samples.len() as u64;
        self.partial.extend_from_slice(samples);
        let pending = std::mem::take(&mut self.partial);
        let (blocks, rest) = pending.as_chunks::<BLOCK>();
        for block in blocks {
            self.block(block, out)?;
        }
        self.partial.extend_from_slice(rest);
        Ok(())
    }
    /// Normal end of media only.
    pub fn finish(&mut self, out: &mut impl FnMut(Utterance)) -> Result<Positions> {
        let rest = std::mem::take(&mut self.partial);
        if !rest.is_empty() {
            self.block(&rest, out)?;
        }
        let end = self.segments.position();
        let open = self.segments.open();
        if let Some(span) = self.segments.finish() {
            self.recognize(span, out)?;
        }
        Ok(Positions {
            received: self.received,
            vad: end,
            open,
            recognized: end,
            // Speech cut off by the end keeps its place until the core decides about it.
            watermark: Some(open.unwrap_or(end)).filter(|w| *w > self.origin),
        })
    }

    fn block(&mut self, block: &[f32], out: &mut impl FnMut(Utterance)) -> Result<()> {
        let p = self.vad.probability(block)?;
        if !(0. ..=1.).contains(&p) {
            return Err(Failure("VAD probability out of range".into()));
        }
        self.kept.extend(block);
        if let Some(span) = self.segments.step(p, block.len()) {
            self.recognize(span, out)?;
        }
        let need = self.segments.position() - self.segments.settled();
        debug_assert!(self.segments.open().is_some() || need <= PAD);
        self.kept.drain(..self.kept.len() - need as usize);
        Ok(())
    }
    fn recognize(&mut self, span: Span, out: &mut impl FnMut(Utterance)) -> Result<()> {
        let base = span.ready - self.kept.len() as u64;
        let range = (span.start - base) as usize..(span.end - base) as usize;
        let audio = &self.kept.make_contiguous()[range];
        let r = self.asr.recognize(audio)?;
        let text = r.text.trim();
        if text.is_empty() {
            return Ok(());
        }
        let limit = audio.len() as f64 / RATE as f64 + 0.08;
        let token_ms: Vec<u64> = r
            .seconds
            .iter()
            .map(|&s| {
                let ms = span.start as f64 / 16. + 1000. * f64::from(s);
                ms.round_ties_even() as u64
            })
            .collect();
        if r.seconds.is_empty()
            || r.seconds.len() != r.tokens.len()
            || !r.seconds.is_sorted()
            || !r
                .seconds
                .iter()
                .all(|&s| (0. ..limit).contains(&f64::from(s)))
        {
            return Err(Failure("invalid ASR alignment".into()));
        }
        out(Utterance {
            from: self.origin,
            start: span.start,
            end: span.end,
            ready: span.ready,
            provisional: span.provisional,
            text: text.into(),
            tokens: r.tokens,
            token_ms,
        });
        Ok(())
    }
}
