use super::{
    Backend, Config, Eof, Error, MediaMs, OUTPUT_CAPACITY, Report, Result, Scope, Stream, Update,
    detector::Detector,
    pipes::{self, Pipes},
};
use crate::patience::patient;
use command_fds::{CommandFdExt, FdMapping};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use std::{
    fs::File,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    net::unix::pipe,
    sync::{mpsc, watch},
    time::timeout,
};

struct Timing {
    index: u64,
    ticks: u32,
    count: Option<u64>,
}
impl Timing {
    fn parse(video: &Value) -> Result<Self> {
        let ticks = video["time_base"]
            .as_str()
            .and_then(|s| s.strip_prefix("1/"))
            .and_then(|s| s.parse().ok())
            .filter(|&v| v > 0)
            .ok_or(Error::Timing)?;
        let index = video["index"].as_u64().ok_or(Error::Timing)?;
        let count = video["nb_frames"].as_str().and_then(|s| s.parse().ok());
        Ok(Self {
            index,
            ticks,
            count,
        })
    }
}
fn graph(index: u64, gpu: bool) -> String {
    let scale = |w, h, fd| {
        let base = if gpu {
            format!("scale_vaapi=w={w}:h={h}:format=nv12,hwdownload,format=nv12")
        } else {
            format!("scale={w}:{h}:flags=bilinear")
        };
        format!(
            r"{base},setsar=1,format=rgb24,metadata=add:key=r3:value=1,metadata=print:key=r3:direct=1:file='pipe\:{fd}'"
        )
    };
    format!(
        "[0:{index}]split=2[a][b];[a]{}[s];[b]{}[l]",
        scale(64, 36, 3),
        scale(640, 360, 5)
    )
}
fn spawn(file: File, timing: &Timing, config: &Config) -> Result<(tokio::process::Child, Pipes)> {
    let gpu = matches!(config.backend, Backend::Vaapi);
    let (p, a) = pipe::pipe()?;
    let (h, high) = pipe::pipe()?;
    let (q, b) = pipe::pipe()?;
    let mut cmd = Command::new("nice");
    cmd.args([
        "-n",
        "10",
        "ffmpeg",
        "-nostdin",
        "-xerror",
        "-hide_banner",
        "-nostats",
        "-v",
        "info",
        "-threads",
        "2",
        "-filter_complex_threads",
        "1",
        "-copyts",
    ]);
    if gpu {
        cmd.args(["-hwaccel", "vaapi", "-hwaccel_device"]);
        cmd.arg(&config.device);
        cmd.args(["-hwaccel_output_format", "vaapi"]);
    }
    let ms = config.start.0;
    // Accurate input seeking with -copyts can add container start_time a second time.
    // Decode from the preceding keyframe and reject preroll by actual PTS below.
    if ms > 0 {
        cmd.args([
            "-noaccurate_seek",
            "-seek_timestamp",
            "1",
            "-ss",
            &format!("{}.{:03}", ms / 1000, ms % 1000),
        ]);
    }
    cmd.args([
        "-protocol_whitelist",
        "fd",
        "-format_whitelist",
        "mov,mp4,m4a,3gp,3g2,mj2",
        "-fd",
        "0",
        "-i",
        "fd:",
        "-filter_complex",
        &graph(timing.index, gpu),
    ]);
    for (label, fd) in [("[s]", "pipe:1"), ("[l]", "pipe:4")] {
        cmd.args([
            "-map",
            label,
            "-an",
            "-sn",
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-flush_packets",
            "1",
            "-f",
            "rawvideo",
            fd,
        ]);
    }
    cmd.stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    cmd.fd_mappings(vec![
        FdMapping {
            parent_fd: p.into_blocking_fd()?,
            child_fd: 3,
        },
        FdMapping {
            parent_fd: h.into_blocking_fd()?,
            child_fd: 4,
        },
        FdMapping {
            parent_fd: q.into_blocking_fd()?,
            child_fd: 5,
        },
    ])
    .map_err(std::io::Error::other)?;
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()?;
    let pipes = Pipes::new(child.stdout.take().unwrap(), high, a, b);
    Ok((child, pipes))
}

async fn analyze(
    pipes: &mut Pipes,
    scope: Scope,
    timing: Timing,
    config: &Config,
    mut limit: watch::Receiver<MediaMs>,
    tx: &mpsc::Sender<Update>,
    pid: u32,
) -> Result<Eof> {
    let mut detector = Detector::new(scope, timing.ticks);
    let mut frames = 0;
    let mut last = None;
    let mut preroll = false;
    let hz = u128::from(timing.ticks);
    while let Some((pts, small, big)) = patient(config.stall, pid, pipes.next()).await?? {
        let scaled = pts as u128 * 1000;
        if scaled < u128::from(config.start.0) * hz {
            preroll = true;
            continue;
        }
        let required = MediaMs(scaled.div_ceil(hz).try_into().map_err(|_| Error::Timing)?);
        limit
            .wait_for(|t| *t >= required)
            .await
            .map_err(|_| Error::Cancelled)?;
        let permit = tx.reserve().await.map_err(|_| Error::Cancelled)?;
        let (state, update) = tokio::task::spawn_blocking(move || {
            let update = detector.process(pts, small, big);
            (detector, update)
        })
        .await?;
        detector = state;
        permit.send(update?);
        frames += 1;
        last = Some(required);
    }
    if config.start.0 == 0 && timing.count.is_some_and(|n| n != frames) {
        return Err(Error::Truncated);
    }
    Ok(Eof {
        frames,
        // Started after the last frame: a normal end without any frame.
        watermark: last
            .or(preroll.then_some(config.start))
            .ok_or(Error::Timing)?,
    })
}

pub(super) fn launch(file: File, video: Value, scope: Scope, config: Config) -> Result<Stream> {
    let timing = Timing::parse(&video)?;
    let (mut child, mut pipes) = spawn(file, &timing, &config)?;
    let pid = child.id().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (limit, window) = watch::channel(config.through);
    let (cancel, mut stop) = watch::channel(false);
    let (tx, updates) = mpsc::channel(OUTPUT_CAPACITY);
    let task = tokio::spawn(async move {
        let mut log = tokio::spawn(pipes::drain(stderr));
        let mut outcome = tokio::select! {
            biased;
            _=stop.changed()=>Err(Error::Cancelled),
            _=tx.closed()=>Err(Error::Cancelled),
            result=analyze(&mut pipes,scope.clone(),timing,&config,window,&tx,pid)=>result,
        };
        pipes.close().await;
        let status = if outcome.is_ok() || matches!(outcome, Err(Error::Timing | Error::Truncated))
        {
            tokio::select! {
                _=stop.changed()=>{outcome=Err(Error::Cancelled);None}
                result=timeout(config.stall,child.wait())=>match result{
                    Ok(status)=>Some(status),
                    Err(_)=>{outcome=Err(Error::Timeout);None}
                }
            }
        } else {
            None
        };
        match status {
            Some(Ok(code)) if !code.success() => outcome = Err(Error::Exit(code)),
            Some(Err(e)) => outcome = Err(Error::Io(e)),
            None => {
                let _ = kill_process_group(Pid::from_raw(pid as i32).unwrap(), Signal::KILL);
                let _ = child.start_kill();
                if let Err(e) = child.wait().await {
                    outcome = Err(Error::Io(e));
                }
            }
            _ => {}
        }
        let stderr_tail = match timeout(Duration::from_secs(2), &mut log).await {
            Ok(Ok(Ok(bytes))) => bytes,
            _ => {
                log.abort();
                if outcome.is_ok() {
                    outcome = Err(Error::Truncated)
                }
                vec![]
            }
        };
        Report {
            scope,
            outcome,
            stderr_tail,
        }
    });
    Ok(Stream {
        updates,
        limit,
        cancel,
        task,
        pid,
    })
}
