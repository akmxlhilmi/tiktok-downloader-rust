//! The user's own TikTok login: signed in on TikTok's page in a separate window, kept in
//! Windows Credential Manager, and handed to yt-dlp as cookies. The same window, hidden, looks up
//! an account's channel id where yt-dlp can't read the profile page.

use crate::search::{secret, store_secret};
use crate::tools::{Cancel, command};
use crate::ytdlp::{ErrKind, JobError, parse_channel};
use eframe::egui;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const SECRET: (&str, &str) = ("tiktok-login", ""); // no environment variable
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

fn pairs(saved: &str) -> impl Iterator<Item = (&str, &str)> {
    saved.split("; ").filter_map(|c| c.split_once('='))
}

fn netscape(saved: &str) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for (name, value) in pairs(saved) {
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

/// Runs the window as its own process and waits until it is closed. `user` looks up that
/// account's channel id in a hidden window instead of logging in. `stop` closes it early.
async fn window(
    user: Option<&str>,
    stop: impl Future<Output = ()>,
) -> std::io::Result<std::process::Output> {
    // Its own folder per use: a login window can be open during a lookup.
    let dir = std::env::temp_dir().join(format!(
        "tiktok-downloader-login-{}-{}",
        user.unwrap_or("window"),
        std::process::id()
    ));
    let run = command(&std::env::current_exe()?)
        .arg(ARG)
        .arg(&dir)
        .args(user)
        .output();
    let out = tokio::select! {
        out = run => out,
        _ = stop => Err(std::io::ErrorKind::Interrupted.into()),
    };
    // The browser processes let go of the folder shortly after the window closes.
    for _ in 0..20 {
        if !dir.exists() || std::fs::remove_dir_all(&dir).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    out
}

/// The account's channel id, read from its profile page in a hidden browser window with the
/// user's login, if there is one.
pub async fn channel_id(username: &str, cancel: &Cancel) -> Result<String, JobError> {
    let mut stop = cancel.clone();
    let out = window(Some(username), stop.wait()).await;
    if cancel.is_set() {
        return Err(JobError::cancelled());
    }
    let fail = |e: String| JobError::new(ErrKind::Transient, e);
    let out = out.map_err(|e| fail(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(fail(err.trim().to_string()));
    }
    parse_channel(&String::from_utf8_lossy(&out.stdout), username).map_err(fail)
}

/// Opens the login window and waits until it is closed.
pub async fn log_in() -> anyhow::Result<String> {
    let out = window(None, std::future::pending()).await?;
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
    lookup: Option<Lookup>,
    checked: Instant,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl eframe::App for Window {
    // The page covers the whole window: there is nothing to draw.
    fn ui(&mut self, _ui: &mut egui::Ui, _frame: &mut eframe::Frame) {}

    // Not in `ui`, which is skipped while the window counts as hidden behind the page.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.lookup.is_some() {
            return self.look_up(ctx);
        }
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

struct Lookup {
    started: Instant,
    tx: Sender<String>,
    rx: Receiver<String>,
}

/// "username channel-id" from the data TikTok puts in the profile page, "none" if it has no such
/// account, empty while the page isn't there yet.
const PROFILE_DATA: &str = r#"(() => {
    const e = document.getElementById("__UNIVERSAL_DATA_FOR_REHYDRATION__");
    const d = e && JSON.parse(e.textContent).__DEFAULT_SCOPE__?.["webapp.user-detail"];
    const u = d?.userInfo?.user;
    return u?.secUid ? u.uniqueId + " " + u.secUid : d?.statusCode ? "none" : "";
})()"#;

impl Window {
    fn look_up(&mut self, ctx: &egui::Context) {
        // eframe shows every window after its first frame, whatever the builder says.
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        ctx.request_repaint_after(Duration::from_millis(500));
        // Closing takes one more frame, which must not print a second answer.
        if ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        let Some(l) = &self.lookup else { return };
        let found =
            l.rx.try_iter()
                .filter_map(|s| serde_json::from_str::<String>(&s).ok())
                .find(|s| !s.is_empty());
        if let Some(line) = found.as_ref().filter(|s| *s != "none") {
            println!("{line}");
        } else if found.is_some() || l.started.elapsed() > Duration::from_secs(30) {
            *self.error.lock().unwrap() = Some("TikTok's profile page didn't show it".into());
        } else {
            if self.checked.elapsed() >= Duration::from_millis(500) {
                self.checked = Instant::now();
                let tx = l.tx.clone();
                let _ = self
                    .web
                    .evaluate_script_with_callback(PROFILE_DATA, move |s| {
                        let _ = tx.send(s);
                    });
            }
            return;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// Runs the login window, or a hidden one that looks up `user`. Its private browser profile lives
/// in `dir`, which `window` deletes.
pub fn run_window(dir: std::path::PathBuf, user: Option<String>) -> Result<(), String> {
    let error = std::sync::Arc::new(std::sync::Mutex::new(None));
    let shared = error.clone();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Log in to TikTok - this window closes by itself when you're done")
        .with_inner_size([900.0, 760.0]);
    if user.is_some() {
        // Off screen for the one frame before `look_up` hides it.
        viewport = viewport
            .with_position([-20000.0, -20000.0])
            .with_active(false)
            .with_taskbar(false);
    }
    eframe::run_native(
        "TikTok Login",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(move |cc| {
            let mut context = wry::WebContext::new(Some(dir));
            let web = wry::WebViewBuilder::new_with_web_context(&mut context)
                .with_incognito(true)
                .build(cc)?;
            let lookup = user.map(|user| {
                let (tx, rx) = channel();
                let page = format!("https://www.tiktok.com/@{user}");
                (
                    page,
                    Lookup {
                        started: Instant::now(),
                        tx,
                        rx,
                    },
                )
            });
            if lookup.is_some() {
                let login = secret(SECRET).unwrap_or_default();
                for (n, v) in pairs(&login) {
                    let c = wry::cookie::Cookie::build((n, v))
                        .domain("www.tiktok.com")
                        .path("/")
                        .secure(true)
                        .http_only(true)
                        .build();
                    web.set_cookie(&c)?;
                }
            }
            let (page, lookup) = match lookup {
                Some((page, l)) => (page, Some(l)),
                None => ("https://www.tiktok.com/login".into(), None),
            };
            web.load_url(&page)?;
            Ok(Box::new(Window {
                web,
                lookup,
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

    #[test]
    fn lookup_output_and_saved_cookies_parse() {
        let id = "MS4wLjABAAAAab-c_9";
        assert_eq!(
            parse_channel(&format!("Alex.A {id}\r\n"), "alex.a").as_deref(),
            Ok(id)
        );
        assert!(parse_channel("alex.a undefined\n", "alex.a").is_err());
        assert_eq!(pairs("").count(), 0);
        assert_eq!(
            pairs("junk; sessionid=a=b").collect::<Vec<_>>(),
            [("sessionid", "a=b")]
        );
    }
}
