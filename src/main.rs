#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod db;
mod docker;
mod download;
mod gui;
mod login;
mod profile;
mod search;
mod tools;
mod verify;
mod ytdlp;

use anyhow::{Context, Result};
use config::{Config, Paths};
use download::App;
use std::sync::{Arc, Mutex};

fn main() -> eframe::Result {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == login::ARG)
        && let Some(dir) = args.next()
    {
        let user = args.next().map(|u| u.to_string_lossy().into_owned());
        if let Err(e) = login::run_window(dir.into(), user) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    // Setup errors (bad config, missing tools) are shown in the window instead of a console.
    let core = rt.block_on(setup()).map_err(|e| format!("{e:#}"));
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title("TikTok Downloader (Rust)")
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([900.0, 560.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(gui::ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }
    eframe::run_native(
        "TikTok Downloader",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(gui::Gui::new(cc, core, rt)))),
    )
}

async fn setup() -> Result<(App, (String, String, String))> {
    let root = config::exe_dir()?;
    let cfg = Config::load_or_create(&root.join("config.toml"))?;
    cfg.validate()?;
    let paths = Paths::new(&root, &cfg);
    paths.create_all()?;
    remove_login_leftovers(&paths.staging);
    init_logging(&paths, &cfg)?;

    let tools = tools::Tools::locate(&root, &cfg)?;
    let versions = tools.versions().await.context("checking tool versions")?;
    let (y, f, p) = &versions;
    tracing::info!(yt_dlp = %y, ffmpeg = %f, ffprobe = %p, "tools");
    for w in tools::check_versions(y, f, p, db::now().div_euclid(86_400))? {
        tracing::warn!("{w}");
    }

    let db = db::Db::open(&paths.data.join("downloader.db"))?;
    let interrupted = db.reset_interrupted()?;
    if interrupted > 0 {
        tracing::info!("{interrupted} video(s) were interrupted last time");
    }
    let app = App {
        cfg: Arc::new(cfg),
        paths: Arc::new(paths),
        tools: Arc::new(tools),
        db: Arc::new(Mutex::new(db)),
        events: None,
    };
    Ok((app, versions))
}

/// Copies of the TikTok login that a crash or kill left behind.
fn remove_login_leftovers(staging: &std::path::Path) {
    let list = |d: &std::path::Path| std::fs::read_dir(d).into_iter().flatten().flatten();
    for f in list(&std::env::temp_dir()) {
        let name = f.file_name().to_string_lossy().into_owned();
        if name.starts_with("tiktok-downloader-login-") {
            // A cookie copy, or a login window's browser folder (locked while still in use).
            let _ = std::fs::remove_file(f.path());
            let _ = std::fs::remove_dir_all(f.path());
        }
    }
    for post in list(staging).flat_map(|user| list(&user.path())) {
        let _ = std::fs::remove_file(post.path().join("info.json"));
    }
}

fn init_logging(paths: &Paths, cfg: &Config) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.logs.join("downloader.log"))
        .context("opening log file")?;
    let filter = tracing_subscriber::EnvFilter::try_new(format!(
        "{},wgpu_hal=warn,wgpu_core=warn,egui_wgpu=warn,naga=warn",
        cfg.logging.level
    ))
    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .init();
    Ok(())
}
