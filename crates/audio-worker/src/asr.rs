//! Japanese Parakeet CTC through sherpa-onnx.
use crate::{
    Failure, Result,
    engine::{Asr, Text},
};
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig};
use std::path::Path;

pub struct Parakeet(OfflineRecognizer);
impl Parakeet {
    pub fn load(model: &Path, threads: i32) -> Result<Self> {
        // The native loader may end the process on a missing file, so check first.
        for name in ["model.int8.onnx", "model.int8.weights", "tokens.txt"] {
            if !std::fs::metadata(model.join(name)).is_ok_and(|m| m.is_file() && m.len() > 0) {
                return Err(Failure(format!("missing ASR asset {name}")));
            }
        }
        let file = |name: &str| model.join(name).to_str().map(str::to_owned);
        let mut c = OfflineRecognizerConfig::default();
        c.model_config.nemo_ctc.model = file("model.int8.onnx");
        c.model_config.tokens = file("tokens.txt");
        c.model_config.num_threads = threads;
        c.model_config.provider = Some("cpu".into());
        c.decoding_method = Some("greedy_search".into());
        OfflineRecognizer::create(&c)
            .map(Self)
            .ok_or_else(|| Failure("ASR model rejected".into()))
    }
}
impl Asr for Parakeet {
    fn recognize(&mut self, samples: &[f32]) -> Result<Text> {
        let stream = self.0.create_stream();
        stream.accept_waveform(16_000, samples);
        self.0.decode(&stream);
        let r = stream
            .get_result()
            .ok_or_else(|| Failure("ASR returned no result".into()))?;
        Ok(Text {
            text: r.text,
            tokens: r.tokens,
            seconds: r.timestamps.unwrap_or_default(),
        })
    }
}
