//! Silero v6 through ONNX Runtime. The only module that touches `ort`.
use crate::{Result, engine::Vad, fail, segment::BLOCK};
use ort::{session::Session, value::Tensor};
use std::path::Path;

const CONTEXT: usize = 64;
const STATE: usize = 128;

pub struct Silero {
    session: Session,
    h: Vec<f32>,
    c: Vec<f32>,
    input: Vec<f32>,
}
impl Silero {
    /// `runtime` must be the library sherpa-onnx is linked to, so that only one is loaded.
    pub fn load(runtime: &Path, model: &Path) -> Result<Self> {
        let env = ort::init_from(runtime)
            .map_err(fail("ONNX Runtime"))?
            .with_telemetry(false)
            .build()
            .map_err(fail("ONNX Runtime"))?;
        let session = Session::builder(&env)
            .map_err(fail("VAD"))?
            .with_intra_threads(1)
            .map_err(fail("VAD"))?
            .with_inter_threads(1)
            .map_err(fail("VAD"))?
            .commit_from_file(model)
            .map_err(fail("VAD model"))?;
        let mut vad = Self {
            session,
            h: vec![],
            c: vec![],
            input: vec![],
        };
        vad.reset();
        // Run once so that a wrong model fails while loading, not during a viewing.
        vad.probability(&[0.; BLOCK])?;
        vad.reset();
        Ok(vad)
    }
}
impl Vad for Silero {
    fn reset(&mut self) {
        self.h = vec![0.; STATE];
        self.c = vec![0.; STATE];
        self.input = vec![0.; CONTEXT + BLOCK];
    }
    fn probability(&mut self, block: &[f32]) -> Result<f32> {
        self.input[CONTEXT..].fill(0.);
        self.input[CONTEXT..CONTEXT + block.len()].copy_from_slice(block);
        let state = |x: &Vec<f32>| Tensor::from_array(([1usize, 1, STATE], x.clone()));
        let input = Tensor::from_array(([1usize, CONTEXT + BLOCK], self.input.clone()));
        let out = self
            .session
            .run(ort::inputs![
                "input" => input.map_err(fail("VAD input"))?,
                "h" => state(&self.h).map_err(fail("VAD state"))?,
                "c" => state(&self.c).map_err(fail("VAD state"))?,
            ])
            .map_err(fail("VAD"))?;
        let take = |i: usize, len: usize| -> Result<Vec<f32>> {
            let (_, data) = out[i]
                .try_extract_tensor::<f32>()
                .map_err(fail("VAD output"))?;
            if data.len() != len || !data.iter().all(|x| x.is_finite()) {
                return Err(fail("VAD output")("unexpected shape or value"));
            }
            Ok(data.to_vec())
        };
        let p = take(0, 1)?[0];
        let (h, c) = (take(1, STATE)?, take(2, STATE)?);
        drop(out);
        (self.h, self.c) = (h, c);
        self.input.copy_within(BLOCK.., 0);
        Ok(p)
    }
}
