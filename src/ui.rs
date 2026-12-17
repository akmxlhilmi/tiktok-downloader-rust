//! Interactive menu (inquire) and the keyboard profile selector (crossterm).

use crate::config::{Config, Paths};
use crate::download::{self, App, RunOpts};
use crate::profile::{self, Profile, folder_name};
use crate::search::{self, ProfileSummary, SearchError};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::{cursor, execute, queue, terminal};
use inquire::{Confirm, CustomType, Select, Text};
use std::collections::HashSet;
use std::io::Write;
use std::sync::Arc;

pub async fn main_menu(app: &mut App) -> Result<i32> {
    let mut last = 0;
    loop {
        println!();
        println!("=============================================");
        println!(
            "       TIKTOK PROFILE DOWNLOADER v{}",
            env!("CARGO_PKG_VERSION")
        );
        println!("              Rust + yt-dlp");
        println!("=============================================");
        let opts = vec![
            "[1] Search TikTok username / display name",
            "[2] Enter profile URL or exact @username",
            "[3] Download history / resume failed jobs",
            "[4] Update yt-dlp",
            "[5] Settings",
            "[0] Exit",
        ];
        let Ok(choice) = Select::new("Select an option:", opts.clone())
            .with_page_size(6)
            .prompt()
        else {
            return Ok(last);
        };
        let r = match opts.iter().position(|o| *o == choice).unwrap_or(5) {
            0 => search_and_download(app, None, false, &RunOpts::default()).await,
            1 => enter_profiles(app).await,
            2 => history(app).await,
            3 => update(app).await,
            4 => settings(app).map(|_| 0),
            _ => return Ok(last),
        };
        match r {
            Ok(code) => last = code,
            Err(e) => println!("[FAIL] {e:#}"),
        }
    }
}

async fn enter_profiles(app: &App) -> Result<i32> {
    let recent = app.db(|d| d.recent_profiles(5))?;
    let help = if recent.is_empty() {
        "Separate several with spaces or commas".to_string()
    } else {
        format!(
            "Recent: {}",
            recent
                .iter()
                .map(|u| format!("@{u}"))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    let Ok(input) = Text::new("Profile URL or exact @username:")
        .with_help_message(&help)
        .prompt()
    else {
        return Ok(0);
    };
    let mut profiles = vec![];
    for part in input.split([',', ' ']).filter(|s| !s.trim().is_empty()) {
        match profile::parse_input(part) {
            Ok(p) if !profiles.contains(&p) => profiles.push(p),
            Ok(_) => {}
            Err(e) => {
                println!("[FAIL] '{part}': {e}");
                return Ok(2);
            }
        }
    }
    if profiles.is_empty() {
        return Ok(0);
    }
    Ok(download::run_profiles(app, profiles, &RunOpts::default())
        .await?
        .exit_code())
}

/// Search, select and (after confirmation) download. Falls back to exact input.
pub async fn search_and_download(
    app: &App,
    query: Option<String>,
    assume_yes: bool,
    opts: &RunOpts,
) -> Result<i32> {
    let Some(profiles) = search_flow(app, query).await? else {
        return Ok(0);
    };
    if profiles.is_empty() {
        return Ok(0);
    }
    println!("\nSelected profile(s):");
    for p in &profiles {
        let dir = app
            .db(|d| d.assign_profile(&p.username, &p.canonical_url, &folder_name(&p.username)))?
            .output_dir;
        println!(
            "  @{:<26} -> {}",
            p.username,
            app.paths.output.join(dir).display()
        );
    }
    println!("  Content: video only | Quality: highest available");
    if !assume_yes
        && !Confirm::new("Start download?")
            .with_default(true)
            .prompt()
            .unwrap_or(false)
    {
        return Ok(0);
    }
    Ok(download::run_profiles(app, profiles, opts)
        .await?
        .exit_code())
}

fn exact_fallback() -> Option<Vec<Profile>> {
    let input = Text::new("Exact @username or profile URL (Esc to go back):")
        .prompt()
        .ok()?;
    match profile::parse_input(&input) {
        Ok(p) => Some(vec![p]),
        Err(e) => {
            println!("[FAIL] {e}");
            None
        }
    }
}

enum OnError {
    Retry,
    Exact,
    Back,
}

fn ask_after_error() -> OnError {
    let opts = vec!["Retry", "Enter exact @username / profile URL", "Back"];
    match Select::new("What next?", opts).prompt().as_deref() {
        Ok("Retry") => OnError::Retry,
        Ok("Back") | Err(_) => OnError::Back,
        Ok(_) => OnError::Exact,
    }
}

async fn search_flow(app: &App, query: Option<String>) -> Result<Option<Vec<Profile>>> {
    let cfg = &app.cfg.search;
    let provider = match search::provider_from_config(cfg) {
        Ok(p) => p,
        Err(e) => {
            println!("[INFO] {e}");
            println!("[INFO] You can still enter an exact @username or profile URL.");
            return Ok(exact_fallback());
        }
    };
    let query = match query {
        Some(q) => q,
        None => {
            let recent = app.db(|d| d.recent_searches(cfg.recent_search_limit))?;
            let pick = if recent.is_empty() {
                None
            } else {
                let mut opts = vec!["(new search)".to_string()];
                opts.extend(recent);
                match Select::new("Recent searches:", opts).prompt() {
                    Ok(s) if s != "(new search)" => Some(s),
                    Ok(_) => None,
                    Err(_) => return Ok(None),
                }
            };
            match pick {
                Some(q) => q,
                None => match Text::new("Search username or display name:").prompt() {
                    Ok(q) => q,
                    Err(_) => return Ok(None),
                },
            }
        }
    };
    let query = query.trim().to_string();
    if query.is_empty() {
        return Ok(None);
    }
    app.db(|d| d.add_search(&query, provider.name(), cfg.recent_search_limit))?;
    println!(
        "[INFO] Searching via {} (web index results; may be incomplete or stale)...",
        provider.name()
    );

    let mut results: Vec<ProfileSummary> = vec![];
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut first = true;
    loop {
        if first || cursor.is_some() {
            match search::search_with_retry(provider.as_ref(), &query, cursor.as_deref(), cfg).await
            {
                Ok(page) => {
                    let page = search::rank_and_dedupe(page, &query, &mut seen);
                    results.extend(page.profiles);
                    cursor = page.next_cursor;
                }
                Err(e) => {
                    println!("[FAIL] {e}");
                    match (e, ask_after_error()) {
                        (_, OnError::Retry) => continue,
                        (_, OnError::Exact) => return Ok(exact_fallback()),
                        (SearchError::Disabled, _) | (_, OnError::Back) => return Ok(None),
                    }
                }
            }
            first = false;
        }
        if results.is_empty() {
            println!("[INFO] No profiles found for '{query}'.");
            return Ok(match ask_after_error() {
                OnError::Retry => {
                    first = true;
                    continue;
                }
                OnError::Exact => exact_fallback(),
                OnError::Back => None,
            });
        }
        // Exact match first across all loaded pages.
        let q = query.trim_start_matches('@').to_ascii_lowercase();
        results.sort_by_key(|p| p.username != q);
        match select_profiles(&results, cursor.is_some())? {
            Pick::Selected(idx) => {
                let out = idx
                    .into_iter()
                    .filter_map(|i| profile::from_username(&results[i].username).ok())
                    .collect();
                return Ok(Some(out));
            }
            Pick::LoadMore => continue,
            Pick::Back => return Ok(None),
        }
    }
}

pub enum Pick {
    Selected(Vec<usize>),
    LoadMore,
    Back,
}

fn fmt_count(n: Option<u64>) -> String {
    match n {
        None => "Unknown".into(),
        Some(n) if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        Some(n) if n >= 1_000 => format!("{:.1}K", n as f64 / 1e3),
        Some(n) => n.to_string(),
    }
}

struct RawGuard;
impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(
            std::io::stdout(),
            cursor::Show,
            terminal::LeaveAlternateScreen
        );
    }
}

/// Up/Down navigate, Space toggles, Enter confirms (highlighted row if none
/// checked), Esc goes back.
pub fn select_profiles(items: &[ProfileSummary], has_more: bool) -> Result<Pick> {
    let mut out = std::io::stdout();
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide)?;
    terminal::enable_raw_mode()?;
    let _guard = RawGuard;
    let rows = items.len() + usize::from(has_more);
    let mut pos = 0usize;
    let mut checked = vec![false; items.len()];
    loop {
        let (_, h) = terminal::size().unwrap_or((80, 24));
        let visible = (h as usize).saturating_sub(7).max(3);
        let start = pos.saturating_sub(visible - 1);
        queue!(
            out,
            terminal::Clear(terminal::ClearType::All),
            cursor::MoveTo(0, 0)
        )?;
        write!(
            out,
            "Select profile(s):  (search results from a web index)\r\n"
        )?;
        for i in start..rows.min(start + visible) {
            let arrow = if i == pos { ">" } else { " " };
            if i == items.len() {
                write!(out, " {arrow}     -- load more results --\r\n")?;
                continue;
            }
            let p = &items[i];
            let mut line = format!(
                " {arrow} [{}] {:<22} @{:<25} {} followers",
                if checked[i] { "x" } else { " " },
                p.display_name
                    .as_deref()
                    .unwrap_or("Unknown")
                    .chars()
                    .take(22)
                    .collect::<String>(),
                p.username,
                fmt_count(p.follower_count)
            );
            if p.video_count.is_some() {
                line.push_str(&format!(", {} posts", fmt_count(p.video_count)));
            }
            if p.verified == Some(true) {
                line.push_str("  [verified]");
            }
            write!(out, "{line}\r\n")?;
        }
        let url = items.get(pos).map(|p| p.profile_url.as_str()).unwrap_or("");
        write!(out, "\r\n  {url}\r\n")?;
        write!(
            out,
            "\r\nUp/Down: Navigate | Space: Toggle selection\r\nEnter: Confirm | Esc: Back\r\n"
        )?;
        out.flush()?;
        let Event::Key(k) = event::read()? else {
            continue;
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        match k.code {
            KeyCode::Up => pos = pos.checked_sub(1).unwrap_or(rows - 1),
            KeyCode::Down => pos = (pos + 1) % rows,
            KeyCode::Char(' ') if pos < items.len() => checked[pos] = !checked[pos],
            KeyCode::Enter => {
                let sel: Vec<usize> = (0..items.len()).filter(|i| checked[*i]).collect();
                return Ok(if !sel.is_empty() {
                    Pick::Selected(sel)
                } else if pos == items.len() {
                    Pick::LoadMore
                } else {
                    Pick::Selected(vec![pos])
                });
            }
            KeyCode::Esc => return Ok(Pick::Back),
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(Pick::Back);
            }
            _ => {}
        }
    }
}

async fn history(app: &App) -> Result<i32> {
    println!("\nRecent download sessions:");
    let sessions = app.db(|d| d.recent_sessions(15))?;
    if sessions.is_empty() {
        println!("  (none yet)");
    }
    for s in sessions {
        println!("  {s}");
    }
    let searches = app.db(|d| d.recent_searches(10))?;
    if !searches.is_empty() {
        println!("\nRecent searches: {}", searches.join(", "));
    }
    let pending = app.db(|d| d.profiles_with_retryable())?;
    if pending.is_empty() {
        println!("\nNo failed or unfinished jobs.");
        return Ok(0);
    }
    println!("\nUnfinished / failed videos:");
    for (p, n) in &pending {
        println!("  @{:<26} {n}", p.username);
    }
    if Confirm::new("Retry / resume them now?")
        .with_default(true)
        .prompt()
        .unwrap_or(false)
    {
        return Ok(download::retry_failed(app, &RunOpts::default())
            .await?
            .exit_code());
    }
    Ok(0)
}

async fn update(app: &App) -> Result<i32> {
    println!("[INFO] Current yt-dlp: {}", app.tools.yt_dlp.display());
    match crate::tools::update_yt_dlp(&app.tools).await {
        Ok(msg) => {
            println!("[OK]   {msg}");
            Ok(0)
        }
        Err(e) => {
            println!("[FAIL] {e:#}");
            Ok(1)
        }
    }
}

fn settings(app: &mut App) -> Result<()> {
    let mut cfg: Config = (*app.cfg).clone();
    loop {
        let d = &cfg.download;
        let opts = vec![
            format!("Output folder ............ {}", cfg.app.output_dir),
            format!("Concurrent downloads ..... {}", d.max_concurrent_downloads),
            format!("yt-dlp retries ........... {}", d.retries),
            format!("Job retries .............. {}", d.job_retries),
            format!("Verify files (ffprobe) ... {}", d.verify_files),
            format!("Search provider .......... {}", cfg.search.provider),
            format!("Search results per page .. {}", cfg.search.page_size),
            format!("Search timeout (s) ....... {}", cfg.search.timeout_seconds),
            format!("Search retries ........... {}", cfg.search.max_retries),
            format!(
                "Job start spacing (ms) ... {}-{}",
                d.min_start_interval_ms, d.max_start_interval_ms
            ),
            "Save and return".to_string(),
            "Discard changes".to_string(),
        ];
        let Ok(choice) = Select::new("Settings:", opts.clone())
            .with_page_size(12)
            .prompt()
        else {
            return Ok(());
        };
        match opts.iter().position(|o| *o == choice).unwrap_or(11) {
            0 => {
                if let Ok(v) =
                    Text::new("Output folder (absolute, or relative to the program folder):")
                        .with_default(&cfg.app.output_dir)
                        .prompt()
                {
                    cfg.app.output_dir = v;
                }
            }
            1 => {
                if let Ok(v) = CustomType::<usize>::new("Concurrent downloads (1-16):")
                    .with_default(cfg.download.max_concurrent_downloads)
                    .prompt()
                {
                    cfg.download.max_concurrent_downloads = v;
                }
            }
            2 => {
                if let Ok(v) = CustomType::<u32>::new("yt-dlp retries:")
                    .with_default(cfg.download.retries)
                    .prompt()
                {
                    cfg.download.retries = v;
                    cfg.download.fragment_retries = v;
                }
            }
            3 => {
                if let Ok(v) = CustomType::<u32>::new("Job retries:")
                    .with_default(cfg.download.job_retries)
                    .prompt()
                {
                    cfg.download.job_retries = v;
                }
            }
            4 => cfg.download.verify_files = !cfg.download.verify_files,
            5 => {
                if let Ok(v) = Select::new("Search provider:", vec!["disabled", "brave"]).prompt() {
                    cfg.search.provider = v.into();
                    if v == "brave" {
                        println!(
                            "[INFO] Set the {} environment variable to your Brave Search API key (never stored in config).",
                            search::BRAVE_KEY_ENV
                        );
                    }
                }
            }
            6 => {
                if let Ok(v) = CustomType::<u32>::new("Search results per page (1-20):")
                    .with_default(cfg.search.page_size)
                    .prompt()
                {
                    cfg.search.page_size = v;
                }
            }
            7 => {
                if let Ok(v) = CustomType::<u64>::new("Search timeout in seconds:")
                    .with_default(cfg.search.timeout_seconds)
                    .prompt()
                {
                    cfg.search.timeout_seconds = v;
                }
            }
            8 => {
                if let Ok(v) = CustomType::<u32>::new("Search retries (0-10):")
                    .with_default(cfg.search.max_retries)
                    .prompt()
                {
                    cfg.search.max_retries = v;
                }
            }
            9 => {
                let min = CustomType::<u64>::new("Minimum gap between job starts (ms):")
                    .with_default(cfg.download.min_start_interval_ms)
                    .prompt();
                let max = CustomType::<u64>::new("Maximum gap between job starts (ms):")
                    .with_default(cfg.download.max_start_interval_ms)
                    .prompt();
                if let (Ok(a), Ok(b)) = (min, max) {
                    cfg.download.min_start_interval_ms = a;
                    cfg.download.max_start_interval_ms = b;
                }
            }
            10 => {
                if let Err(e) = cfg.validate() {
                    println!("[FAIL] {e}");
                    continue;
                }
                let paths = Paths::new(&app.paths.root, &cfg);
                if let Err(e) = paths.create_all() {
                    println!("[FAIL] {e:#}");
                    continue;
                }
                cfg.save(&app.paths.config)?;
                app.cfg = Arc::new(cfg);
                app.paths = Arc::new(paths);
                println!("[OK]   Settings saved.");
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_never_invented() {
        assert_eq!(fmt_count(None), "Unknown");
        assert_eq!(fmt_count(Some(125_400)), "125.4K");
        assert_eq!(fmt_count(Some(2_500_000)), "2.5M");
        assert_eq!(fmt_count(Some(999)), "999");
    }
}
