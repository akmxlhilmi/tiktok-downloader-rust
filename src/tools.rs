use crate::config::{Config, resolve};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Tools {
    pub yt_dlp: PathBuf,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

/// Finds an executable: the configured (exe-relative) path first, then PATH if allowed.
fn locate(root: &Path, configured: &str, name: &str, allow_path: bool) -> Option<PathBuf> {
    let p = resolve(root, configured);
    if p.is_file() {
        return Some(p);
    }
    if !allow_path {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|c| c.is_file())
}

impl Tools {
    pub fn locate(root: &Path, cfg: &Config) -> Result<Self> {
        let t = &cfg.tools;
        let fb = t.allow_path_fallback;
        let mut missing = vec![];
        let mut find = |conf: &str, name: &str| {
            let r = locate(root, conf, name, fb);
            if r.is_none() {
                missing.push(format!(
                    "{name} (looked for {})",
                    resolve(root, conf).display()
                ));
            }
            r.unwrap_or_default()
        };
        let tools = Tools {
            yt_dlp: find(&t.yt_dlp, "yt-dlp.exe"),
            ffmpeg: find(&t.ffmpeg, "ffmpeg.exe"),
            ffprobe: find(&t.ffprobe, "ffprobe.exe"),
        };
        if !missing.is_empty() {
            bail!(
                "missing required tool(s): {}.\nPlace them in the bin\\ folder next to the program{}.",
                missing.join(", "),
                if fb { " or install them on PATH" } else { "" }
            );
        }
        Ok(tools)
    }

    pub fn ffmpeg_dir(&self) -> PathBuf {
        self.ffmpeg
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    pub async fn versions(&self) -> Result<(String, String, String)> {
        Ok((
            first_line(&self.yt_dlp, &["--version"]).await?,
            first_line(&self.ffmpeg, &["-version"]).await?,
            first_line(&self.ffprobe, &["-version"]).await?,
        ))
    }
}

/// yt-dlp releases older than this trigger an update warning: TikTok extraction breaks often.
pub const YTDLP_MAX_AGE_DAYS: i64 = 90;

/// Days since a yt-dlp release, from versions like "2026.12.12" or nightly "2026.12.12.231105".
pub fn yt_dlp_age_days(version: &str, today: i64) -> Option<i64> {
    let mut p = version.trim().split('.').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (p.next()??, p.next()??, p.next()??);
    if !(2020..=2100).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(today - crate::db::days_from_civil(y, m, d))
}

/// Problems with the located tools: Err for unusable binaries, Ok(warnings) otherwise.
pub fn check_versions(yt: &str, ffmpeg: &str, ffprobe: &str, today: i64) -> Result<Vec<String>> {
    if !ffmpeg.starts_with("ffmpeg version") {
        bail!("bin\\ffmpeg.exe does not look like FFmpeg (reported '{ffmpeg}')");
    }
    if !ffprobe.starts_with("ffprobe version") {
        bail!("bin\\ffprobe.exe does not look like FFprobe (reported '{ffprobe}')");
    }
    Ok(match yt_dlp_age_days(yt, today) {
        None => vec![format!("unrecognized yt-dlp version '{yt}'")],
        Some(age) if age > YTDLP_MAX_AGE_DAYS => vec![format!(
            "yt-dlp {yt} is {age} days old; TikTok extraction often needs a recent release. Update it in Settings -> Updater."
        )],
        Some(_) => vec![],
    })
}

async fn first_line(exe: &Path, args: &[&str]) -> Result<String> {
    let out = command(exe)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("running {}", exe.display()))?;
    if !out.status.success() {
        bail!("{} exited with {}", exe.display(), out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string())
}

/// Cooperative cancellation flag set by the Ctrl+C handler.
#[derive(Clone)]
pub struct Cancel(tokio::sync::watch::Receiver<bool>);

pub fn cancel_pair() -> (tokio::sync::watch::Sender<bool>, Cancel) {
    let (tx, rx) = tokio::sync::watch::channel(false);
    (tx, Cancel(rx))
}

impl Cancel {
    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }
    pub async fn wait(&mut self) {
        if self.0.wait_for(|v| *v).await.is_err() {
            std::future::pending::<()>().await; // sender gone: never cancelled
        }
    }
}

/// A child command in its own process group, so console Ctrl+C reaches only us;
/// we then stop children deliberately with `kill_tree`.
pub fn command(exe: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new(exe);
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    c.kill_on_drop(true);
    c
}

/// Kills a process and its children (yt-dlp spawns ffmpeg).
/// shortcut: uses taskkill /T instead of a Job Object; upgrade if orphans are ever observed.
pub async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let _ = tokio::process::Command::new("taskkill")
                .args(["/T", "/F", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        #[cfg(not(windows))]
        let _ = pid;
    }
    let _ = child.kill().await;
}

/// Updates yt-dlp through its official self-update channel (which verifies release
/// checksums), keeping a backup and rolling back if the new binary does not run.
pub async fn update_yt_dlp(tools: &Tools) -> Result<String> {
    let exe = &tools.yt_dlp;
    let before = first_line(exe, &["--version"])
        .await
        .unwrap_or_else(|_| "unknown".into());
    let backup = exe.with_extension("exe.bak");
    std::fs::copy(exe, &backup)
        .with_context(|| format!("backing up {} (folder not writable?)", exe.display()))?;
    let out = command(exe)
        .args(["--ignore-config", "-U"])
        .stdin(Stdio::null())
        .output()
        .await
        .context("running yt-dlp -U")?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    match first_line(exe, &["--version"]).await {
        Ok(after) if out.status.success() => {
            let _ = std::fs::remove_file(&backup);
            Ok(if after == before {
                format!("yt-dlp is up to date ({after}).")
            } else {
                format!("yt-dlp updated: {before} -> {after}")
            })
        }
        _ => {
            std::fs::copy(&backup, exe).context("restoring yt-dlp backup")?;
            let _ = std::fs::remove_file(&backup);
            bail!(
                "update failed; previous version {before} restored.\n{}",
                log.trim()
            )
        }
    }
}

/// The release pages, not api.github.com: the API allows only 60 requests an hour per IP address.
const RELEASES: &str = "https://github.com/akmxlhilmi/tiktok-downloader-rust/releases";

/// Compares `v1.2.3` release tags; anything unparseable is never newer.
fn is_newer(tag: &str, current: &str) -> bool {
    let parse = |s: &str| -> Option<Vec<u64>> {
        let v: Vec<u64> = s
            .trim_start_matches('v')
            .split('.')
            .map(|n| n.parse().ok())
            .collect::<Option<_>>()?;
        (v.len() == 3).then_some(v)
    };
    matches!((parse(tag), parse(current)), (Some(a), Some(b)) if a > b)
}

/// Checks `bytes` against the published SHA-256 (hex), then swaps them in for `exe`.
/// Windows can't overwrite a running exe but can rename it, so it stays as `*.old.exe`.
fn install_exe(exe: &Path, bytes: &[u8], sha256: &str) -> Result<()> {
    let actual: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if !sha256.trim().eq_ignore_ascii_case(&actual) {
        bail!("the download doesn't match the release checksum; nothing was changed");
    }
    let new = exe.with_extension("new.exe");
    let mut old = exe.with_extension("old.exe");
    // A copy still running from before the last update keeps its backup locked.
    if old.exists() && std::fs::remove_file(&old).is_err() {
        old = exe.with_extension(format!("{}.old.exe", std::process::id()));
    }
    std::fs::write(&new, bytes)
        .with_context(|| format!("writing {} (folder not writable?)", new.display()))?;
    std::fs::rename(exe, &old).context("backing up the current app (is a second copy open?)")?;
    if let Err(e) = std::fs::rename(&new, exe) {
        std::fs::rename(&old, exe).context("restoring the current app")?;
        return Err(e).context("installing the new version; the current one was kept");
    }
    Ok(())
}

/// Updates this app's exe from the latest GitHub release. Takes effect on restart.
pub async fn update_app() -> Result<String> {
    // The running version doesn't change until restart, so a second click must not reinstall.
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Relaxed) {
        return Ok(
            "The app is already updated. Close and reopen it to use the new version.".into(),
        );
    }
    let current = env!("CARGO_PKG_VERSION");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent("tiktok-downloader")
        .build()?;
    let get = async |url: String| client.get(url).send().await?.error_for_status();
    // Redirects to .../releases/tag/<tag>, or to the plain list when nothing is published.
    let page = get(format!("{RELEASES}/latest"))
        .await
        .context("checking GitHub for a new version")?;
    let Some((_, tag)) = page.url().path().split_once("/releases/tag/") else {
        return Ok(format!(
            "No app release is published yet (you have {current})."
        ));
    };
    if !is_newer(tag, current) {
        return Ok(format!("The app is up to date ({current})."));
    }
    let file = format!("{RELEASES}/download/{tag}/tiktok-downloader.exe");
    let sha256 = get(format!("{file}.sha256"))
        .await
        .context("downloading the release checksum")?
        .text()
        .await?;
    let bytes = get(file)
        .await
        .context("downloading the new version")?
        .bytes()
        .await
        .context("downloading the new version")?;
    install_exe(&std::env::current_exe()?, &bytes, &sha256)?;
    INSTALLED.store(true, Ordering::Relaxed);
    Ok(format!(
        "App updated: {current} -> {}. Close and reopen it to use the new version.",
        tag.trim_start_matches('v')
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::days_from_civil;

    #[test]
    fn version_checks() {
        let today = days_from_civil(2026, 12, 18);
        assert_eq!(yt_dlp_age_days("2026.12.12", today), Some(6));
        assert_eq!(yt_dlp_age_days("2026.12.12.231105", today), Some(6));
        assert_eq!(yt_dlp_age_days("garbage", today), None);
        let ok = check_versions(
            "2026.12.12",
            "ffmpeg version 9.0",
            "ffprobe version 9.0",
            today,
        )
        .unwrap();
        assert!(ok.is_empty());
        let old = check_versions(
            "2025.01.01",
            "ffmpeg version 9.0",
            "ffprobe version 9.0",
            today,
        )
        .unwrap();
        assert!(old[0].contains("days old"));
        assert!(check_versions("2026.12.12", "Python 3", "ffprobe version 9", today).is_err());
    }

    #[test]
    fn release_tags() {
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("v0.1.9", "0.2.0"));
        assert!(!is_newer("nightly", "0.2.0"));
    }

    #[test]
    fn install_swaps_only_verified_exe() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("app.exe");
        let old = dir.path().join("app.old.exe");
        std::fs::write(&exe, "current").unwrap();
        std::fs::write(&old, "stale backup").unwrap();
        assert!(install_exe(&exe, b"abc", "00").is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"current");
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        install_exe(&exe, b"abc", abc).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"abc");
        assert_eq!(std::fs::read(&old).unwrap(), b"current");
    }
}
