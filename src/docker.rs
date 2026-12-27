//! Runs the local SearXNG container while the app is open, through the Docker CLI:
//! starts what isn't running yet on launch, and stops only that again on close.

use crate::tools::command;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// shortcut: the container name is fixed; make it a setting if users run several instances.
pub const CONTAINER: &str = "searxng";

/// What this app started, and so may stop.
static STARTED_DESKTOP: AtomicBool = AtomicBool::new(false);
static STARTED_CONTAINER: AtomicBool = AtomicBool::new(false);

/// Held while starting or stopping, so an app reopened right after closing doesn't start
/// SearXNG while the old one is still stopping it. Waits longer than a slow Docker start takes. Windows releases it if the app dies.
async fn lock() -> Option<std::fs::File> {
    let path = std::env::temp_dir().join("tiktok-downloader-docker.lock");
    let f = std::fs::File::create(path).ok()?;
    for _ in 0..600 {
        if f.try_lock().is_ok() {
            return Some(f);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    None
}

/// Only a SearXNG on this PC is managed; a remote URL is left alone.
pub fn is_local(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| matches!(h, "localhost" | "127.0.0.1" | "[::1]"))
        })
        .unwrap_or(false)
}

async fn docker(args: &[&str], secs: u64) -> Result<String, String> {
    let run = command(Path::new("docker")).args(args).output();
    let out = tokio::time::timeout(Duration::from_secs(secs), run)
        .await
        .map_err(|_| format!("`docker {}` timed out", args.join(" ")))?
        .map_err(|e| format!("Docker isn't installed or not on PATH ({e})"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.trim().lines().last().unwrap_or("failed").to_string())
    }
}

/// Makes Docker Desktop start in the tray instead of opening its window. Docker reads this
/// at startup, so it only works while Docker is stopped. Best effort: Docker runs either way.
fn start_in_tray(settings: &Path) -> std::io::Result<()> {
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(settings)?)?;
    let Some(map) = v.as_object_mut() else {
        return Ok(());
    };
    if map.insert("OpenUIOnStartupDisabled".into(), true.into()) == Some(true.into()) {
        return Ok(());
    }
    let tmp = settings.with_extension("json.tiktok-downloader");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&v)?)?;
    std::fs::rename(tmp, settings)
}

/// Starts Docker and the SearXNG container, whichever isn't running.
pub async fn start() -> Result<(), String> {
    let _lock = lock().await;
    if docker(&["info", "--format", "{{.ServerVersion}}"], 20)
        .await
        .is_err()
    {
        // Docker answers this while it is still starting: then someone else started it.
        let booting = docker(&["desktop", "status"], 15)
            .await
            .is_ok_and(|s| !s.contains("stopped"));
        if !booting {
            STARTED_DESKTOP.store(true, Ordering::Relaxed);
            if let Some(dir) = std::env::var_os("APPDATA")
                && let Err(e) = start_in_tray(&Path::new(&dir).join("Docker/settings-store.json"))
            {
                tracing::warn!("couldn't set Docker to start in the tray: {e}");
            }
        }
        docker(&["desktop", "start", "--timeout", "180"], 200)
            .await
            .map_err(|e| format!("couldn't start Docker: {e}"))?;
    }
    if docker(&["inspect", "-f", "{{.State.Running}}", CONTAINER], 15)
        .await
        .is_ok_and(|s| s == "true")
        && !STARTED_DESKTOP.load(Ordering::Relaxed)
    {
        return Ok(()); // already running for someone else: leave it alone on close too
    }
    STARTED_CONTAINER.store(true, Ordering::Relaxed);
    docker(&["start", CONTAINER], 60)
        .await
        .map(|_| ())
        .map_err(|e| format!("couldn't start the '{CONTAINER}' container: {e}"))
}

/// Stops the container and Docker if this app started them; Docker keeps running while other
/// containers use it.
pub async fn stop() {
    let _lock = lock().await;
    if STARTED_CONTAINER.load(Ordering::Relaxed) {
        let _ = docker(&["stop", "-t", "5", CONTAINER], 30).await;
    }
    if STARTED_DESKTOP.load(Ordering::Relaxed)
        && docker(&["ps", "-q"], 15)
            .await
            .is_ok_and(|ids| ids.is_empty())
    {
        let _ = docker(&["desktop", "stop", "--timeout", "60"], 70).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_setting_keeps_the_other_settings() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("settings-store.json");
        std::fs::write(&f, r#"{"AutoStart": false, "SettingsVersion": 46}"#).unwrap();
        start_in_tray(&f).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"AutoStart": false, "SettingsVersion": 46, "OpenUIOnStartupDisabled": true})
        );
        std::fs::write(&f, "not json").unwrap();
        assert!(start_in_tray(&f).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"not json");
    }

    #[test]
    fn only_local_searxng_is_managed() {
        assert!(is_local("http://localhost:8080"));
        assert!(is_local("http://127.0.0.1:8080/"));
        assert!(is_local("http://[::1]:8080"));
        assert!(!is_local("https://searx.example.org"));
        assert!(!is_local(""));
    }
}
