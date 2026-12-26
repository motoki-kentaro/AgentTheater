#![forbid(unsafe_code)]
use rustix::fs::{FlockOperation, OFlags, flock};
use std::{
    env,
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::ExitCode,
    time::Duration,
};
use theater_core::{
    audio,
    config::{self, Config},
    delivery::{self, Journal, Live, MuseAdapter},
    governor, joint,
};
use theater_media::Library;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
type Failure = Box<dyn std::error::Error>;

/// The settings of joint viewing. None for the player alone.
fn joint_settings(c: &Config) -> Result<Option<joint::Settings>, Failure> {
    let Some(j) = &c.joint else {
        return Ok(None);
    };
    let worker = env::current_exe()?.with_file_name("audio-worker");
    if !worker.is_file() {
        return Err(format!("audio-worker not found at {}", worker.display()).into());
    }
    let args = vec![
        "--model".into(),
        j.asr_model_dir.clone().into(),
        "--vad".into(),
        j.vad_model.clone().into(),
        "--threads".into(),
        j.asr_threads.to_string().into(),
    ];
    let mut services = vec![];
    for name in &c.watch_services {
        let (groups, runs) = governor::groups(name);
        if !runs {
            eprintln!("warning: governor.watch_services: {name}: not running now");
        }
        services.extend(groups);
    }
    let mut settings = joint::Settings::new(audio::Settings::new(worker, args));
    settings.device = c.gpu.clone();
    settings.governor = governor::Settings::new(governor::Probe::host(&services, &c.gpu));
    Ok(Some(settings))
}
/// One process per state directory, for as long as the file is held.
fn lock(state: &Path) -> Result<File, Failure> {
    let path = state.join("player.lock");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(&path)
        .map_err(|e| format!("state_dir: {}: {e}", path.display()))?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)
        .map_err(|_| format!("{} is busy: already running", path.display()))?;
    Ok(file)
}
/// Not before the lock: whatever is still open in there belongs to a dead process.
fn live(program: &Path, state: &Path) -> Result<Live, Failure> {
    let dir = state.join("muse");
    config::make_own(&dir)?;
    let path = dir.join("muse.journal");
    let fresh = !path.try_exists()?;
    let failed = |e| format!("delivery journal {}: {e}", path.display());
    let journal = Journal::open(&dir, "muse").map_err(failed)?;
    if fresh {
        eprintln!("new delivery journal: {}", path.display());
    }
    let outbox = dir.join("outbox");
    let shown = outbox.display().to_string();
    let adapter = MuseAdapter::new(program.into(), outbox).map_err(|e| format!("{shown}: {e}"))?;
    Ok(Live::new(adapter, journal))
}

#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}
async fn run() -> Result<(), Failure> {
    let Some(file) = config::file(env::args_os().skip(1), &env::current_exe()?)? else {
        println!("{}", config::USAGE);
        return Ok(());
    };
    let config = Config::read(&file)?;
    for note in config.check()? {
        eprintln!("warning: {note}");
    }
    let library = Library::new(&config.media_dir).map_err(|_| {
        let dir = config.media_dir.display();
        format!(
            "media_dir: {dir}: not a readable directory, or there is a symbolic link in its path"
        )
    })?;
    let joint = joint_settings(&config)?;
    config::make_state(&config.state_dir)?;
    // Where it really is, whatever links lead there.
    let state = config.state_dir.canonicalize()?;
    let _lock = lock(&state)?;
    eprintln!("state: {}", state.display());
    let live = match &config.muse {
        Some(program) => Some(live(program, &state)?),
        None => None,
    };
    let listener = TcpListener::bind((config.address, config.port))
        .await
        .map_err(|e| format!("server: {}:{}: {e}", config.address, config.port))?;
    let host = listener.local_addr()?.to_string();
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let (done, wait) = tokio::sync::oneshot::channel();
    let (router, theater) = match joint {
        Some(settings) => {
            let delivery = delivery::Settings {
                live,
                ..delivery::Settings::default()
            };
            let made =
                theater_core::router_with_delivery(library, host.clone(), settings, delivery)?;
            (made.0, Some(made.1))
        }
        None => (theater_core::router(library, host.clone()), None),
    };
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        let _ = wait.await;
    });
    println!("http://{host}");
    let mut serving = tokio::spawn(async move { server.await });
    tokio::select! {
        result = &mut serving => { result??; return Ok(()) },
        _ = term.recv() => {},
        _ = interrupt.recv() => {},
    }
    if let Some(theater) = theater {
        // Without the answer under way its target would stay closed. A second signal does
        // not wait for it.
        tokio::select! {
            _ = theater.quit() => {},
            _ = term.recv() => {},
            _ = interrupt.recv() => {},
        }
    }
    let _ = done.send(());
    if let Ok(result) = tokio::time::timeout(Duration::from_secs(3), &mut serving).await {
        result??;
    } else {
        serving.abort();
    }
    Ok(())
}
