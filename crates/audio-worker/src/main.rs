#![forbid(unsafe_code)]
use audio_worker::{asr::Parakeet, serve, vad::Silero};
use rustix::process::{Signal, getpid, kill_process};
use std::{os::fd::AsFd, os::unix::net::UnixStream, path::PathBuf, process::ExitCode};

const USAGE: &str = "audio-worker --model DIR --vad FILE [--threads N] [--runtime LIBONNXRUNTIME]
Started by theater-core with a connected Unix socket as standard input.";

struct Options {
    model: PathBuf,
    vad: PathBuf,
    threads: i32,
    runtime: PathBuf,
}
fn options() -> Option<Options> {
    let (mut model, mut vad, mut threads, mut runtime) = (None, None, 4, None);
    let mut args = std::env::args_os().skip(1);
    while let Some(name) = args.next() {
        let value = args.next()?;
        match name.to_str()? {
            "--model" => model = Some(value.into()),
            "--vad" => vad = Some(value.into()),
            "--threads" => threads = value.to_str()?.parse().ok()?,
            "--runtime" => runtime = Some(value.into()),
            _ => return None,
        }
    }
    let beside = || {
        Some(
            std::env::current_exe()
                .ok()?
                .with_file_name("libonnxruntime.so"),
        )
    };
    Some(Options {
        model: model?,
        vad: vad?,
        threads: (1..=64).contains(&threads).then_some(threads)?,
        runtime: runtime.or_else(beside)?,
    })
}

fn main() -> ExitCode {
    audio_worker::no_core_dump();
    let Some(o) = options() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let socket = match std::io::stdin().as_fd().try_clone_to_owned() {
        Ok(fd) => UnixStream::from(fd),
        Err(_) => return ExitCode::from(2),
    };
    if socket.peer_addr().is_err() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    // A panic on any thread must not leave a half-working process behind.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        vanish();
    }));
    let end = serve::serve(socket, move || {
        let asr = Parakeet::load(&o.model, o.threads)?;
        let vad = Silero::load(&o.runtime, &o.vad)?;
        Ok((vad, asr))
    });
    match end {
        serve::End::Shutdown => ExitCode::SUCCESS,
        end => {
            eprintln!("audio-worker: {end:?}");
            vanish()
        }
    }
}
/// Ends at once even while a native call is running on another thread.
fn vanish() -> ! {
    let _ = kill_process(getpid(), Signal::KILL);
    std::process::abort()
}
