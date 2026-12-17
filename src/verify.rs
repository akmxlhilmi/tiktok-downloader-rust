//! FFprobe-based verification. A metadata check, not a full decode.

use crate::db::MediaInfo;
use crate::tools::command;
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;

pub async fn probe(ffprobe: &Path, file: &Path) -> Result<Value, String> {
    let out = command(ffprobe)
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(file)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("cannot run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe output unparseable: {e}"))
}

fn ratio(s: &str) -> Option<f64> {
    let (a, b) = s.split_once('/')?;
    let (a, b) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
    (b > 0.0 && a > 0.0).then(|| a / b)
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| {
        x.as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| x.as_f64())
    })
}

/// Checks probe output against the policy; `expect_audio` is Some(true) when the
/// source was known to carry audio.
pub fn check(
    v: &Value,
    file: &Path,
    bytes: u64,
    expect_audio: Option<bool>,
) -> Result<MediaInfo, String> {
    if bytes == 0 {
        return Err("file is empty".into());
    }
    let streams = v
        .get("streams")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let video = streams
        .iter()
        .find(|s| {
            s.get("codec_type").and_then(Value::as_str) == Some("video")
                && s.pointer("/disposition/attached_pic")
                    .and_then(Value::as_i64)
                    != Some(1)
        })
        .ok_or("no real video stream (only cover art or none)")?;
    let width = video.get("width").and_then(Value::as_i64).unwrap_or(0);
    let height = video.get("height").and_then(Value::as_i64).unwrap_or(0);
    if width <= 0 || height <= 0 {
        return Err(format!("invalid dimensions {width}x{height}"));
    }
    let format = v.get("format").cloned().unwrap_or(Value::Null);
    if let Some(d) = num(format.get("duration")).or_else(|| num(video.get("duration")))
        && d <= 0.0
    {
        return Err(format!("invalid duration {d}"));
    }
    let audio = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"));
    if expect_audio == Some(true) && audio.is_none() {
        return Err("source had audio but the file has no audio stream".into());
    }
    let format_name = format
        .get("format_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let consistent = match ext.as_str() {
        "mp4" | "m4v" | "mov" => format_name.contains("mp4") || format_name.contains("mov"),
        "mkv" => format_name.contains("matroska"),
        "webm" => format_name.contains("webm") || format_name.contains("matroska"),
        _ => true,
    };
    if !consistent {
        return Err(format!(
            "extension .{ext} does not match container '{format_name}'"
        ));
    }
    Ok(MediaInfo {
        filepath: String::new(),
        container: ext,
        width,
        height,
        fps: video
            .get("avg_frame_rate")
            .and_then(Value::as_str)
            .and_then(ratio)
            .or_else(|| {
                video
                    .get("r_frame_rate")
                    .and_then(Value::as_str)
                    .and_then(ratio)
            }),
        bitrate: num(format.get("bit_rate")).map(|b| b as i64),
        codec: video
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .into(),
        audio_codec: audio
            .and_then(|a| a.get("codec_name"))
            .and_then(Value::as_str)
            .map(str::to_string),
        bytes: bytes as i64,
    })
}

pub async fn verify(
    ffprobe: &Path,
    file: &Path,
    expect_audio: Option<bool>,
) -> Result<MediaInfo, String> {
    let bytes = std::fs::metadata(file)
        .map_err(|e| format!("cannot stat file: {e}"))?
        .len();
    let v = probe(ffprobe, file).await?;
    check(&v, file, bytes, expect_audio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn good() -> Value {
        json!({"streams": [
            {"codec_type": "video", "codec_name": "hevc", "width": 1080, "height": 1920, "avg_frame_rate": "30/1", "disposition": {"attached_pic": 0}},
            {"codec_type": "audio", "codec_name": "aac"}],
            "format": {"format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "51.0", "bit_rate": "1300000"}})
    }

    #[test]
    fn accepts_valid_video() {
        let m = check(&good(), Path::new("a.mp4"), 100, Some(true)).unwrap();
        assert_eq!(
            (m.width, m.height, m.fps, m.codec.as_str()),
            (1080, 1920, Some(30.0), "hevc")
        );
        assert_eq!(m.audio_codec.as_deref(), Some("aac"));
    }

    #[test]
    fn rejects_bad_files() {
        assert!(check(&good(), Path::new("a.mp4"), 0, None).is_err());
        assert!(check(&good(), Path::new("a.mkv"), 1, None).is_err());
        let cover = json!({"streams": [{"codec_type": "video", "width": 10, "height": 10, "disposition": {"attached_pic": 1}}], "format": {}});
        assert!(check(&cover, Path::new("a.mp4"), 1, None).is_err());
        let silent = json!({"streams": [{"codec_type": "video", "width": 10, "height": 10}], "format": {"format_name": "mov,mp4"}});
        assert!(check(&silent, Path::new("a.mp4"), 1, Some(true)).is_err());
        assert!(check(&silent, Path::new("a.mp4"), 1, Some(false)).is_ok());
        let zero =
            json!({"streams": [{"codec_type": "video", "width": 0, "height": 10}], "format": {}});
        assert!(check(&zero, Path::new("a.mp4"), 1, None).is_err());
    }
}
