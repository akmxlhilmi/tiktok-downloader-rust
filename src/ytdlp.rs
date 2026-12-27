//! yt-dlp process adapter: profile enumeration, per-post extraction and download.
//! Arguments are always passed as a vector, never through a shell.

use crate::config::DownloadSection;
use crate::tools::{Cancel, Tools, command, kill_tree};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub url: String,
    pub upload_date: Option<String>,
    pub account_id: Option<String>,
    pub display_name: Option<String>,
    /// Flat metadata says this is a photo-mode post.
    pub photo_hint: bool,
}

#[derive(Debug, PartialEq)]
pub enum FlatEntry {
    Post(Candidate),
    /// Belongs to another account; never expand into it.
    Foreign(String),
    Invalid,
}

/// Photo posts have their pictures under "photomode" addresses.
fn has_photo_thumbnail(v: &Value) -> bool {
    v.get("thumbnails")
        .and_then(Value::as_array)
        .is_some_and(|ts| {
            ts.iter().any(|t| {
                t.get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.contains("photomode"))
            })
        })
}

pub fn parse_flat_entry(line: &str, username: &str) -> FlatEntry {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return FlatEntry::Invalid;
    };
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let Some(id) = s("id").filter(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_digit()))
    else {
        return FlatEntry::Invalid;
    };
    let url = s("url").or_else(|| s("webpage_url")).unwrap_or_default();
    // Channel-id listings have `@<channel id>` in the URL, so those name the owner in `uploader`.
    let owner = crate::profile::profile_of_any_url(&url)
        .map(|p| p.username)
        .or_else(|| s("uploader").map(|u| u.to_ascii_lowercase()));
    if owner.as_deref() != Some(username) {
        return FlatEntry::Foreign(url);
    }
    FlatEntry::Post(Candidate {
        photo_hint: has_photo_thumbnail(&v) || url.contains("/photo/"),
        url: format!("https://www.tiktok.com/@{username}/video/{id}"),
        upload_date: s("upload_date")
            .filter(|d| d.len() == 8 && d.chars().all(|c| c.is_ascii_digit())),
        account_id: s("uploader_id").or_else(|| s("channel_id")),
        display_name: s("channel"),
        id,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrKind {
    NonVideo,
    Terminal,
    RateLimited,
    Transient,
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct JobError {
    pub kind: ErrKind,
    pub msg: String,
}

impl JobError {
    pub fn new(kind: ErrKind, msg: impl Into<String>) -> Self {
        Self {
            kind,
            msg: msg.into(),
        }
    }
    pub fn cancelled() -> Self {
        Self::new(ErrKind::Cancelled, "cancelled")
    }
}

/// The page describes the post but has no address for its video. Seen on ordinary videos too, so
/// it doesn't mean the post isn't one.
pub const NO_STREAM: &str = "TikTok's website gave no video file for this post";

/// Messages contain the video id, so never match bare numbers: 1.6% of ids contain "429".
pub fn classify_error(stderr: &str) -> ErrKind {
    let s = stderr.to_ascii_lowercase();
    if s.contains("http error 429") || s.contains("too many requests") || s.contains("rate limit") {
        ErrKind::RateLimited
    } else if s.trim_end().ends_with("status code 0") {
        // "Video not available, status code 0": the page came without its data.
        ErrKind::Transient
    } else if [
        "private",
        "removed",
        "video unavailable",
        "not available",
        "does not exist",
        "unsupported url",
        "account is banned",
        "do not have permission",
        "requiring login",
        "log in for access",
        "ip address is blocked from accessing this post", // also returned for deleted posts
    ]
    .iter()
    .any(|k| s.contains(k))
    {
        ErrKind::Terminal
    } else {
        ErrKind::Transient
    }
}

/// Removes URLs (possibly signed media URLs) from diagnostics before storing/logging.
pub fn sanitize(text: &str) -> String {
    text.split_whitespace()
        .map(|w| if w.contains("://") { "<url>" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

fn error_summary(stderr_tail: &[String]) -> String {
    let errs: Vec<&str> = stderr_tail
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with("ERROR"))
        .collect();
    let pick = if errs.is_empty() {
        stderr_tail
            .iter()
            .rev()
            .take(3)
            .map(String::as_str)
            .collect()
    } else {
        errs
    };
    let s = sanitize(&pick.join(" | "));
    if s.is_empty() {
        "yt-dlp failed without an error message".into()
    } else {
        s.chars().take(500).collect()
    }
}

/// A private copy of the login for one yt-dlp process, deleted afterwards: yt-dlp rewrites its
/// cookie file on exit, so parallel jobs must not share one.
struct Login(PathBuf);

impl Drop for Login {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Adds the login, if one is set. Keep the result alive until the process has ended.
fn add_login(
    cmd: &mut tokio::process::Command,
    cookies: Option<String>,
) -> Result<Option<Login>, JobError> {
    let Some(text) = cookies else {
        return Ok(None);
    };
    static N: AtomicU64 = AtomicU64::new(0);
    let login = Login(std::env::temp_dir().join(format!(
        "tiktok-downloader-login-{}-{}.txt",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )));
    std::fs::write(&login.0, text).map_err(|e| {
        JobError::new(
            ErrKind::Terminal,
            format!("can't pass on the TikTok login: {e}"),
        )
    })?;
    cmd.arg("--cookies").arg(&login.0);
    Ok(Some(login))
}

struct RunOut {
    success: bool,
    stderr_tail: Vec<String>,
}

/// Runs a child, feeding stdout and stderr lines to `on_line(line, is_stderr)`.
/// Kills the whole process tree on cancellation.
async fn run(
    mut cmd: tokio::process::Command,
    cancel: &Cancel,
    mut on_line: impl FnMut(&str, bool),
) -> Result<RunOut, JobError> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| JobError::new(ErrKind::Transient, format!("cannot start yt-dlp: {e}")))?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, bool)>();
    let out = child.stdout.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    for (pipe, is_err) in [
        (
            Box::new(out) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
            false,
        ),
        (Box::new(err), true),
    ] {
        let tx = tx.clone();
        tokio::spawn(async move {
            // Not `lines()`: that stops for good at the first byte that isn't UTF-8.
            let mut pipe = BufReader::new(pipe);
            let mut buf = vec![];
            while matches!(pipe.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
                let l = String::from_utf8_lossy(&buf).trim_end().to_string();
                buf.clear();
                if tx.send((l, is_err)).is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    let mut tail: Vec<String> = vec![];
    let mut c = cancel.clone();
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Some((line, is_err)) => {
                    if is_err && !line.starts_with("[P]") {
                        tail.push(line.clone());
                        if tail.len() > 30 { tail.remove(0); }
                    }
                    on_line(&line, is_err);
                }
                None => break,
            },
            _ = c.wait() => {
                kill_tree(&mut child).await;
                return Err(JobError::cancelled());
            }
        }
    }
    let status = tokio::select! {
        s = child.wait() => s.map_err(|e| JobError::new(ErrKind::Transient, e.to_string()))?,
        _ = c.wait() => { kill_tree(&mut child).await; return Err(JobError::cancelled()); }
    };
    Ok(RunOut {
        success: status.success(),
        stderr_tail: tail,
    })
}

pub struct EnumOutcome {
    pub complete: bool,
    pub error: Option<String>,
}

/// Streams flat profile entries. `complete` is false if yt-dlp failed, was
/// cancelled or a limit truncated the listing.
pub async fn enumerate(
    tools: &Tools,
    profile_url: &str,
    username: &str,
    limit: Option<u32>,
    slowly: bool,
    cancel: &Cancel,
    mut on_entry: impl FnMut(FlatEntry),
) -> Result<EnumOutcome, JobError> {
    let mut cmd = command(&tools.yt_dlp);
    cmd.args([
        "--ignore-config",
        "--encoding",
        "utf-8",
        "--flat-playlist",
        "--dump-json",
        "--yes-playlist",
        "--no-warnings",
    ]);
    if let Some(n) = limit {
        cmd.args(["--playlist-end", &n.to_string()]);
    }
    if slowly {
        cmd.args(["--sleep-requests", "2"]);
    }
    let _login = add_login(&mut cmd, crate::login::cookie_file())?;
    cmd.args(["--", profile_url]);
    let out = run(cmd, cancel, |line, is_err| {
        if !is_err && line.starts_with('{') {
            on_entry(parse_flat_entry(line, username));
        }
    })
    .await?;
    Ok(EnumOutcome {
        complete: out.success && limit.is_none(),
        error: (!out.success).then(|| error_summary(&out.stderr_tail)),
    })
}

/// Reads "<uploader> <channel id>", refusing a video that belongs to someone else.
pub fn parse_channel(line: &str, username: &str) -> Result<String, String> {
    let (uploader, id) = line.trim().split_once(' ').unwrap_or_default();
    if !uploader.eq_ignore_ascii_case(username) {
        return Err(format!(
            "that video belongs to '{uploader}', not @{username}"
        ));
    }
    if !id.starts_with("MS4wLjABAAAA")
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("the video link didn't reveal the account's channel id".into());
    }
    Ok(id.to_string())
}

/// The account's channel id, taken from one of its videos. yt-dlp can list an account by it
/// when the account has embedding turned off (private accounts stay unavailable).
pub async fn channel_id(
    tools: &Tools,
    video_url: &str,
    username: &str,
    cancel: &Cancel,
) -> Result<String, JobError> {
    let mut cmd = command(&tools.yt_dlp);
    let _login = add_login(&mut cmd, crate::login::cookie_file())?;
    cmd.args(["--ignore-config", "--encoding", "utf-8"])
        .args(["--no-warnings", "--no-playlist"])
        .args(["--print", "%(uploader)s %(channel_id)s", "--", video_url]);
    let mut line = String::new();
    let out = run(cmd, cancel, |l, is_err| {
        if !is_err {
            line = l.to_string();
        }
    })
    .await?;
    if !out.success {
        let msg = error_summary(&out.stderr_tail);
        return Err(JobError::new(classify_error(&msg), msg));
    }
    parse_channel(&line, username).map_err(|e| JobError::new(ErrKind::Terminal, e))
}

#[derive(Debug, PartialEq)]
pub enum PostKind {
    Video,
    /// Not a photo post, but only its music has an address.
    NoStream,
    NonVideo(String),
    Unknown(String),
}

/// Decides from full extractor metadata whether a post is an eligible video.
pub fn classify_info(v: &Value) -> PostKind {
    if v.get("is_live").and_then(Value::as_bool) == Some(true)
        || matches!(
            v.get("live_status").and_then(Value::as_str),
            Some("is_live" | "is_upcoming" | "post_live")
        )
    {
        return PostKind::NonVideo("live stream".into());
    }
    let formats = v
        .get("formats")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if formats.is_empty() {
        return PostKind::Unknown("no format metadata".into());
    }
    let vcodecs: Vec<Option<&str>> = formats
        .iter()
        .map(|f| f.get("vcodec").and_then(Value::as_str))
        .collect();
    if vcodecs.iter().any(|c| matches!(c, Some(c) if *c != "none")) {
        PostKind::Video
    } else if vcodecs.iter().all(|c| *c == Some("none")) {
        if has_photo_thumbnail(v) {
            PostKind::NonVideo("photo post".into())
        } else {
            PostKind::NoStream
        }
    } else {
        PostKind::Unknown("video stream presence unknown".into())
    }
}

/// Whether the format yt-dlp selected has audio (only known when the field is present).
pub fn selected_has_audio(v: &Value) -> Option<bool> {
    let codec = |x: &Value| x.get("acodec").and_then(Value::as_str).map(|a| a != "none");
    if let Some(req) = v.get("requested_formats").and_then(Value::as_array) {
        return Some(req.iter().any(|f| codec(f) == Some(true)));
    }
    codec(v)
}

pub struct Extracted {
    pub info_path: PathBuf,
    pub kind: PostKind,
    pub has_audio: Option<bool>,
    pub upload_date: Option<String>,
}

fn format_args(cfg: &DownloadSection) -> Vec<String> {
    vec![
        "--format".into(),
        cfg.format_selector.clone(),
        "--format-sort-force".into(),
        "--format-sort".into(),
        cfg.format_sort.clone(),
    ]
}

/// Fresh metadata extraction (also re-extracts stale media URLs on retries).
pub async fn extract(
    tools: &Tools,
    cfg: &DownloadSection,
    url: &str,
    staging: &Path,
    cancel: &Cancel,
) -> Result<Extracted, JobError> {
    let mut cmd = command(&tools.yt_dlp);
    let _login = add_login(&mut cmd, crate::login::cookie_file())?;
    cmd.args([
        "--ignore-config",
        "--encoding",
        "utf-8",
        "--no-playlist",
        "--dump-single-json",
        "--no-warnings",
    ])
    .args(["--extractor-retries", &cfg.extractor_retries.to_string()])
    .args(format_args(cfg))
    .args(["--", url]);
    let mut json = String::new();
    let out = run(cmd, cancel, |line, is_err| {
        if !is_err {
            json.push_str(line);
        }
    })
    .await?;
    if !out.success {
        let msg = error_summary(&out.stderr_tail);
        if msg.contains("No video formats found") {
            return Err(JobError::new(ErrKind::Terminal, NO_STREAM));
        }
        return Err(JobError::new(classify_error(&msg), msg));
    }
    let v: Value = serde_json::from_str(&json)
        .map_err(|e| JobError::new(ErrKind::Transient, format!("bad metadata JSON: {e}")))?;
    std::fs::create_dir_all(staging)
        .map_err(|e| JobError::new(ErrKind::Transient, format!("staging dir: {e}")))?;
    let info_path = staging.join("info.json");
    std::fs::write(&info_path, &json)
        .map_err(|e| JobError::new(ErrKind::Transient, format!("writing metadata: {e}")))?;
    Ok(Extracted {
        info_path,
        kind: classify_info(&v),
        has_audio: selected_has_audio(&v),
        upload_date: v
            .get("upload_date")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Progress {
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed: Option<f64>,
}

const PROGRESS_TEMPLATE: &str = "download:[P] %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s";

pub fn parse_progress(line: &str) -> Option<Progress> {
    let rest = line.trim().strip_prefix("[P] ")?;
    let f: Vec<Option<f64>> = rest
        .split_whitespace()
        .map(|x| x.parse::<f64>().ok())
        .collect();
    if f.len() != 4 {
        return None;
    }
    Some(Progress {
        downloaded: f[0].unwrap_or(0.0) as u64,
        total: f[1].or(f[2]).map(|t| t as u64).filter(|t| *t > 0),
        speed: f[3],
    })
}

pub fn download_args(
    cfg: &DownloadSection,
    tools: &Tools,
    info: &Path,
    staging: &Path,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = [
        "--ignore-config",
        "--encoding", // piped output is in the Windows code page otherwise, mangling paths
        "utf-8",
        "--no-playlist",
        "--newline",
        "--progress",
        "--no-simulate",
        "--windows-filenames",
        "--no-warnings",
        "--abort-on-unavailable-fragments",
        "--no-write-thumbnail",
        "--no-write-info-json",
        "--no-write-description",
        "--no-write-subs",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    a.push(
        if cfg.resume {
            "--continue"
        } else {
            "--no-continue"
        }
        .into(),
    );
    a.push("--no-overwrites".into());
    for (k, v) in [
        ("--retries", cfg.retries.to_string()),
        ("--fragment-retries", cfg.fragment_retries.to_string()),
        ("--extractor-retries", cfg.extractor_retries.to_string()),
        ("--merge-output-format", cfg.merge_output_format.clone()),
        ("--output", cfg.filename_template.clone()),
        ("--progress-template", PROGRESS_TEMPLATE.into()),
        ("--print", "after_move:[F] %(filepath)s".into()),
    ] {
        a.push(k.into());
        a.push(v.into());
    }
    a.extend(format_args(cfg).into_iter().map(OsString::from));
    a.push("--ffmpeg-location".into());
    a.push(tools.ffmpeg_dir().into());
    a.push("--paths".into());
    a.push(staging.into());
    a.push("--load-info-json".into());
    a.push(info.into());
    a
}

/// Downloads into the per-video staging folder and returns the final file path.
pub async fn download(
    tools: &Tools,
    cfg: &DownloadSection,
    info: &Path,
    staging: &Path,
    cancel: &Cancel,
    mut on_progress: impl FnMut(Progress),
) -> Result<PathBuf, JobError> {
    let mut cmd = command(&tools.yt_dlp);
    cmd.args(download_args(cfg, tools, info, staging));
    let mut final_path: Option<PathBuf> = None;
    let out = run(cmd, cancel, |line, _| {
        if let Some(p) = parse_progress(line) {
            on_progress(p);
        } else if let Some(f) = line.trim().strip_prefix("[F] ") {
            final_path = Some(PathBuf::from(f));
        }
    })
    .await?;
    if !out.success {
        let msg = error_summary(&out.stderr_tail);
        return Err(JobError::new(classify_error(&msg), msg));
    }
    let path = final_path.ok_or_else(|| {
        JobError::new(ErrKind::Transient, "yt-dlp did not report the output file")
    })?;
    // Never trust a path outside the staging folder.
    let canon = path
        .canonicalize()
        .map_err(|e| JobError::new(ErrKind::Transient, format!("output file missing: {e}")))?;
    let staging_c = staging
        .canonicalize()
        .unwrap_or_else(|_| staging.to_path_buf());
    if !canon.starts_with(&staging_c) {
        return Err(JobError::new(
            ErrKind::Terminal,
            "yt-dlp wrote outside the staging folder",
        ));
    }
    Ok(canon)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flat_entries() {
        let line = json!({"id": "7717801318034787615", "url": "https://www.tiktok.com/@tiktok/video/7717801318034787615",
            "upload_date": "20261210", "uploader_id": "107955", "channel": "TikTok",
            "thumbnails": [{"url": "https://p19.tiktokcdn.com/x~tplv-tiktokx-origin.image"}]}).to_string();
        let FlatEntry::Post(c) = parse_flat_entry(&line, "tiktok") else {
            panic!()
        };
        assert!(!c.photo_hint);
        assert_eq!(c.upload_date.as_deref(), Some("20261210"));
        assert_eq!(c.account_id.as_deref(), Some("107955"));

        let photo = json!({"id": "1", "url": "https://www.tiktok.com/@tiktok/video/1",
            "thumbnails": [{"url": "https://p16.tiktokcdn.com/tos-maliva-i-photomode-us/x.jpeg"}]})
        .to_string();
        let FlatEntry::Post(c) = parse_flat_entry(&photo, "tiktok") else {
            panic!()
        };
        assert!(c.photo_hint);
        assert_eq!(c.upload_date, None);

        let foreign =
            json!({"id": "2", "url": "https://www.tiktok.com/@other/video/2"}).to_string();
        assert!(matches!(
            parse_flat_entry(&foreign, "tiktok"),
            FlatEntry::Foreign(_)
        ));
        assert_eq!(
            parse_flat_entry(r#"{"id":"../x","url":"u"}"#, "tiktok"),
            FlatEntry::Invalid
        );
        assert_eq!(parse_flat_entry("garbage", "tiktok"), FlatEntry::Invalid);

        let by_channel = json!({"id": "3", "uploader": "Alex",
            "url": "https://www.tiktok.com/@MS4wLjABAAAAwAg0rSzO65WQfz4RzQgGv2Xdv108/video/3"})
        .to_string();
        let FlatEntry::Post(c) = parse_flat_entry(&by_channel, "alex") else {
            panic!()
        };
        assert_eq!(c.url, "https://www.tiktok.com/@alex/video/3");
        assert!(matches!(
            parse_flat_entry(&by_channel, "bob"),
            FlatEntry::Foreign(_)
        ));
    }

    #[tokio::test]
    async fn output_that_is_not_utf8_does_not_stop_the_reader() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("out.txt");
        std::fs::write(&f, b"J\xfcrgen\r\nlast\r\n").unwrap();
        let mut cmd = command(Path::new("cmd"));
        cmd.args(["/c", "type"]).arg(&f);
        let (_tx, cancel) = crate::tools::cancel_pair();
        let mut seen = vec![];
        run(cmd, &cancel, |l, _| seen.push(l.to_string()))
            .await
            .unwrap();
        assert_eq!(seen, ["J\u{fffd}rgen", "last"]);
    }

    #[test]
    fn login_copy_is_deleted_after_use() {
        let mut cmd = command(Path::new("y"));
        assert!(add_login(&mut cmd, None).unwrap().is_none());
        let login = add_login(&mut cmd, Some("x".into())).unwrap().unwrap();
        let copy = login.0.clone();
        assert!(copy.exists());
        drop(login);
        assert!(!copy.exists());
    }

    #[test]
    fn channel_id_only_from_the_same_account() {
        let id = "MS4wLjABAAAAab-c_9";
        assert_eq!(
            parse_channel(&format!("Alex {id}\r"), "alex").as_deref(),
            Ok(id)
        );
        assert!(parse_channel(&format!("bob {id}"), "alex").is_err());
        assert!(parse_channel("alex NA", "alex").is_err());
        assert!(parse_channel("", "alex").is_err());
    }

    #[test]
    fn classifies_posts() {
        let video = json!({"formats": [{"vcodec": "none", "acodec": "mp3"}, {"vcodec": "h265", "acodec": "aac"}], "acodec": "aac"});
        assert_eq!(classify_info(&video), PostKind::Video);
        assert_eq!(selected_has_audio(&video), Some(true));
        let audio = json!({"formats": [{"vcodec": "none", "acodec": "mp3"}]});
        assert_eq!(classify_info(&audio), PostKind::NoStream);
        let photo = json!({"formats": [{"vcodec": "none", "acodec": "mp3"}],
            "thumbnails": [{"url": "https://p16.tiktokcdn.com/tos-maliva-i-photomode-us/x.jpeg"}]});
        assert!(matches!(classify_info(&photo), PostKind::NonVideo(_)));
        assert!(matches!(
            classify_info(&json!({"formats": [{"acodec": "aac"}]})),
            PostKind::Unknown(_)
        ));
        assert!(matches!(
            classify_info(&json!({"formats": []})),
            PostKind::Unknown(_)
        ));
        assert!(matches!(
            classify_info(&json!({"is_live": true, "formats": [{"vcodec": "h264"}]})),
            PostKind::NonVideo(_)
        ));
        let silent = json!({"requested_formats": [{"vcodec": "h264", "acodec": "none"}]});
        assert_eq!(selected_has_audio(&silent), Some(false));
    }

    #[test]
    fn classifies_errors() {
        assert_eq!(
            classify_error("HTTP Error 429: Too Many Requests"),
            ErrKind::RateLimited
        );
        assert_eq!(
            classify_error("ERROR: This video is private"),
            ErrKind::Terminal
        );
        assert_eq!(
            classify_error("ERROR: Video not available, status code 0"),
            ErrKind::Transient
        );
        assert_eq!(
            classify_error("ERROR: Video not available, status code 100"),
            ErrKind::Terminal
        );
        assert_eq!(
            classify_error(
                "This post may not be comfortable for some audiences. Log in for access"
            ),
            ErrKind::Terminal
        );
        assert_eq!(
            classify_error("ERROR: Connection reset"),
            ErrKind::Transient
        );
        assert_eq!(
            classify_error("ERROR: [TikTok] 7429000000000000001: Connection reset"),
            ErrKind::Transient
        );
        assert_eq!(
            classify_error(
                "ERROR: [TikTok] 7429000000000000001: Your IP address is blocked from accessing this post"
            ),
            ErrKind::Terminal
        );
    }

    #[test]
    fn progress_and_sanitize() {
        assert_eq!(
            parse_progress("[P] 1024 NA 4096.5 512.0"),
            Some(Progress {
                downloaded: 1024,
                total: Some(4096),
                speed: Some(512.0)
            })
        );
        assert_eq!(parse_progress("[P] 10 NA NA NA").unwrap().total, None);
        assert_eq!(parse_progress("[download] 5%"), None);
        assert_eq!(
            sanitize("ERROR: fetching https://cdn/x?sig=secret failed"),
            "ERROR: fetching <url> failed"
        );
    }

    #[test]
    fn download_args_have_no_shell_and_keep_policy() {
        let cfg = DownloadSection::default();
        let tools = Tools {
            yt_dlp: "y".into(),
            ffmpeg: PathBuf::from("C:/b/ffmpeg.exe"),
            ffprobe: "p".into(),
        };
        let a: Vec<String> = download_args(&cfg, &tools, Path::new("i.json"), Path::new("st"))
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let after = |k: &str| a[a.iter().position(|x| x == k).unwrap() + 1].clone();
        assert_eq!(after("--format"), "bv*+ba/b/bv");
        assert_eq!(after("--format-sort"), "res,fps,br");
        assert_eq!(after("--merge-output-format"), "mp4/mkv");
        assert_eq!(after("--load-info-json"), "i.json");
        assert!(
            a.contains(&"--continue".to_string()) && a.contains(&"--no-overwrites".to_string())
        );
    }
}
