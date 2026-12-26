use super::{Error::Unsupported, File, Result, Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

/// Public metadata, the video stream and all audio streams in file order.
pub async fn probe(file: File) -> Result<(Value, Value, Vec<Value>)> {
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_entries",
            "format=format_name,duration:stream=index,time_base,start_pts,duration_ts,nb_frames,codec_type,codec_name,width,height,duration",
            "-protocol_whitelist",
            "fd",
            "-format_whitelist",
            "mov,mp4,m4a,3gp,3g2,mj2",
            "-fd",
            "0",
            "-i",
            "fd:",
        ])
        .stdin(file)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Unsupported)?;
    let mut data = Vec::new();
    let mut output = child.stdout.take().ok_or(Unsupported)?.take(262145);
    let status = timeout(Duration::from_secs(6), async {
        output.read_to_end(&mut data).await?;
        if data.len() > 262144 {
            child.start_kill()?;
        }
        child.wait().await
    })
    .await
    .map_err(|_| Unsupported)?
    .map_err(|_| Unsupported)?;
    if !status.success() || data.len() > 262144 {
        return Err(Unsupported);
    }
    let info: Value = serde_json::from_slice(&data).map_err(|_| Unsupported)?;
    let fmt = &info["format"];
    if !fmt["format_name"]
        .as_str()
        .is_some_and(|names| names.split(',').any(|n| matches!(n, "mov" | "mp4")))
    {
        return Err(Unsupported);
    }
    let streams = info["streams"].as_array().ok_or(Unsupported)?;
    let v = streams
        .iter()
        .find(|s| {
            s["codec_type"] == "video" && !matches!(s["codec_name"].as_str(), Some("mjpeg" | "png"))
        })
        .ok_or(Unsupported)?;
    if !matches!(
        v["codec_name"].as_str(),
        Some("h264" | "avc1" | "hevc" | "h265" | "vp9" | "av1")
    ) {
        return Err(Unsupported);
    }
    let audio: Vec<_> = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .map(|s| s["codec_name"].as_str().unwrap_or(""))
        .collect();
    if !audio.is_empty()
        && !audio
            .iter()
            .any(|s| matches!(*s, "aac" | "mp3" | "opus" | "flac" | "mp4a"))
    {
        return Err(Unsupported);
    }
    let duration = fmt["duration"]
        .as_str()
        .or(v["duration"].as_str())
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or_default();
    Ok((
        json!({
            "duration_ms": (duration*1000.).round_ties_even() as u64,
            "video_codec": v["codec_name"],
            "audio_codecs": audio,
            "audio_tracks": audio.len(),
            "width": v["width"],
            "height": v["height"]
        }),
        v.clone(),
        streams
            .iter()
            .filter(|s| s["codec_type"] == "audio")
            .cloned()
            .collect(),
    ))
}
