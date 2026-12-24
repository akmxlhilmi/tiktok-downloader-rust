//! The user's own TikTok login: signed in on TikTok's page in a separate window, kept in
//! Windows Credential Manager, and handed to yt-dlp as cookies.

use crate::search::{secret, store_secret};
use crate::tools::command;
use eframe::egui;
use std::time::{Duration, Instant};

const SECRET: (&str, &str) = ("tiktok-login", "TIKTOK_LOGIN");
/// Starts the app as the login window instead of the downloader.
pub const ARG: &str = "--login-window";

/// Only what identifies the session: a credential holds at most 1280 characters.
const COOKIES: [&str; 7] = [
    "sessionid",
    "sessionid_ss",
    "sid_tt",
    "sid_guard",
    "uid_tt",
    "tt-target-idc",
    "ttwid",
];

pub fn saved() -> bool {
    secret(SECRET).is_some()
}

pub fn log_out() -> Result<(), String> {
    store_secret(SECRET, "")
}

/// The saved login as a Netscape cookie file for yt-dlp.
pub fn cookie_file() -> Option<String> {
    secret(SECRET).map(|s| netscape(&s))
}

fn netscape(saved: &str) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for (name, value) in saved.split("; ").filter_map(|c| c.split_once('=')) {
        out.push_str(&format!(".tiktok.com\tTRUE\t/\tTRUE\t0\t{name}\t{value}\n"));
    }
    out
}

/// "name=value; …" once the session cookie exists, which is only after a completed login.
fn session<'a>(cookies: impl Iterator<Item = (&'a str, &'a str)>) -> Option<String> {
    let kept: Vec<_> = cookies
        .filter(|(n, v)| {
            COOKIES.contains(n)
                && !v.is_empty()
                && v.chars().all(|c| c.is_ascii_graphic() && c != ';')
        })
        .collect();
    kept.iter().any(|(n, _)| *n == "sessionid").then(|| {
        kept.iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    })
}

/// Opens the login window and waits until it is closed.
pub async fn log_in() -> anyhow::Result<String> {
    let dir = std::env::temp_dir().join(format!("tiktok-downloader-login-{}", std::process::id()));
    let out = command(&std::env::current_exe()?)
        .arg(ARG)
        .arg(&dir)
        .output()
        .await?;
    // The browser processes let go of the folder shortly after the window closes.
    for _ in 0..20 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("the login window failed: {}", err.trim());
    }
    if !saved() {
        anyhow::bail!("not logged in: the window was closed before the login finished.");
    }
    Ok("Logged in to TikTok.".into())
}

struct Window {
    web: wry::WebView,
    checked: Instant,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl eframe::App for Window {
    // The page covers the whole window: there is nothing to draw.
    fn ui(&mut self, _ui: &mut egui::Ui, _frame: &mut eframe::Frame) {}

    // Not in `ui`, which is skipped while the window counts as hidden behind the page.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_secs(1));
        if self.checked.elapsed() < Duration::from_secs(1) {
            return;
        }
        let found = self
            .web
            .cookies_for_url("https://www.tiktok.com")
            .ok()
            .and_then(|c| session(c.iter().map(|c| (c.name(), c.value()))));
        self.checked = Instant::now();
        if let Some(login) = found {
            if let Err(e) = store_secret(SECRET, &login) {
                *self.error.lock().unwrap() = Some(format!("could not save the login: {e}"));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// Runs the login window; its private browser profile lives in `dir`, deleted by `log_in`.
pub fn run_window(dir: std::path::PathBuf) -> Result<(), String> {
    let error = std::sync::Arc::new(std::sync::Mutex::new(None));
    let shared = error.clone();
    eframe::run_native(
        "TikTok Login",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title("Log in to TikTok - this window closes by itself when you're done")
                .with_inner_size([900.0, 760.0]),
            ..Default::default()
        },
        Box::new(move |cc| {
            let mut context = wry::WebContext::new(Some(dir));
            let web = wry::WebViewBuilder::new_with_web_context(&mut context)
                .with_incognito(true)
                .with_url("https://www.tiktok.com/login")
                .build(cc)?;
            Ok(Box::new(Window {
                web,
                checked: Instant::now(),
                error: shared,
            }))
        }),
    )
    .map_err(|e| e.to_string())?;
    error.lock().unwrap().take().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_needs_a_session_and_keeps_only_known_cookies() {
        assert_eq!(session([("ttwid", "a")].into_iter()), None);
        assert_eq!(session([("sessionid", "")].into_iter()), None);
        assert_eq!(session([("sessionid", "a\tb")].into_iter()), None);
        let s = session([("other", "x"), ("sessionid", "ab=1"), ("ttwid", "1%7C")].into_iter());
        assert_eq!(s.as_deref(), Some("sessionid=ab=1; ttwid=1%7C"));
        assert_eq!(
            netscape(&s.unwrap()),
            "# Netscape HTTP Cookie File\n\
             .tiktok.com\tTRUE\t/\tTRUE\t0\tsessionid\tab=1\n\
             .tiktok.com\tTRUE\t/\tTRUE\t0\tttwid\t1%7C\n"
        );
    }
}
