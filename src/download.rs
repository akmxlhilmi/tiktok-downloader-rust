//! Batch orchestration: enumeration, reconciliation, the global worker pool,
//! verification, safe commits and summaries.

use crate::config::{Config, Paths};
use crate::db::{Counters, Db, MediaInfo, ProfileRow, VideoRow};
use crate::profile::{Profile, folder_name};
use crate::tools::{Cancel, Tools};
use crate::verify;
use crate::ytdlp::{self, Candidate, ErrKind, FlatEntry, JobError, PostKind};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub paths: Arc<Paths>,
    pub tools: Arc<Tools>,
    pub db: Arc<Mutex<Db>>,
    /// Where progress events go (the GUI); None discards them.
    pub events: Option<std::sync::mpsc::Sender<Event>>,
}

impl App {
    pub fn db<R>(&self, f: impl FnOnce(&Db) -> Result<R>) -> Result<R> {
        let guard = self.db.lock().unwrap_or_else(|p| p.into_inner());
        f(&guard)
    }

    pub fn emit(&self, e: Event) {
        if let Some(tx) = &self.events {
            let _ = tx.send(e);
        }
    }

    fn log(&self, line: impl Into<String>) {
        self.emit(Event::Log(line.into()));
    }
}

/// Progress reported by the engine to the user interface.
#[derive(Clone, Debug)]
pub enum Event {
    /// A tagged status line such as "[OK] ..." or "[WARN] ...".
    Log(String),
    ProfileStarted {
        username: String,
    },
    Scanning {
        username: String,
        found: usize,
    },
    Queued {
        username: String,
        discovered: i64,
        to_download: usize,
        already: i64,
        complete: bool,
    },
    JobState {
        username: String,
        post_id: String,
        state: String,
    },
    JobProgress {
        username: String,
        post_id: String,
        downloaded: u64,
        total: Option<u64>,
        speed: Option<f64>,
    },
    JobDone {
        username: String,
        post_id: String,
        ok: bool,
        bytes: i64,
    },
    ProfileFinished {
        username: String,
        counters: Counters,
        complete: bool,
        error: Option<String>,
    },
    BatchFinished {
        totals: Counters,
        cancelled: bool,
        failed: bool,
        incomplete: bool,
    },
}

pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.2} {}", UNITS[i])
    }
}

#[derive(Clone, Debug, Default)]
pub struct RunOpts {
    pub dry_run: bool,
    /// Testing aid: only the first N listed posts (marks discovery incomplete).
    pub limit: Option<u32>,
}

#[derive(Debug, Default)]
pub struct BatchResult {
    pub failed: bool,
    pub incomplete: bool,
    pub cancelled: bool,
}

impl BatchResult {}

enum Source {
    Enumerate,
    Retry(Vec<VideoRow>),
}

/// Downloads the given profiles in order with one global worker pool.
pub async fn run_profiles(
    app: &App,
    profiles: Vec<Profile>,
    opts: &RunOpts,
    cancel: &Cancel,
) -> Result<BatchResult> {
    let jobs = profiles
        .into_iter()
        .map(|p| (p, Source::Enumerate))
        .collect();
    run(app, jobs, opts, cancel).await
}

/// Retries failed, cancelled, missing or interrupted videos without re-enumerating.
pub async fn retry_failed(app: &App, opts: &RunOpts, cancel: &Cancel) -> Result<BatchResult> {
    let list = app.db(|d| d.profiles_with_retryable())?;
    if list.is_empty() {
        app.log("[OK]   Nothing to retry.");
        app.emit(Event::BatchFinished {
            totals: Counters::default(),
            cancelled: false,
            failed: false,
            incomplete: false,
        });
        return Ok(BatchResult::default());
    }
    let mut jobs = vec![];
    for (p, _) in list {
        let rows = app.db(|d| d.retryable_videos(p.id))?;
        jobs.push((
            Profile {
                username: p.username.clone(),
                canonical_url: p.canonical_url.clone(),
                video_url: None,
            },
            Source::Retry(rows),
        ));
    }
    run(app, jobs, opts, cancel).await
}

async fn run(
    app: &App,
    jobs: Vec<(Profile, Source)>,
    opts: &RunOpts,
    cancel: &Cancel,
) -> Result<BatchResult> {
    let cancel = cancel.clone();
    let session = app.db(|d| d.start_session())?;
    let sem = Arc::new(Semaphore::new(app.cfg.download.max_concurrent_downloads));
    let limit = Arc::new(AtomicUsize::new(app.cfg.download.max_concurrent_downloads));
    let excess = Arc::new(AtomicUsize::new(0));
    let limiter = Arc::new(Limiter::new(
        app.cfg.download.min_start_interval_ms,
        app.cfg.download.max_start_interval_ms,
    ));
    let total = jobs.len();
    let mut result = BatchResult::default();
    let mut all = Counters::default();
    for (i, (profile, source)) in jobs.into_iter().enumerate() {
        if cancel.is_set() {
            result.cancelled = true;
            break;
        }
        let pool = Pool {
            sem: sem.clone(),
            limit: limit.clone(),
            excess: excess.clone(),
            limiter: limiter.clone(),
        };
        match process_profile(
            app,
            session,
            i + 1,
            total,
            &profile,
            source,
            opts,
            &cancel,
            pool,
        )
        .await
        {
            Ok(r) => {
                result.failed |= r.counters.failed > 0 || r.list_failed;
                result.incomplete |= !r.discovery_complete;
                result.cancelled |= r.counters.cancelled > 0 || cancel.is_set();
                add(&mut all, &r.counters);
            }
            Err(e) => {
                app.log(format!("[FAIL] @{}: {e:#}", profile.username));
                app.emit(Event::ProfileFinished {
                    username: profile.username.clone(),
                    counters: Counters::default(),
                    complete: false,
                    error: Some(format!("{e:#}")),
                });
                tracing::error!(profile = %profile.username, "{e:#}");
                result.failed = true;
            }
        }
    }
    let status = if result.cancelled {
        "cancelled"
    } else if result.failed {
        "failed"
    } else if result.incomplete {
        "incomplete"
    } else {
        "completed"
    };
    app.db(|d| d.finish_session(session, status, !result.incomplete, &all))?;
    app.log(format!(
        "[INFO] Batch finished ({status}): {total} profile(s), {} newly verified, {} failed, {} added",
        all.verified,
        all.failed,
        human_bytes(all.bytes_added as u64)
    ));
    app.emit(Event::BatchFinished {
        totals: all,
        cancelled: result.cancelled,
        failed: result.failed,
        incomplete: result.incomplete,
    });
    Ok(result)
}

fn add(a: &mut Counters, b: &Counters) {
    a.discovered += b.discovered;
    a.video_posts += b.video_posts;
    a.nonvideo += b.nonvideo;
    a.unavailable += b.unavailable;
    a.already += b.already;
    a.verified += b.verified;
    a.failed += b.failed;
    a.cancelled += b.cancelled;
    a.bytes_added += b.bytes_added;
}

#[derive(Clone)]
struct Pool {
    sem: Arc<Semaphore>,
    limit: Arc<AtomicUsize>,
    /// Workers to retire: the next jobs to finish keep their permits out of the pool.
    excess: Arc<AtomicUsize>,
    limiter: Arc<Limiter>,
}

impl Pool {
    fn release(&self, permit: tokio::sync::OwnedSemaphorePermit) {
        let retire = self
            .excess
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if retire.is_ok() {
            permit.forget();
        }
    }
}

struct ProfileResult {
    counters: Counters,
    discovery_complete: bool,
    /// Nothing could be listed at all.
    list_failed: bool,
}

#[allow(clippy::too_many_arguments)]
async fn process_profile(
    app: &App,
    session: i64,
    idx: usize,
    total: usize,
    profile: &Profile,
    source: Source,
    opts: &RunOpts,
    cancel: &Cancel,
    pool: Pool,
) -> Result<ProfileResult> {
    let mut row = app.db(|d| {
        d.assign_profile(
            &profile.username,
            &profile.canonical_url,
            &folder_name(&profile.username),
        )
    })?;
    let out_dir = app.paths.output.join(&row.output_dir);
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("cannot create {}", out_dir.display()))?;
    check_writable(&out_dir)?;
    let _lock = lock_profile(&app.paths.data, &row.output_dir)?;
    app.db(|d| d.set_session_profile(session, row.id, "running", false))?;
    let plog = ProfileLog(app.paths.logs.join(format!("{}.log", row.output_dir)));
    plog.write(&format!(
        "=== session {session}: @{} ({}) -> {}",
        profile.username,
        if matches!(source, Source::Retry(_)) {
            "retry"
        } else {
            "full scan"
        },
        out_dir.display()
    ));

    app.emit(Event::ProfileStarted {
        username: profile.username.clone(),
    });
    app.log(format!(
        "[INFO] Profile: @{} ({idx}/{total}) -> {}",
        profile.username,
        out_dir.display()
    ));

    let mut c = Counters::default();
    let mut list_error = None;
    let (candidates, complete) = match source {
        Source::Enumerate => {
            app.log("[INFO] Enumerating accessible profile posts...");
            let (cands, complete, err) = discover(app, profile, opts, cancel).await?;
            if let Some(e) = &err {
                let reason = restricted_hint(e).unwrap_or(e);
                let msg = if cands.is_empty() && !cancel.is_set() {
                    list_error = Some(format!("Couldn't list this profile: {reason}"));
                    format!("[FAIL] Couldn't list this profile: {reason}")
                } else {
                    format!("[WARN] Enumeration stopped early: {reason}")
                };
                plog.write(&msg);
                // The raw text tells the possible causes apart when debugging.
                tracing::warn!(profile = %profile.username, "listing: {e}");
                app.log(msg);
            }
            if opts.limit.is_some() {
                app.log("[WARN] A post limit was used: discovery is intentionally incomplete.");
            }
            (cands, complete)
        }
        Source::Retry(rows) => {
            app.log(format!(
                "[INFO] Retrying {} unfinished video(s) from history",
                rows.len()
            ));
            let cands = rows
                .into_iter()
                .map(|r| Candidate {
                    id: r.post_id,
                    url: r.post_url,
                    upload_date: None,
                    account_id: None,
                    display_name: None,
                    photo_hint: false,
                })
                .collect();
            (cands, true)
        }
    };

    if let Some(acc) = candidates.iter().find_map(|c| c.account_id.clone()) {
        // Moving the old videos away is how the user settles a username that changed hands.
        if scan_output(&out_dir).is_empty() {
            row.account_id = None;
        }
        let name = candidates.iter().find_map(|c| c.display_name.clone());
        if let Some(note) = app.db(|d| d.bind_account(&row, &acc, name.as_deref()))? {
            app.log(format!("[WARN] {note}"));
        }
    }

    // Persist every discovered candidate before downloading anything.
    {
        let guard = app.db.lock().unwrap_or_else(|p| p.into_inner());
        let tx = guard.conn.unchecked_transaction()?;
        for cand in &candidates {
            guard.upsert_video(row.id, &cand.id, &cand.url, cand.upload_date.as_deref())?;
        }
        tx.commit()?;
    }

    c.discovered = candidates.len() as i64;
    let on_disk = scan_output(&out_dir);
    let dl = &app.cfg.download;
    let mut queue: Vec<VideoRow> = vec![];
    let mut photos = 0;
    for cand in &candidates {
        let v = app.db(|d| d.video(row.id, &cand.id))?;
        if dl.video_only && cand.photo_hint {
            app.db(|d| d.set_video_status(v.id, "skipped_nonvideo", Some("photo"), None))?;
            photos += 1;
            continue;
        }
        // Posts skipped earlier as unavailable or non-video are checked again: that may have been
        // a temporary TikTok or yt-dlp problem.
        if v.status == "completed" && dl.skip_existing {
            if let Some(fp) = &v.filepath {
                let p = app.paths.output.join(fp);
                let size = std::fs::metadata(&p).map(|m| m.len() as i64).ok();
                if size.is_some_and(|s| s > 0 && Some(s) == v.bytes) {
                    c.already += 1;
                    continue;
                }
            }
            app.db(|d| {
                d.set_video_status(
                    v.id,
                    "missing",
                    None,
                    Some("archived file missing or changed"),
                )
            })?;
        }
        if dl.skip_existing
            && let Some(existing) = on_disk.get(&cand.id)
            && adopt_existing(app, &row, &v, existing, cand.upload_date.as_deref()).await
        {
            c.already += 1;
            continue;
        }
        queue.push(app.db(|d| d.video(row.id, &cand.id))?);
    }
    c.nonvideo += photos;
    app.log(format!("[OK]   Found {} posts", c.discovered));
    if photos > 0 {
        app.log(format!("[SKIP] {photos} photo posts"));
    }
    if c.already > 0 {
        app.log(format!("[SKIP] {} previously downloaded videos", c.already));
    }
    if !complete {
        app.log(
            "[WARN] Discovery INCOMPLETE: older posts may be missing; run again later to continue.",
        );
    }
    app.emit(Event::Queued {
        username: profile.username.clone(),
        discovered: c.discovered,
        to_download: queue.len(),
        already: c.already,
        complete,
    });

    if opts.dry_run {
        app.log(format!("[DRY]  Would download {} video(s)", queue.len()));
        app.db(|d| d.set_session_profile(session, row.id, "dry-run", complete))?;
        return Ok(ProfileResult {
            counters: c,
            discovery_complete: complete,
            list_failed: list_error.is_some(),
        });
    }

    let stats = download_queue(app, session, &row, &out_dir, queue, cancel, pool, &plog).await;
    c.verified = stats.verified;
    c.failed = stats.failed;
    c.cancelled = stats.cancelled;
    c.nonvideo += stats.nonvideo;
    c.bytes_added = stats.bytes;
    c.unavailable = stats.unknown + stats.unavailable;
    c.video_posts = c.discovered - c.nonvideo - c.unavailable;

    // The list is only a copy of the database: failing to write it must not fail the downloads.
    if let Err(e) = export_archive(app, &row) {
        app.log(format!("[WARN] The archive list was not updated: {e:#}"));
    }
    let status = if c.cancelled > 0 {
        "cancelled"
    } else if c.failed > 0 || list_error.is_some() {
        "failed"
    } else {
        "completed"
    };
    app.db(|d| d.set_session_profile(session, row.id, status, complete))?;

    let mut sum = String::new();
    let mut line = |s: String| {
        sum.push_str(&s);
        sum.push('\n');
    };
    line("Download session finished".into());
    line(format!("Profile: @{}", profile.username));
    let note = if complete {
        ""
    } else {
        " (INCOMPLETE discovery)"
    };
    line(format!("Discovered:          {} posts{note}", c.discovered));
    line(format!("Video posts:         {}", c.video_posts));
    line(format!("Non-video skipped:   {}", c.nonvideo));
    if stats.unknown > 0 {
        line(format!("Unknown type skipped:{}", stats.unknown));
    }
    if stats.unavailable > 0 {
        line(format!("Unavailable:         {}", stats.unavailable));
    }
    line(format!("Already downloaded:  {}", c.already));
    line(format!("Newly verified:      {}", c.verified));
    line(format!("Failed:              {}", c.failed));
    if c.cancelled > 0 {
        line(format!("Cancelled:           {}", c.cancelled));
    }
    line(format!(
        "Storage added:       {}",
        human_bytes(c.bytes_added as u64)
    ));
    line(format!("Output: {}", out_dir.display()));
    plog.write(&sum);
    app.log(format!(
        "[INFO] @{}: {} new, {} already, {} non-video, {} not available, {} failed{}",
        profile.username,
        c.verified,
        c.already,
        c.nonvideo,
        c.unavailable,
        c.failed,
        if complete {
            ""
        } else {
            " (discovery incomplete)"
        }
    ));
    app.emit(Event::ProfileFinished {
        username: profile.username.clone(),
        counters: c.clone(),
        complete,
        error: list_error.clone(),
    });
    Ok(ProfileResult {
        counters: c,
        discovery_complete: complete,
        list_failed: list_error.is_some(),
    })
}

async fn discover(
    app: &App,
    profile: &Profile,
    opts: &RunOpts,
    cancel: &Cancel,
) -> Result<(Vec<Candidate>, bool, Option<String>)> {
    let mut seen = HashSet::new();
    let mut cands = vec![];
    let mut foreign = 0;
    let user = &profile.username;
    let mut on_entry = |e| match e {
        FlatEntry::Post(c) => {
            // Pinned posts can appear twice; keep the first.
            if seen.insert(c.id.clone()) {
                cands.push(c);
                app.emit(Event::Scanning {
                    username: user.clone(),
                    found: cands.len(),
                });
            }
        }
        FlatEntry::Foreign(_) => foreign += 1,
        FlatEntry::Invalid => {}
    };
    let mut url = profile.canonical_url.clone();
    let mut retries = 0;
    let r = loop {
        let r = ytdlp::enumerate(
            &app.tools,
            &url,
            user,
            opts.limit,
            retries > 0,
            cancel,
            &mut on_entry,
        )
        .await;
        let Ok(Some(error)) = r.as_ref().map(|o| o.error.as_deref()) else {
            break r;
        };
        if error.contains(NO_CHANNEL) && url == profile.canonical_url {
            app.log("[INFO] Looking the account up on TikTok's website...");
            let mut id = crate::login::channel_id(user, cancel).await;
            if let (Err(e), Some(video)) = (&id, &profile.video_url)
                && e.kind != ErrKind::Cancelled
            {
                id = ytdlp::channel_id(&app.tools, video, user, cancel).await;
            }
            match id {
                Ok(id) => {
                    url = format!("tiktokuser:{id}");
                    continue;
                }
                Err(e) if e.kind == ErrKind::Cancelled => break Err(e),
                Err(e) => {
                    tracing::warn!(profile = %user, "account lookup: {}", e.msg);
                    break r; // its error explains more
                }
            }
        }
        // yt-dlp gives up at the first refused page and can't continue from there: list again,
        // slower. Posts already found are not added twice.
        if retries >= 2 || !worth_listing_again(error) {
            break r;
        }
        retries += 1;
        let wait = backoff(retries);
        app.log(format!(
            "[WARN] TikTok interrupted the list of posts. Trying again in {}s...",
            wait.as_secs()
        ));
        let mut stop = cancel.clone();
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stop.wait() => break Err(JobError::cancelled()),
        }
    };
    if foreign > 0 {
        app.log(format!(
            "[SKIP] {foreign} entries belonging to other accounts"
        ));
    }
    match r {
        Ok(o) if cands.is_empty() && foreign > 0 && o.error.is_none() => Ok((
            cands,
            false,
            Some("TikTok listed no posts under this username".into()),
        )),
        Ok(o) => Ok((cands, o.complete, o.error)),
        Err(e) if e.kind == ErrKind::Cancelled => Ok((cands, false, Some("cancelled".into()))),
        Err(e) => Ok((cands, false, Some(e.msg))),
    }
}

fn worth_listing_again(error: &str) -> bool {
    !error.contains(NO_CHANNEL)
        && matches!(
            ytdlp::classify_error(error),
            ErrKind::RateLimited | ErrKind::Transient
        )
}

fn check_writable(dir: &Path) -> Result<()> {
    let probe = dir.join(".write-test");
    std::fs::write(&probe, b"ok").with_context(|| {
        format!("output folder {} is not writable (disk full or no permission?). Choose another output folder in Settings.", dir.display())
    })?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

/// Prevents two program instances from modifying the same profile at once.
/// The OS releases the lock automatically if the process dies.
fn lock_profile(data: &Path, dir: &str) -> Result<std::fs::File> {
    let locks = data.join("locks");
    std::fs::create_dir_all(&locks)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join(format!("{dir}.lock")))?;
    f.try_lock()
        .map_err(|_| anyhow::anyhow!("another instance is already downloading this profile"))?;
    Ok(f)
}

/// Maps post id -> media file already present in the profile folder.
/// shortcut: assumes the id is the last '_'-separated part of the file stem (true for the
/// default template); custom templates without that shape just re-download.
fn scan_output(dir: &Path) -> HashMap<String, PathBuf> {
    let mut m = HashMap::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let ext = p
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        // Only finished videos: never `.part`, or the half-made copy `move_file` leaves after a crash.
        if !p.is_file() || !matches!(ext.as_str(), "mp4" | "mkv" | "webm" | "mov" | "m4v" | "flv") {
            continue;
        }
        if let Some(id) = p
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.rsplit('_').next())
            && !id.is_empty()
            && id.chars().all(|c| c.is_ascii_digit())
        {
            m.insert(id.to_string(), p);
        }
    }
    m
}

/// A valid file already on disk (e.g. after a crash before the DB commit) is adopted.
async fn adopt_existing(
    app: &App,
    row: &ProfileRow,
    v: &VideoRow,
    path: &Path,
    upload_date: Option<&str>,
) -> bool {
    let info = if app.cfg.download.verify_files {
        match verify::verify(&app.tools.ffprobe, path, None).await {
            Ok(i) => i,
            Err(_) => return false,
        }
    } else {
        MediaInfo {
            bytes: std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0),
            ..Default::default()
        }
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let info = MediaInfo {
        filepath: format!("{}/{}", row.output_dir, name),
        ..info
    };
    app.db(|d| d.complete_video(v.id, &info, upload_date))
        .is_ok()
}

fn export_archive(app: &App, row: &ProfileRow) -> Result<()> {
    let ids = app.db(|d| d.completed_ids(row.id))?;
    let text: String = ids.iter().map(|i| format!("tiktok {i}\n")).collect();
    let path = app.paths.archive.join(format!("{}.txt", row.output_dir));
    let tmp = path.with_extension("txt.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Spaces out job starts by a random interval in [min, max] ms; rate-limit
/// responses push the next start further out.
struct Limiter {
    next: tokio::sync::Mutex<Instant>,
    min: u64,
    max: u64,
}

fn rand_u64() -> u64 {
    use std::hash::BuildHasher;
    std::collections::hash_map::RandomState::new().hash_one(Instant::now())
}

impl Limiter {
    fn new(min: u64, max: u64) -> Self {
        Self {
            next: tokio::sync::Mutex::new(Instant::now()),
            min,
            max,
        }
    }
    async fn wait(&self) {
        let mut next = self.next.lock().await;
        tokio::time::sleep_until((*next).into()).await;
        let gap = self.min + rand_u64() % (self.max - self.min + 1);
        *next = Instant::now() + Duration::from_millis(gap);
    }
    async fn penalize(&self, d: Duration) {
        let mut next = self.next.lock().await;
        *next = (*next).max(Instant::now() + d);
    }
}

/// Exponential backoff with jitter: 5s, 10s, 20s... capped at 2 minutes.
fn backoff(attempt: u32) -> Duration {
    let base = 5u64.saturating_mul(1 << attempt.min(5)).min(120);
    Duration::from_millis(base * 1000 + rand_u64() % 2000)
}

#[derive(Default)]
struct Stats {
    verified: i64,
    failed: i64,
    cancelled: i64,
    nonvideo: i64,
    unknown: i64,
    unavailable: i64,
    bytes: i64,
}

enum Outcome {
    Verified(i64),
    NonVideo,
    Unknown,
    Unavailable,
    Failed,
    Cancelled,
}

struct Shared {
    app: App,
    session: i64,
    profile: ProfileRow,
    out_dir: PathBuf,
    stage_dir: PathBuf,
    cancel: Cancel,
    pool: Pool,
    plog: ProfileLog,
}

#[allow(clippy::too_many_arguments)]
async fn download_queue(
    app: &App,
    session: i64,
    row: &ProfileRow,
    out_dir: &Path,
    queue: Vec<VideoRow>,
    cancel: &Cancel,
    pool: Pool,
    plog: &ProfileLog,
) -> Stats {
    let mut stats = Stats::default();
    if queue.is_empty() {
        app.log("[OK]   Nothing new to download.");
        return stats;
    }
    let shared = Arc::new(Shared {
        app: app.clone(),
        session,
        profile: row.clone(),
        out_dir: out_dir.to_path_buf(),
        stage_dir: app.paths.staging.join(&row.output_dir),
        cancel: cancel.clone(),
        pool,
        plog: plog.clone(),
    });
    for v in &queue {
        let _ = app.db(|d| {
            d.set_video_status(v.id, "queued", None, None)?;
            d.set_job(session, v.id, "queued", 0, None, None)
        });
    }
    let mut set = tokio::task::JoinSet::new();
    for v in queue {
        set.spawn(job(shared.clone(), v));
    }
    while let Some(r) = set.join_next().await {
        match r.unwrap_or(Outcome::Failed) {
            Outcome::Verified(b) => {
                stats.verified += 1;
                stats.bytes += b;
            }
            Outcome::NonVideo => stats.nonvideo += 1,
            Outcome::Unknown => stats.unknown += 1,
            Outcome::Unavailable => stats.unavailable += 1,
            Outcome::Failed => stats.failed += 1,
            Outcome::Cancelled => stats.cancelled += 1,
        }
    }
    let _ = std::fs::remove_dir(&shared.stage_dir); // only if empty
    stats
}

async fn job(s: Arc<Shared>, v: VideoRow) -> Outcome {
    let mut cancel = s.cancel.clone();
    let permit = tokio::select! {
        p = s.pool.sem.clone().acquire_owned() => p.ok(),
        _ = cancel.wait() => None,
    };
    let outcome = match permit {
        None => Outcome::Cancelled,
        Some(permit) => {
            let o = run_attempts(&s, &v).await;
            s.pool.release(permit);
            o
        }
    };
    let (state, status) = match &outcome {
        Outcome::Verified(_) => ("completed", None),
        Outcome::NonVideo => ("skipped", Some("skipped_nonvideo")),
        Outcome::Unknown => ("skipped", Some("skipped_unknown")),
        Outcome::Unavailable => ("skipped", Some("unavailable")),
        Outcome::Failed => ("failed", Some("failed")),
        // Stopping a re-check of a skipped post doesn't make it an unfinished video.
        Outcome::Cancelled => (
            "cancelled",
            Some(match v.status.as_str() {
                s @ ("skipped_nonvideo" | "skipped_unknown" | "unavailable") => s,
                _ => "cancelled",
            }),
        ),
    };
    if let Some(st) = status {
        // Keep the last error recorded by run_attempts.
        let _ = s.app.db(|d| {
            d.conn.execute(
                "UPDATE videos SET status=?1 WHERE id=?2",
                rusqlite::params![st, v.id],
            )?;
            Ok(())
        });
    }
    let _ = s.app.db(|d| {
        d.conn.execute(
            "UPDATE jobs SET state=?1, updated_at=?2 WHERE session_id=?3 AND video_id=?4",
            rusqlite::params![state, crate::db::now(), s.session, v.id],
        )?;
        Ok(())
    });
    s.app.emit(Event::JobDone {
        username: s.profile.username.clone(),
        post_id: v.post_id.clone(),
        ok: !matches!(outcome, Outcome::Failed),
        bytes: if let Outcome::Verified(b) = outcome {
            b
        } else {
            0
        },
    });
    outcome
}

async fn run_attempts(s: &Shared, v: &VideoRow) -> Outcome {
    let retries = s.app.cfg.download.job_retries;
    let mut attempt = 0u32;
    loop {
        let mut cancel = s.cancel.clone();
        if cancel.is_set() {
            return Outcome::Cancelled;
        }
        s.state(&v.post_id, "waiting");
        tokio::select! {
            _ = s.pool.limiter.wait() => {}
            _ = cancel.wait() => return Outcome::Cancelled,
        }
        let _ = s.app.db(|d| {
            d.set_video_status(v.id, "downloading", None, None)?;
            d.set_job(s.session, v.id, "downloading", attempt + 1, None, None)
        });
        let err = match attempt_once(s, v, attempt).await {
            Ok(o) => return o,
            Err(e) => e,
        };
        let msg = err.msg.clone();
        tracing::warn!(profile = %s.profile.username, post = %v.post_id, attempt, kind = ?err.kind, "{msg}");
        let tries = attempt + 1;
        let record = |status: &str, state: &str, next: Option<i64>| {
            let _ = s.app.db(|d| {
                d.set_video_status(v.id, status, None, Some(&msg))?;
                d.set_job(s.session, v.id, state, tries, Some(&msg), next)
            });
        };
        match err.kind {
            ErrKind::Cancelled => return Outcome::Cancelled,
            ErrKind::NonVideo => {
                record("skipped_nonvideo", "skipped", None);
                let _ = s.app.db(|d| {
                    d.set_video_status(v.id, "skipped_nonvideo", Some("non-video"), Some(&msg))
                });
                return Outcome::NonVideo;
            }
            ErrKind::Terminal => {
                record("unavailable", "skipped", None);
                s.note(format!("[SKIP] {}: {msg}", v.post_id));
                return Outcome::Unavailable;
            }
            ErrKind::RateLimited | ErrKind::Transient => {
                attempt += 1;
                if attempt > retries {
                    record("failed", "failed", None);
                    s.note(format!("[FAIL] {}: {msg}", v.post_id));
                    return Outcome::Failed;
                }
                let wait = backoff(attempt);
                if err.kind == ErrKind::RateLimited {
                    s.pool.limiter.penalize(wait).await;
                    reduce_concurrency(&s.pool, &s.app);
                }
                record(
                    "failed",
                    "retry_wait",
                    Some(crate::db::now() + wait.as_secs() as i64),
                );
                s.state(
                    &v.post_id,
                    format!("retry {attempt}/{retries} in {}s", wait.as_secs()),
                );
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cancel.wait() => return Outcome::Cancelled,
                }
            }
        }
    }
}

fn reduce_concurrency(pool: &Pool, app: &App) {
    let cur = pool.limit.load(Ordering::SeqCst);
    if cur > 1
        && pool
            .limit
            .compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        pool.excess.fetch_add(1, Ordering::SeqCst);
        app.log(format!(
            "[WARN] Rate limited: reducing concurrent downloads to {}",
            cur - 1
        ));
    }
}

async fn attempt_once(s: &Shared, v: &VideoRow, attempt: u32) -> Result<Outcome, JobError> {
    let cfg = &s.app.cfg.download;
    let staging = s.stage_dir.join(&v.post_id);
    s.state(&v.post_id, "getting video info");
    let ex = ytdlp::extract(&s.app.tools, cfg, &v.post_url, &staging, &s.cancel).await?;
    match &ex.kind {
        PostKind::Video => {}
        PostKind::NoStream => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(JobError::new(ErrKind::Terminal, ytdlp::NO_STREAM));
        }
        PostKind::NonVideo(reason) => {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(JobError::new(ErrKind::NonVideo, reason.clone()));
        }
        PostKind::Unknown(reason) => {
            if cfg.video_only && cfg.skip_unknown_post_types {
                let _ = s.app.db(|d| {
                    d.set_video_status(v.id, "skipped_unknown", Some("unknown"), Some(reason))
                });
                s.note(format!(
                    "[SKIP] {}: unknown post type ({reason})",
                    v.post_id
                ));
                let _ = std::fs::remove_dir_all(&staging);
                return Ok(Outcome::Unknown);
            }
        }
    }
    s.state(&v.post_id, "downloading");
    let mut last = Instant::now() - Duration::from_secs(1);
    let downloaded = ytdlp::download(&s.app.tools, cfg, &ex.info_path, &staging, &s.cancel, |p| {
        // Throttle UI updates to ~5 per second per job.
        if last.elapsed() >= Duration::from_millis(200) {
            last = Instant::now();
            s.app.emit(Event::JobProgress {
                username: s.profile.username.clone(),
                post_id: v.post_id.clone(),
                downloaded: p.downloaded,
                total: p.total,
                speed: p.speed,
            });
        }
    })
    .await;
    // It can hold login cookies, and every attempt extracts fresh metadata anyway.
    let _ = std::fs::remove_file(&ex.info_path);
    let file = downloaded?;

    let _ = s.app.db(|d| {
        d.set_video_status(v.id, "verifying", None, None)?;
        d.set_job(s.session, v.id, "verifying", 0, None, None)
    });
    s.state(&v.post_id, "verifying");
    let info = if cfg.verify_files {
        // yt-dlp assumes TikTok videos have sound, so a second file without any is really silent.
        let expect_audio = if attempt == 0 { ex.has_audio } else { None };
        match verify::verify(&s.app.tools.ffprobe, &file, expect_audio).await {
            Ok(i) => i,
            Err(e) => {
                quarantine(&s.stage_dir, &file);
                return Err(JobError::new(
                    ErrKind::Transient,
                    format!("verification failed: {e}"),
                ));
            }
        }
    } else {
        MediaInfo {
            bytes: std::fs::metadata(&file)
                .map(|m| m.len() as i64)
                .unwrap_or(0),
            ..Default::default()
        }
    };

    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dest = s.out_dir.join(&name);
    if dest.exists() {
        // Same post id; the old copy failed reconciliation. Keep it aside, never delete.
        quarantine(&s.stage_dir, &dest);
    }
    move_file(&file, &dest)
        .map_err(|e| JobError::new(ErrKind::Transient, format!("cannot place file: {e}")))?;
    let info = MediaInfo {
        filepath: format!("{}/{}", s.profile.output_dir, name),
        ..info
    };
    s.app
        .db(|d| d.complete_video(v.id, &info, ex.upload_date.as_deref()))
        .map_err(|e| JobError::new(ErrKind::Transient, format!("database: {e}")))?;
    let _ = std::fs::remove_dir_all(&staging);
    s.note(format!(
        "[OK]   {name}  {}x{} {} {}",
        info.width,
        info.height,
        info.codec,
        human_bytes(info.bytes as u64)
    ));
    Ok(Outcome::Verified(info.bytes))
}

/// Appends timestamped lines to `logs\<profile-folder>.log` (human-readable history per profile).
#[derive(Clone)]
struct ProfileLog(PathBuf);

impl ProfileLog {
    fn write(&self, text: &str) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
        {
            let ts = crate::db::utc_string(crate::db::now());
            for l in text.lines().filter(|l| !l.trim().is_empty()) {
                let _ = writeln!(f, "{ts}  {l}");
            }
        }
    }
}

impl Shared {
    /// Reports a job result line and records it in the profile log.
    fn note(&self, line: String) {
        self.plog.write(&line);
        self.app.log(line);
    }

    fn state(&self, post_id: &str, state: impl Into<String>) {
        self.app.emit(Event::JobState {
            username: self.profile.username.clone(),
            post_id: post_id.to_string(),
            state: state.into(),
        });
    }
}

fn quarantine(stage_dir: &Path, file: &Path) {
    let q = stage_dir.join("quarantine");
    let _ = std::fs::create_dir_all(&q);
    let name = format!(
        "{}.{}",
        file.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
        crate::db::now()
    );
    let _ = move_file(file, &q.join(name));
}

/// Rename, falling back to copy + rename for cross-volume moves.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let tmp = to.with_extension("partial-copy");
    std::fs::copy(from, &tmp)?;
    std::fs::rename(&tmp, to)?;
    std::fs::remove_file(from)
}

/// yt-dlp's message when TikTok withholds a profile's video list, in plain words.
fn restricted_hint(err: &str) -> Option<&'static str> {
    if ytdlp::classify_error(err) == ErrKind::RateLimited {
        Some("TikTok is asking to slow down. Wait a while, then download this profile again.")
    } else if err.contains(NO_CHANNEL) {
        // A misspelled username gives the same error as a restricted account.
        Some(
            "TikTok didn't show this profile. The username may be wrong: check the spelling. If the profile only shows after logging in, press Log in to TikTok (bottom left) and try again. Already logged in? Log out first, then log in again.",
        )
    } else if err.contains("is private") || err.contains("either private") {
        Some(
            "TikTok isn't showing its videos: the account is private, or only some logged-in users may see it. Press Log in to TikTok (bottom left) and use an account that can see them. Already logged in? Log out first, then log in again.",
        )
    } else {
        None
    }
}

/// Part of yt-dlp's error when it can't find an account's channel id.
const NO_CHANNEL: &str = "secondary user ID";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_output_folder_by_id() {
        let d = tempfile::tempdir().unwrap();
        for f in [
            "20261218_111.mp4",
            "unknown-date_222.mkv",
            "20261218_333.mp4.part",
            "notes.txt",
            "x_abc.mp4",
            "20261218_444.partial-copy",
            "20261218_555.jpg",
        ] {
            std::fs::write(d.path().join(f), b"x").unwrap();
        }
        let m = scan_output(d.path());
        let mut ids: Vec<_> = m.keys().cloned().collect();
        ids.sort();
        assert_eq!(ids, ["111", "222"]);
    }

    #[test]
    fn listing_errors_are_explained() {
        let hint = restricted_hint("ERROR: [tiktok:user] x: Unable to extract secondary user ID.");
        assert!(hint.unwrap().contains("username may be wrong"));
        assert!(restricted_hint("ERROR: This user's account is private. Log in").is_some());
        // The finished page shows the login button for errors with these words.
        let hint = restricted_hint("ERROR: [tiktok:user] x: This account is either private or ...");
        assert!(hint.unwrap().contains("Log in to TikTok"));
        assert!(restricted_hint("ERROR: [tiktok:user] private_alex: Timed out").is_none());

        let refused =
            "ERROR: nasa: Unable to download JSON metadata: HTTP Error 429: Too Many Requests";
        assert!(worth_listing_again(refused));
        assert!(restricted_hint(refused).unwrap().contains("slow down"));
        assert!(!worth_listing_again("Unable to extract secondary user ID"));
        assert!(!worth_listing_again("This user's account is private"));
    }

    #[tokio::test]
    async fn rate_limit_retires_a_worker_while_jobs_wait() {
        let pool = Pool {
            sem: Arc::new(Semaphore::new(2)),
            limit: Arc::new(AtomicUsize::new(2)),
            excess: Arc::new(AtomicUsize::new(1)),
            limiter: Arc::new(Limiter::new(0, 0)),
        };
        for _ in 0..3 {
            let p = pool.sem.clone().acquire_owned().await.unwrap();
            pool.release(p);
        }
        assert_eq!(pool.sem.available_permits(), 1);
    }

    #[test]
    fn backoff_is_bounded() {
        assert!(backoff(1) >= Duration::from_secs(10));
        assert!(backoff(30) <= Duration::from_secs(122));
    }

    #[test]
    fn profile_lock_is_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let _a = lock_profile(d.path(), "alex").unwrap();
        assert!(lock_profile(d.path(), "alex").is_err());
        assert!(lock_profile(d.path(), "other").is_ok());
    }

    #[test]
    fn move_file_works() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.mp4");
        std::fs::write(&a, b"data").unwrap();
        let b = d.path().join("out").join("b.mp4");
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        move_file(&a, &b).unwrap();
        assert!(!a.exists() && std::fs::read(&b).unwrap() == b"data");
    }
}
