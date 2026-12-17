//! Runs the local SearXNG container while the app is open, through the Docker CLI:
//! starts Docker Desktop (no window) if needed on launch, and stops it again on close.

use crate::tools::command;
use std::path::Path;
use std::time::Duration;

/// shortcut: the container name is fixed; make it a setting if users run several instances.
pub const CONTAINER: &str = "searxng";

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

/// Starts Docker (if it isn't running) and the SearXNG container.
pub async fn start() -> Result<(), String> {
    if docker(&["info", "--format", "{{.ServerVersion}}"], 20)
        .await
        .is_err()
    {
        docker(&["desktop", "start", "--timeout", "180"], 200)
            .await
            .map_err(|e| format!("couldn't start Docker: {e}"))?;
    }
    docker(&["start", CONTAINER], 60)
        .await
        .map(|_| ())
        .map_err(|e| format!("couldn't start the '{CONTAINER}' container: {e}"))
}

/// Stops the container, then Docker itself unless other containers are still running.
pub async fn stop() {
    let _ = docker(&["stop", "-t", "5", CONTAINER], 30).await;
    if docker(&["ps", "-q"], 15)
        .await
        .is_ok_and(|ids| ids.is_empty())
    {
        let _ = docker(&["desktop", "stop", "--detach"], 20).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_searxng_is_managed() {
        assert!(is_local("http://localhost:8080"));
        assert!(is_local("http://127.0.0.1:8080/"));
        assert!(is_local("http://[::1]:8080"));
        assert!(!is_local("https://searx.example.org"));
        assert!(!is_local(""));
    }
}
