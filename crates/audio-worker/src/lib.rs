//! Resident Japanese speech perception. Native libraries stay inside this process.
#![forbid(unsafe_code)]
pub mod asr;
pub mod engine;
pub mod segment;
pub mod serve;
pub mod vad;

/// A crash must close the connection at once. Writing out several hundred MB of models
/// would delay that by seconds and leave viewed audio on disk.
pub fn no_core_dump() {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};
    let _ = set_dumpable_behavior(DumpableBehavior::NotDumpable);
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Failure(pub String);
pub type Result<T> = std::result::Result<T, Failure>;
pub fn fail<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> Failure {
    move |e| Failure(format!("{what}: {e}"))
}
