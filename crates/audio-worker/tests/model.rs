//! The real worker program with real models. Not part of a normal test run:
//!   AT_ASR=MODEL_DIR AT_VAD=silero_vad_v6.onnx \
//!     cargo test --release -p audio-worker --test model -- --ignored --nocapture
use std::{
    io::Read,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use theater_core::audio::Settings;

fn var(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("{name} is not set"))
        .into()
}
fn settings(threads: u32) -> Settings {
    let args = [
        "--model".into(),
        var("AT_ASR").into(),
        "--vad".into(),
        var("AT_VAD").into(),
        "--threads".into(),
        threads.to_string().into(),
    ];
    Settings::new(env!("CARGO_BIN_EXE_audio-worker").into(), args.to_vec())
}

/// The core may disappear at any time. Nothing may stay behind.
#[test]
#[ignore = "needs models"]
fn orphan_ends_itself() {
    for wait in [300, 1500] {
        let s = settings(2);
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let mut child = Command::new(&s.program)
            .args(&s.args)
            .stdin(OwnedFd::from(theirs))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let hello = theater_ipc::Command::Hello {
            version: theater_ipc::VERSION,
        };
        std::io::Write::write_all(&mut ours, &hello.encode().unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(wait));
        assert!(child.try_wait().unwrap().is_none());
        ours.set_nonblocking(true).unwrap();
        let _ = ours.read(&mut [0; 16]);
        let now = Instant::now();
        drop(ours);
        child.wait().unwrap();
        println!("orphan gone after {:?} while loading", now.elapsed());
        assert!(now.elapsed() < Duration::from_secs(1));
    }
}
