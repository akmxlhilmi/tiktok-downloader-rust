mod config;
mod db;
mod download;
mod profile;
mod search;
mod tools;
mod ui;
mod verify;
mod ytdlp;

use anyhow::{Context, Result};
use clap::Parser;
use config::{Config, Paths};
use download::{App, RunOpts};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Download all accessible video posts of TikTok profiles at the best available quality.
#[derive(Parser, Debug)]
#[command(name = "tiktok-downloader", version)]
struct Cli {
    /// Profile URL(s) or exact @username(s). Omit to open the menu.
    inputs: Vec<String>,
    /// Search profiles by username or display name (needs a configured provider).
    #[arg(long, value_name = "QUERY")]
    search: Option<String>,
    /// Output root for this run (a <username> folder is created inside).
    #[arg(long, value_name = "DIR")]
    output: Option<PathBuf>,
    /// Concurrent video downloads for this run (1-16).
    #[arg(long, value_name = "N")]
    jobs: Option<usize>,
    /// Retry failed, cancelled or interrupted videos from history.
    #[arg(long)]
    retry_failed: bool,
    /// List what would be downloaded without downloading.
    #[arg(long)]
    dry_run: bool,
    /// Only consider the first N posts of each profile (testing aid; run counts as incomplete).
    #[arg(long, value_name = "N")]
    limit: Option<u32>,
    /// Update yt-dlp and exit.
    #[arg(long)]
    update: bool,
    /// Do not ask for confirmation before a search-driven batch.
    #[arg(long, short)]
    yes: bool,
}

/// Exit codes: 0 ok, 1 failed or incomplete, 2 setup/usage error, 130 cancelled.
fn main() {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = match rt.block_on(real_main(cli)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[FAIL] {e:#}");
            2
        }
    };
    std::process::exit(code);
}

async fn real_main(cli: Cli) -> Result<i32> {
    let root = config::exe_dir()?;
    let mut cfg = Config::load_or_create(&root.join("config.toml"))?;
    if let Some(o) = &cli.output {
        let abs = if o.is_absolute() {
            o.clone()
        } else {
            std::env::current_dir()?.join(o)
        };
        cfg.app.output_dir = abs.to_string_lossy().into_owned();
    }
    if let Some(j) = cli.jobs {
        cfg.download.max_concurrent_downloads = j;
    }
    cfg.validate()?;
    let paths = Paths::new(&root, &cfg);
    paths.create_all()?;
    init_logging(&paths, &cfg)?;

    let tools = tools::Tools::locate(&root, &cfg)?;
    let (y, f, p) = tools.versions().await.context("checking tool versions")?;
    tracing::info!(yt_dlp = %y, ffmpeg = %f, ffprobe = %p, "tools");
    for w in tools::check_versions(&y, &f, &p, db::now().div_euclid(86_400))? {
        println!("[WARN] {w}");
        tracing::warn!("{w}");
    }

    let db = db::Db::open(&paths.data.join("downloader.db"))?;
    let interrupted = db.reset_interrupted()?;
    if interrupted > 0 {
        println!(
            "[INFO] {interrupted} video(s) were interrupted last time; use history / --retry-failed to resume."
        );
    }
    let mut app = App {
        cfg: Arc::new(cfg),
        paths: Arc::new(paths),
        tools: Arc::new(tools),
        db: Arc::new(Mutex::new(db)),
    };
    let opts = RunOpts {
        dry_run: cli.dry_run,
        limit: cli.limit,
    };

    if cli.update {
        println!("[INFO] yt-dlp {y} at {}", app.tools.yt_dlp.display());
        return Ok(match tools::update_yt_dlp(&app.tools).await {
            Ok(m) => {
                println!("[OK]   {m}");
                0
            }
            Err(e) => {
                println!("[FAIL] {e:#}");
                1
            }
        });
    }
    if cli.retry_failed {
        return Ok(download::retry_failed(&app, &opts).await?.exit_code());
    }
    if let Some(q) = cli.search {
        return ui::search_and_download(&app, Some(q), cli.yes, &opts).await;
    }
    if !cli.inputs.is_empty() {
        let mut profiles = vec![];
        for i in &cli.inputs {
            match profile::parse_input(i) {
                Ok(p) if !profiles.contains(&p) => profiles.push(p),
                Ok(_) => {}
                Err(e) => {
                    eprintln!("[FAIL] '{i}': {e}");
                    return Ok(2);
                }
            }
        }
        return Ok(download::run_profiles(&app, profiles, &opts)
            .await?
            .exit_code());
    }
    println!("[INFO] yt-dlp {y} | {f}");
    ui::main_menu(&mut app).await
}

fn init_logging(paths: &Paths, cfg: &Config) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.logs.join("downloader.log"))
        .context("opening log file")?;
    let filter = tracing_subscriber::EnvFilter::try_new(&cfg.logging.level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .init();
    Ok(())
}
