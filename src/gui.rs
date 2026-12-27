//! Desktop GUI (egui). The download engine runs on a tokio runtime and reports
//! progress through `download::Event`s, which are drained every frame.

use crate::config::{Config, Paths};
use crate::db::{Counters, SessionRow};
use crate::download::{self, App, Event, RunOpts, human_bytes};
use crate::profile::{self, Profile, folder_name};
use crate::search::{self, ProfileSummary};
use crate::tools::{self, cancel_pair};
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Stroke, vec2};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const ACCENT: Color32 = Color32::from_rgb(254, 44, 85);
/// Darker than ACCENT, so white text on it is readable (4.7:1).
const ACCENT_FILL: Color32 = Color32::from_rgb(225, 29, 72);
/// ACCENT for small text on its own tint.
const ACCENT_TEXT: Color32 = Color32::from_rgb(255, 110, 138);
const OUTLINE: Color32 = Color32::from_rgb(110, 110, 116);
const CYAN: Color32 = Color32::from_rgb(37, 244, 238);
const BG: Color32 = Color32::from_rgb(17, 17, 19);
const SIDEBAR: Color32 = Color32::from_rgb(23, 23, 26);
const CARD: Color32 = Color32::from_rgb(28, 28, 32);
const BORDER: Color32 = Color32::from_rgb(58, 58, 64);
const MUTED: Color32 = Color32::from_rgb(160, 160, 168);
const GREEN: Color32 = Color32::from_rgb(34, 197, 94);
const AMBER: Color32 = Color32::from_rgb(245, 158, 11);

pub const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Home,
    Search,
    Downloads,
    History,
    Settings,
    About,
}

#[derive(Clone, Copy, PartialEq)]
enum SettingsTab {
    General,
    Download,
    Output,
    Search,
    Updater,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Status {
    Ready,
    Queued,
    Scanning,
    Downloading,
    Done,
    Failed,
    Cancelled,
}

struct QueueItem {
    profile: Profile,
    selected: bool,
    status: Status,
    found: Option<usize>,
    to_download: Option<usize>,
    done: usize,
    failed: usize,
    bytes: i64,
    already: i64,
    complete: bool,
    started: Option<Instant>,
    error: Option<String>,
}

impl QueueItem {
    fn new(profile: Profile) -> Self {
        Self {
            profile,
            selected: true,
            status: Status::Ready,
            found: None,
            to_download: None,
            done: 0,
            failed: 0,
            bytes: 0,
            already: 0,
            complete: true,
            started: None,
            error: None,
        }
    }
}

struct JobView {
    username: String,
    state: String,
    downloaded: u64,
    total: Option<u64>,
    speed: f64,
}

struct Running {
    cancel: tokio::sync::watch::Sender<bool>,
    rx: Receiver<Event>,
    stopping: bool,
}

struct Finished {
    totals: Counters,
    cancelled: bool,
    failed: bool,
    incomplete: bool,
    folders: Vec<PathBuf>,
}

type Versions = (String, String, String);
/// What an update or login ended with, and the tool versions after it.
type UpdateResult = (Result<String, String>, Option<Versions>);

pub struct Gui {
    core: Option<App>,
    fatal: Option<String>,
    rt: Arc<tokio::runtime::Runtime>,
    page: Page,
    logo: Option<egui::TextureHandle>,
    versions: (String, String, String),
    // Downloads
    add_input: String,
    add_error: Option<String>,
    /// Share links being opened: (profiles found, errors).
    resolving: Option<Receiver<(Vec<Profile>, Vec<String>)>>,
    queue: Vec<QueueItem>,
    running: Option<Running>,
    jobs: BTreeMap<String, JobView>,
    log: Vec<String>,
    finished: Option<Finished>,
    // Search
    query: String,
    results: Vec<ProfileSummary>,
    checked: Vec<bool>,
    cursor: Option<String>,
    seen: HashSet<String>,
    searching: Option<Receiver<search::ChainResult>>,
    searched_query: String,
    /// The last search also asked the web, not only for the exact username.
    searched_web: bool,
    search_source: Option<String>,
    search_notes: Vec<String>,
    /// When the query was last edited, for the debounced auto-search.
    last_edit: Option<Instant>,
    /// Usernames whose avatar bytes are loaded under `bytes://avatar/<name>`.
    avatars_ready: Arc<std::sync::Mutex<HashSet<String>>>,
    // History
    history: Vec<SessionRow>,
    history_filter: String,
    retryable: i64,
    history_dirty: bool,
    // Settings
    edit: Config,
    settings_tab: SettingsTab,
    settings_msg: Option<(bool, String)>,
    tavily_key: String,
    apify_key: String,
    quota_rx: Option<Receiver<(&'static str, Result<String, String>)>>,
    quota: BTreeMap<&'static str, Result<String, String>>,
    update_rx: Option<Receiver<UpdateResult>>,
    /// Local SearXNG in Docker: None = not managed, Some(None) = starting, Some(Some(r)) = done.
    docker: Option<Option<Result<(), String>>>,
    docker_rx: Option<Receiver<Result<(), String>>>,
    update_msg: Option<(bool, String)>,
    logged_in: bool,
    /// "Clear list" was clicked once and asks again.
    confirm_clear: bool,
    /// The window was closed during work: ask first, then `quit`.
    ask_quit: bool,
    quit: bool,
}

impl Gui {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        core: Result<(App, (String, String, String)), String>,
        rt: Arc<tokio::runtime::Runtime>,
    ) -> Self {
        apply_theme(&cc.egui_ctx);
        egui_extras::install_image_loaders(&cc.egui_ctx);
        let logo = eframe::icon_data::from_png_bytes(ICON_PNG)
            .ok()
            .map(|icon| {
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [icon.width as usize, icon.height as usize],
                    &icon.rgba,
                );
                cc.egui_ctx
                    .load_texture("logo", img, egui::TextureOptions::LINEAR)
            });
        let (core, versions, fatal) = match core {
            Ok((app, v)) => (Some(app), v, None),
            Err(e) => (None, Default::default(), Some(e)),
        };
        let edit = core.as_ref().map(|a| (*a.cfg).clone()).unwrap_or_default();
        let mut gui = Self {
            core,
            fatal,
            rt,
            page: Page::Home,
            logo,
            versions,
            add_input: String::new(),
            add_error: None,
            resolving: None,
            queue: vec![],
            running: None,
            jobs: BTreeMap::new(),
            log: vec![],
            finished: None,
            query: String::new(),
            results: vec![],
            checked: vec![],
            cursor: None,
            seen: HashSet::new(),
            searching: None,
            searched_query: String::new(),
            searched_web: false,
            search_source: None,
            search_notes: vec![],
            last_edit: None,
            avatars_ready: Default::default(),
            history: vec![],
            history_filter: String::new(),
            retryable: 0,
            history_dirty: true,
            edit,
            settings_tab: SettingsTab::General,
            settings_msg: None,
            tavily_key: String::new(),
            apify_key: String::new(),
            quota_rx: None,
            quota: BTreeMap::new(),
            update_rx: None,
            docker: None,
            docker_rx: None,
            update_msg: None,
            logged_in: crate::login::saved(),
            confirm_clear: false,
            ask_quit: false,
            quit: false,
        };
        gui.load_queue();
        gui.start_docker(&cc.egui_ctx);
        // Debug builds only: open on a given page for screenshots (TTD_PAGE=search|search-settings|updater).
        #[cfg(debug_assertions)]
        if let Ok(p) = std::env::var("TTD_PAGE") {
            match p.as_str() {
                "search" => gui.page = Page::Search,
                "search-settings" => {
                    gui.page = Page::Settings;
                    gui.settings_tab = SettingsTab::Search;
                }
                "updater" => {
                    gui.page = Page::Settings;
                    gui.settings_tab = SettingsTab::Updater;
                }
                _ => {}
            }
            if let Ok(q) = std::env::var("TTD_QUERY") {
                gui.query = q;
                gui.last_edit = Some(Instant::now());
            }
        }
        gui
    }

    // ---------- persistence of the batch queue ----------

    fn queue_file(&self) -> Option<PathBuf> {
        self.core.as_ref().map(|a| a.paths.data.join("queue.json"))
    }

    fn load_queue(&mut self) {
        let Some(path) = self.queue_file() else {
            return;
        };
        let names: Vec<String> = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for n in names {
            if let Some(p) = profile::from_username(&n)
                .ok()
                .or_else(|| profile::profile_of_any_url(&n))
            {
                self.queue.push(QueueItem::new(p));
            }
        }
    }

    fn save_queue(&self) {
        let Some(path) = self.queue_file() else {
            return;
        };
        let names: Vec<&str> = self
            .queue
            .iter()
            .map(|q| {
                let p = &q.profile;
                p.video_url.as_deref().unwrap_or(&p.username)
            })
            .collect();
        if let Ok(s) = serde_json::to_string(&names) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(tmp, path);
            }
        }
    }

    fn add_profiles(&mut self, profiles: Vec<Profile>) -> usize {
        let mut added = 0;
        for p in profiles {
            match self.queue.iter_mut().find(|q| q.profile == p) {
                Some(q) => q.profile.video_url = p.video_url.or(q.profile.video_url.take()),
                None => {
                    self.queue.push(QueueItem::new(p));
                    added += 1;
                }
            }
        }
        self.save_queue();
        added
    }

    // ---------- running downloads ----------

    fn start(&mut self, ctx: &egui::Context, retry: bool) {
        let Some(core) = self.core.clone() else {
            return;
        };
        if self.running.is_some() {
            return;
        }
        if self.update_rx.is_some() {
            self.show_queue();
            self.add_error =
                Some("Wait for the update or login to finish, then start again.".into());
            return;
        }
        let profiles: Vec<Profile> = if retry {
            let list = core.db(|d| d.profiles_with_retryable()).unwrap_or_default();
            for (p, _) in &list {
                if let Ok(pr) = profile::from_username(&p.username) {
                    self.add_profiles(vec![pr]);
                }
            }
            self.queue.iter_mut().for_each(|q| {
                q.selected = list.iter().any(|(p, _)| p.username == q.profile.username)
            });
            vec![]
        } else {
            self.queue
                .iter()
                .filter(|q| q.selected)
                .map(|q| q.profile.clone())
                .collect()
        };
        if !retry && profiles.is_empty() {
            self.add_error = Some("Select at least one profile in the queue.".into());
            return;
        }
        for q in &mut self.queue {
            let keep_profile = q.profile.clone();
            let selected = q.selected;
            *q = QueueItem::new(keep_profile);
            q.selected = selected;
            if selected {
                q.status = Status::Queued;
            }
        }
        self.jobs.clear();
        self.log.clear();
        self.finished = None;
        let (tx, rx) = channel();
        let (cancel_tx, cancel) = cancel_pair();
        let mut app = core;
        app.events = Some(tx);
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let opts = RunOpts::default();
            let r = if retry {
                download::retry_failed(&app, &opts, &cancel).await
            } else {
                download::run_profiles(&app, profiles, &opts, &cancel).await
            };
            if let Err(e) = r {
                app.emit(Event::Log(format!("[FAIL] {e:#}")));
                app.emit(Event::BatchFinished {
                    totals: Counters::default(),
                    cancelled: false,
                    failed: true,
                    incomplete: false,
                });
            }
            ctx.request_repaint();
        });
        self.running = Some(Running {
            cancel: cancel_tx,
            rx,
            stopping: false,
        });
        self.page = Page::Downloads;
    }

    /// The Downloads page with the list, not the result of the last run.
    fn show_queue(&mut self) {
        self.finished = None;
        self.page = Page::Downloads;
    }

    fn item(&mut self, username: &str) -> Option<&mut QueueItem> {
        self.queue
            .iter_mut()
            .find(|q| q.profile.username == username)
    }

    fn drain_events(&mut self) {
        let Some(run) = &self.running else { return };
        let events: Vec<Event> = run.rx.try_iter().collect();
        for e in events {
            match e {
                Event::Log(l) => {
                    self.log.push(l);
                    if self.log.len() > 400 {
                        self.log.remove(0);
                    }
                }
                Event::ProfileStarted { username, .. } => {
                    if let Some(q) = self.item(&username) {
                        q.status = Status::Scanning;
                        q.started = Some(Instant::now());
                    }
                }
                Event::Scanning { username, found } => {
                    if let Some(q) = self.item(&username) {
                        q.found = Some(found);
                    }
                }
                Event::Queued {
                    username,
                    discovered,
                    to_download,
                    already,
                    complete,
                    ..
                } => {
                    if let Some(q) = self.item(&username) {
                        q.found = Some(discovered as usize);
                        q.to_download = Some(to_download);
                        q.already = already;
                        q.complete = complete;
                        q.status = Status::Downloading;
                        q.started = Some(Instant::now());
                    }
                }
                Event::JobState {
                    username,
                    post_id,
                    state,
                } => {
                    let j = self.jobs.entry(post_id).or_insert(JobView {
                        username,
                        state: String::new(),
                        downloaded: 0,
                        total: None,
                        speed: 0.0,
                    });
                    j.state = state;
                    j.speed = 0.0;
                }
                Event::JobProgress {
                    username,
                    post_id,
                    downloaded,
                    total,
                    speed,
                } => {
                    let j = self.jobs.entry(post_id).or_insert(JobView {
                        username,
                        state: "downloading".into(),
                        downloaded: 0,
                        total: None,
                        speed: 0.0,
                    });
                    j.downloaded = downloaded;
                    j.total = total.or(j.total);
                    j.speed = speed.unwrap_or(0.0);
                    j.state = "downloading".into();
                }
                Event::JobDone {
                    username,
                    post_id,
                    ok,
                    bytes,
                } => {
                    self.jobs.remove(&post_id);
                    // After Stop, every waiting video ends at once: that isn't progress.
                    let stopped =
                        self.running.as_ref().is_some_and(|r| r.stopping) && ok && bytes == 0;
                    if let Some(q) = self.item(&username) {
                        q.done += usize::from(!stopped);
                        q.bytes += bytes;
                        if !ok {
                            q.failed += 1;
                        }
                    }
                }
                Event::ProfileFinished {
                    username,
                    counters,
                    complete,
                    error,
                } => {
                    let stopping = self.running.as_ref().is_some_and(|r| r.stopping);
                    if let Some(q) = self.item(&username) {
                        q.complete = complete;
                        q.failed = counters.failed as usize;
                        q.error = error.clone();
                        q.status = if error.is_some() || counters.failed > 0 {
                            Status::Failed
                        } else if counters.cancelled > 0 || stopping {
                            Status::Cancelled
                        } else {
                            Status::Done
                        };
                    }
                }
                Event::BatchFinished {
                    totals,
                    cancelled,
                    failed,
                    incomplete,
                } => {
                    for q in &mut self.queue {
                        if matches!(
                            q.status,
                            Status::Queued | Status::Scanning | Status::Downloading
                        ) {
                            q.status = Status::Cancelled;
                        }
                    }
                    let folders = self
                        .core
                        .as_ref()
                        .map(|a| {
                            self.queue
                                .iter()
                                .filter(|q| q.status != Status::Ready) // added during the run
                                .map(|q| a.paths.output.join(folder_name(&q.profile.username)))
                                .collect()
                        })
                        .unwrap_or_default();
                    self.finished = Some(Finished {
                        totals,
                        cancelled,
                        failed,
                        incomplete,
                        folders,
                    });
                    self.jobs.clear();
                    self.running = None;
                    self.history_dirty = true;
                    return;
                }
            }
        }
    }

    // ---------- search ----------

    /// `explicit` = Search button / Enter (may use quota providers);
    /// otherwise a debounced as-you-type search that only checks the exact username and the cache.
    fn run_search(&mut self, ctx: &egui::Context, more: bool, explicit: bool) {
        let Some(core) = &self.core else { return };
        let q = if more {
            self.searched_query.clone()
        } else {
            // A pasted profile link means its username.
            let q = self.query.trim();
            match profile::parse_input(q) {
                Ok(p) if q.contains("tiktok.com") => p.username,
                _ => q.to_string(),
            }
        };
        if profile::is_short_link(&q) {
            return; // has its own card
        }
        // Search and Enter replace a running as-you-type check.
        if q.is_empty() || (self.searching.is_some() && (!explicit || more || self.searched_web)) {
            return;
        }
        if !more {
            self.last_edit = None;
        }
        // The same search again asks the web again instead of repeating the saved answer.
        if explicit && !more && self.searched_web && q == self.searched_query {
            let _ = core.db(|d| d.cache_forget(&search::cache_key(&q)));
        }
        self.searched_query = q.clone();
        self.searched_web = explicit;
        if !more {
            self.results.clear();
            self.checked.clear();
            self.seen.clear();
            self.cursor = None;
            self.search_source = None;
            if explicit {
                let keep = core.cfg.search.recent_search_limit;
                let _ = core.db(|d| d.add_search(&q, "free-chain", keep));
            }
        }
        self.search_notes.clear();
        let cfg = core.cfg.search.clone();
        let db = core.db.clone();
        let cursor = if more { self.cursor.clone() } else { None };
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let ready = self.avatars_ready.clone();
        self.rt.spawn(async move {
            let (providers, mut notes) = search::providers_from_config(&cfg);
            let (mut r, exact) = tokio::join!(
                search::search_chain(&providers, &db, &cfg, &q, cursor.as_deref(), explicit),
                async {
                    if more {
                        None
                    } else {
                        search::exact_profile(&q).await
                    }
                }
            );
            if let Some(p) = exact {
                r.page.profiles.push(p); // ranked first later, keeping any stats already found
                r.source.get_or_insert("TikTok".into());
            }
            notes.append(&mut r.notes);
            r.notes = notes;
            let avatars: Vec<(String, String)> = r
                .page
                .profiles
                .iter()
                .filter_map(|p| Some((p.username.clone(), p.avatar_url.clone()?)))
                .collect();
            let _ = tx.send(r);
            ctx.request_repaint();
            fetch_avatars(ctx, avatars, ready).await;
        });
        self.searching = Some(rx);
    }

    /// Starts Docker + the SearXNG container when SearXNG is on and runs on this PC.
    fn start_docker(&mut self, ctx: &egui::Context) {
        let Some(core) = &self.core else { return };
        let s = &core.cfg.search.searxng;
        if !s.enabled || !crate::docker::is_local(&s.url) {
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = tx.send(crate::docker::start().await);
            ctx.request_repaint();
        });
        self.docker = Some(None);
        self.docker_rx = Some(rx);
    }

    fn resolve_links(&mut self, ctx: &egui::Context, links: Vec<String>) {
        if links.is_empty() || self.resolving.is_some() {
            return;
        }
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let (mut ok, mut bad) = (vec![], vec![]);
            for l in links {
                match profile::resolve_short_link(&l).await {
                    Ok(p) => ok.push(p),
                    Err(e) => bad.push(format!("'{l}': {e}")),
                }
            }
            let _ = tx.send((ok, bad));
            ctx.request_repaint();
        });
        self.resolving = Some(rx);
    }

    fn poll_resolve(&mut self) {
        let Some(rx) = &self.resolving else { return };
        let Ok((ok, bad)) = rx.try_recv() else { return };
        self.resolving = None;
        self.add_profiles(ok);
        self.add_error = (!bad.is_empty()).then(|| bad.join("\n"));
    }

    fn poll_search(&mut self) {
        let Some(rx) = &self.searching else { return };
        let Ok(r) = rx.try_recv() else { return };
        self.searching = None;
        let page = search::rank_and_dedupe(r.page, &self.searched_query, &mut self.seen);
        self.checked.extend(page.profiles.iter().map(|_| false));
        self.results.extend(page.profiles);
        if r.source.is_some() {
            self.cursor = page.next_cursor;
            self.search_source = r.source;
        }
        self.search_notes = r.notes;
    }

    fn poll_update(&mut self) {
        let Some(rx) = &self.update_rx else { return };
        if let Ok((r, versions)) = rx.try_recv() {
            self.update_rx = None;
            self.logged_in = crate::login::saved();
            self.update_msg = Some(match r {
                Ok(m) => (true, m),
                Err(e) => (false, e),
            });
            if let Some(v) = versions {
                self.versions = v;
            }
        }
    }
}

// ======================= theme & small widgets =======================

fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = Color32::from_rgb(12, 12, 14);
    v.faint_bg_color = Color32::from_rgb(24, 24, 28);
    v.selection.bg_fill = ACCENT.linear_multiply(0.6);
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = CYAN;
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(38, 38, 44);
    v.widgets.inactive.bg_fill = Color32::from_rgb(38, 38, 44);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, OUTLINE);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(52, 52, 60);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(64, 64, 72);
    for w in [
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
    ] {
        w.corner_radius = CornerRadius::same(6);
    }
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 8.0);
        s.spacing.button_padding = vec2(12.0, 6.0);
        s.text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        s.text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        s.text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(22.0));
    });
}

fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(14))
}

fn primary(text: &str) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text.to_string())
            .color(Color32::WHITE)
            .strong(),
    )
    .fill(ACCENT_FILL)
    .stroke(Stroke::NONE)
    .min_size(vec2(0.0, 32.0))
}

fn secondary(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(Color32::WHITE))
        .stroke(Stroke::new(1.0, OUTLINE))
        .min_size(vec2(0.0, 32.0))
}

fn page_header(ui: &mut egui::Ui, icon: &str, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon).size(30.0).color(Color32::WHITE));
        ui.vertical(|ui| {
            ui.label(
                RichText::new(title)
                    .size(22.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.label(RichText::new(subtitle).color(MUTED));
        });
    });
    ui.add_space(8.0);
}

/// Downloads avatar images (TikTok CDN only, validated in search.rs) and hands
/// the bytes to egui. Failures just leave the initials placeholder.
async fn fetch_avatars(
    ctx: egui::Context,
    list: Vec<(String, String)>,
    ready: Arc<std::sync::Mutex<HashSet<String>>>,
) {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return;
    };
    for (user, url) in list {
        if ready.lock().is_ok_and(|r| r.contains(&user)) {
            continue;
        }
        let Ok(resp) = client.get(&url).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        if let Ok(bytes) = resp.bytes().await
            && bytes.len() < 2_000_000
        {
            ctx.include_bytes(format!("bytes://avatar/{user}"), bytes.to_vec());
            if let Ok(mut r) = ready.lock() {
                r.insert(user);
            }
            ctx.request_repaint();
        }
    }
}

/// Profile photo when one was loaded, otherwise the initials circle.
fn profile_photo(
    ui: &mut egui::Ui,
    name: &str,
    size: f32,
    ready: &std::sync::Mutex<HashSet<String>>,
) {
    if ready.lock().is_ok_and(|r| r.contains(name)) {
        ui.add(
            egui::Image::new(format!("bytes://avatar/{name}"))
                .fit_to_exact_size(vec2(size, size))
                .corner_radius(CornerRadius::same((size / 2.0) as u8)),
        );
    } else {
        avatar(ui, name, size);
    }
}

/// Round avatar with the profile's initial.
fn avatar(ui: &mut egui::Ui, name: &str, size: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    let hue = name
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32))
        % 3;
    let fill = [ACCENT, CYAN, Color32::from_rgb(139, 92, 246)][hue as usize];
    ui.painter()
        .circle_filled(rect.center(), size / 2.0, fill.linear_multiply(0.85));
    let initial = name
        .trim_start_matches('@')
        .chars()
        .next()
        .unwrap_or('?')
        .to_ascii_uppercase();
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        initial,
        egui::FontId::proportional(size * 0.45),
        Color32::BLACK,
    );
}

/// Paints a ring around whatever the Tab key has reached: the buttons' own colors hide egui's.
fn focus_ring(ctx: &egui::Context) {
    let Some(r) = ctx
        .memory(|m| m.focused())
        .and_then(|id| ctx.read_response(id))
    else {
        return;
    };
    ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("focus-ring"),
    ))
    .rect_stroke(
        r.interact_rect.expand(2.0),
        CornerRadius::same(8),
        Stroke::new(2.0, Color32::WHITE),
        egui::StrokeKind::Outside,
    );
}

/// A checkbox whose meaning is clear from its place on screen, named for screen readers.
fn check(ui: &mut egui::Ui, on: &mut bool, name: &str) {
    let resp = ui.checkbox(on, "");
    let on = *on;
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, name));
}

fn toggle(ui: &mut egui::Ui, on: &mut bool, name: &str) -> egui::Response {
    let size = vec2(42.0, 22.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let (is_on, enabled) = (*on, ui.is_enabled());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, enabled, is_on, name));
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let r = rect.height() / 2.0;
    let bg = if *on { ACCENT_FILL } else { OUTLINE };
    ui.painter().rect_filled(rect, CornerRadius::same(11), bg);
    let cx = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
    ui.painter()
        .circle_filled(egui::pos2(cx, rect.center().y), r - 3.0, Color32::WHITE);
    resp
}

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.15))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(12.5).strong());
        });
}

fn status_badge(ui: &mut egui::Ui, s: Status) {
    let (t, c) = match s {
        Status::Ready => ("Ready", MUTED),
        Status::Queued => ("Queued", MUTED),
        Status::Scanning => ("Scanning", CYAN),
        Status::Downloading => ("Downloading", CYAN),
        Status::Done => ("Completed", GREEN),
        Status::Failed => ("Failed", ACCENT_TEXT),
        Status::Cancelled => ("Cancelled", AMBER),
    };
    badge(ui, t, c);
}

fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

fn fmt_count(n: Option<u64>) -> String {
    match n {
        None => "Unknown".into(),
        Some(n) if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        Some(n) if n >= 1_000 => format!("{:.1}K", n as f64 / 1e3),
        Some(n) => n.to_string(),
    }
}

fn fmt_eta(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Parses one or more profile URLs / @usernames separated by spaces, commas or newlines.
/// Share links (vm./vt.tiktok.com) are returned separately, to be opened in the background.
fn parse_many(input: &str) -> Result<(Vec<Profile>, Vec<String>), String> {
    let mut out = vec![];
    let mut share = vec![];
    for part in input
        .split([',', ' ', '\n', '\r', '\t'])
        .filter(|s| !s.trim().is_empty())
    {
        if profile::is_short_link(part) {
            share.push(part.to_string());
            continue;
        }
        let p = profile::parse_input(part).map_err(|e| format!("'{part}': {e}"))?;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    if out.is_empty() && share.is_empty() {
        return Err("Enter a profile URL or @username.".into());
    }
    Ok((out, share))
}

// ======================= the app =======================

impl eframe::App for Gui {
    /// Closing the window mid-download: cancel and wait for yt-dlp/ffmpeg to be
    /// killed, otherwise they would outlive the app (Windows doesn't kill children).
    /// Also stops the local SearXNG/Docker the app started.
    fn on_exit(&mut self) {
        if let Some(run) = &self.running {
            let _ = run.cancel.send(true);
            let deadline = Instant::now() + Duration::from_secs(15);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match run.rx.recv_timeout(left) {
                    Ok(Event::BatchFinished { .. }) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
        if self.docker.is_some() {
            // The timeout must be created inside the runtime.
            self.rt.block_on(async {
                let _ = tokio::time::timeout(Duration::from_secs(420), crate::docker::stop()).await;
            });
        }
    }

    /// Not in `ui`, which is skipped while the window is minimized.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        if (self.running.is_some() || self.update_rx.is_some()) && !self.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            self.ask_quit = true;
        } else {
            // Stopping downloads and Docker takes a while: do it without a frozen window.
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.drain_events();
        self.poll_search();
        self.poll_resolve();
        if let Some(rx) = &self.docker_rx
            && let Ok(r) = rx.try_recv()
        {
            self.docker = Some(Some(r));
            self.docker_rx = None;
        }
        self.poll_update();
        if self.running.is_some()
            || self.searching.is_some()
            || self.update_rx.is_some()
            || self.resolving.is_some()
            || self.docker_rx.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        egui::Panel::left("nav")
            .exact_size(200.0)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(SIDEBAR)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ui, |ui| self.sidebar(ui));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::same(22)),
            )
            .show(ui, |ui| {
                if let Some(err) = self.fatal.clone() {
                    self.fatal_page(ui, &ctx, &err);
                    return;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| match self.page {
                        Page::Home => self.home(ui),
                        Page::Search => self.search_page(ui, &ctx),
                        Page::Downloads => self.downloads(ui, &ctx),
                        Page::History => self.history_page(ui, &ctx),
                        Page::Settings => self.settings(ui, &ctx),
                        Page::About => self.about(ui),
                    });
            });
        if self.ask_quit {
            self.quit_dialog(&ctx);
        }
        focus_ring(&ctx);
    }
}

impl Gui {
    fn quit_dialog(&mut self, ctx: &egui::Context) {
        let dialog = egui::Modal::new(egui::Id::unique("quit")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.label(
                RichText::new("Stop and close?")
                    .size(17.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.label(if self.running.is_some() {
                "Videos are still downloading. Unfinished ones continue next time."
            } else {
                "An update or login is still running."
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add(primary("Keep working")).clicked() {
                    self.ask_quit = false;
                }
                if ui.add(secondary("Stop and close")).clicked() {
                    self.quit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
        });
        if dialog.should_close() {
            self.ask_quit = false;
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(t) = &self.logo {
                ui.add(egui::Image::new(egui::load::SizedTexture::new(
                    t.id(),
                    vec2(40.0, 40.0),
                )));
            }
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("TikTok Downloader")
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.label(RichText::new("(Rust)").color(MUTED));
            });
        });
        ui.add_space(14.0);
        let busy = self.running.is_some();
        for (page, icon, label) in [
            (Page::Home, "🏠", "Home"),
            (Page::Search, "🔍", "Search"),
            (Page::Downloads, "⬇", "Downloads"),
            (Page::History, "🕘", "History"),
            (Page::Settings, "⚙", "Settings"),
            (Page::About, "ℹ", "About"),
        ] {
            let sel = self.page == page;
            let mut text = format!("{icon}   {label}");
            if page == Page::Downloads && busy {
                text.push_str("  ●");
            }
            let b = egui::Button::new(RichText::new(text).color(Color32::WHITE).size(15.0))
                .stroke(Stroke::NONE)
                .frame_when_inactive(sel)
                .min_size(vec2(ui.available_width(), 34.0));
            let b = if sel { b.fill(ACCENT_FILL) } else { b };
            if ui.add(b.right_text("")).clicked() {
                self.page = page;
                if page == Page::History {
                    self.history_dirty = true;
                }
            }
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.label(
                RichText::new(format!("App version {}", env!("CARGO_PKG_VERSION")))
                    .color(MUTED)
                    .size(12.0),
            );
            let ctx = ui.ctx().clone();
            let ready = self.update_rx.is_none() && self.running.is_none();
            if ui.add_enabled(ready, secondary("Update app")).clicked() {
                self.start_update(&ctx, tools::update_app());
            }
            self.login_row(ui, &ctx); // also shows the update result
        });
    }

    fn fatal_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, err: &str) {
        page_header(
            ui,
            "⚠",
            "Cannot start",
            "The downloader needs attention before it can run",
        );
        card().show(ui, |ui| {
            ui.label(RichText::new(err).color(Color32::WHITE));
        });
        if let Ok(dir) = crate::config::exe_dir()
            && ui.add(secondary("📁  Open program folder")).clicked()
        {
            open_folder(&dir);
        }
        // A broken version must still be able to update itself.
        if ui
            .add_enabled(self.update_rx.is_none(), primary("↻  Update app"))
            .clicked()
        {
            self.start_update(ctx, tools::update_app());
        }
        self.update_status(ui);
    }

    // ---------------- Home ----------------

    fn home(&mut self, ui: &mut egui::Ui) {
        ui.add_space(30.0);
        ui.vertical_centered(|ui| {
            ui.horizontal(|ui| {
                let w = 500.0;
                ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                if let Some(t) = &self.logo {
                    ui.add(egui::Image::new(egui::load::SizedTexture::new(
                        t.id(),
                        vec2(72.0, 72.0),
                    )));
                }
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("TikTok Downloader (Rust)")
                            .size(30.0)
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.label(
                        RichText::new("Download entire TikTok profile videos in highest quality")
                            .size(15.0)
                            .color(MUTED),
                    );
                });
            });
        });
        ui.add_space(36.0);
        let cards = [
            (
                "🔍",
                "Search User",
                "Find and select\nTikTok account",
                Page::Search,
            ),
            (
                "🔗",
                "Enter Profile URL",
                "Paste a TikTok profile link\n(e.g. https://tiktok.com/@user)",
                Page::Downloads,
            ),
            (
                "📚",
                "Batch Download",
                "Download multiple\nprofiles at once",
                Page::Downloads,
            ),
        ];
        let gap = 16.0;
        let w = ((ui.available_width() - gap * 2.0) / 3.0).clamp(180.0, 260.0);
        ui.horizontal(|ui| {
            ui.add_space(((ui.available_width() - (w * 3.0 + gap * 2.0)) / 2.0).max(0.0));
            for (icon, title, sub, page) in cards {
                let resp = card()
                    .show(ui, |ui| {
                        ui.set_width(w - 30.0);
                        ui.set_height(120.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new(icon).size(34.0).color(Color32::WHITE));
                            ui.label(
                                RichText::new(title)
                                    .size(17.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(RichText::new(sub).color(MUTED));
                        });
                    })
                    .response
                    .interact(egui::Sense::click());
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
                if resp.hovered() {
                    ui.painter().rect_stroke(
                        resp.rect,
                        CornerRadius::same(8),
                        Stroke::new(1.5, ACCENT),
                        egui::StrokeKind::Inside,
                    );
                }
                if resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    match page {
                        Page::Downloads => self.show_queue(),
                        _ => self.page = page,
                    }
                }
                ui.add_space(gap - 8.0);
            }
        });
        ui.add_space(30.0);
        let queued = self.queue.len();
        let retry = self
            .core
            .as_ref()
            .and_then(|a| a.db(|d| d.retryable_count()).ok())
            .unwrap_or(0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new(format!(
                    "{queued} profile(s) in the queue  •  {retry} unfinished video(s) to resume"
                ))
                .color(MUTED),
            );
            self.old_yt_dlp_note(ui);
        });
    }

    fn old_yt_dlp_note(&self, ui: &mut egui::Ui) {
        let today = crate::db::now().div_euclid(86_400);
        if let Some(age) = tools::yt_dlp_age_days(&self.versions.0, today)
            && age > tools::YTDLP_MAX_AGE_DAYS
        {
            ui.label(
                RichText::new(format!(
                    "yt-dlp, the download tool, is {age} days old. If downloads fail, update it in Settings → Updater."
                ))
                .color(AMBER),
            );
        }
    }

    // ---------------- Search ----------------

    fn search_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        page_header(
            ui,
            "🔍",
            "Search TikTok Users",
            "Search by username or display name",
        );
        let Some(core) = self.core.clone() else {
            return;
        };
        let s = &core.cfg.search;
        let any_provider = s.searxng.enabled || s.tavily.enabled || s.apify.enabled;
        let busy = self.searching.is_some();
        let web_busy = busy && self.searched_web;
        ui.horizontal(|ui| {
            let te = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("username, display name, @username or profile link")
                    .desired_width(ui.available_width() - 98.0)
                    .min_size(vec2(0.0, 32.0)),
            );
            if te.changed() {
                self.last_edit = Some(Instant::now());
            }
            let enter = te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if (ui
                .add_enabled(
                    !web_busy && any_provider,
                    primary("Search").min_size(vec2(90.0, 32.0)),
                )
                .clicked()
                || enter)
                && !web_busy
                && any_provider
            {
                self.run_search(ctx, false, true);
            }
        });

        // Exact username / URL: works with no search provider at all.
        let q = self.query.trim().to_string();
        let exact = profile::parse_input(&q)
            .ok()
            .or_else(|| profile::from_username(&q).ok());
        if let Some(p) = exact.clone() {
            card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    avatar(ui, &p.username, 30.0);
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(format!("@{}", p.username))
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.label(RichText::new("Use exactly this username").color(MUTED));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(self.running.is_none(), primary("⬇  Download"))
                            .clicked()
                        {
                            self.add_profiles(vec![p.clone()]);
                            for item in &mut self.queue {
                                item.selected = item.profile == p;
                            }
                            self.start(ctx, false);
                        }
                        if ui.add(secondary("+  Add to queue")).clicked() {
                            self.add_profiles(vec![p.clone()]);
                            self.show_queue();
                        }
                    });
                });
            });
        }

        if profile::is_short_link(&q) {
            card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("TikTok share link")
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.label(
                            RichText::new("Opened to find the profile, then added to the queue")
                                .color(MUTED),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(self.resolving.is_none(), primary("+  Add to queue"))
                            .clicked()
                        {
                            self.resolve_links(ctx, vec![q.clone()]);
                            self.show_queue();
                        }
                    });
                });
            });
        }

        // Debounced as-you-type search: the exact username and the cache only.
        let typed_is_link = q.contains("tiktok.com") || q.contains("://");
        if let Some(t) = self.last_edit {
            let wait = Duration::from_millis(s.debounce_ms);
            if q.chars().count() < 3 || typed_is_link || !s.searxng.enabled {
                self.last_edit = None;
            } else if t.elapsed() >= wait {
                if !busy && q != self.searched_query {
                    self.run_search(ctx, false, false);
                } else if !busy {
                    self.last_edit = None;
                }
            } else {
                ctx.request_repaint_after(wait - t.elapsed());
            }
        }

        if !any_provider {
            card().show(ui, |ui| {
                ui.label(RichText::new("Name search isn't set up").strong().color(AMBER));
                ui.label("Searching by name needs a one-time setup. It is free and never needs a card.");
                ui.label("You don't need it to download: type an exact @username or paste a profile link above.");
                if ui.add(secondary("⚙  Search settings")).clicked() {
                    self.page = Page::Settings;
                    self.settings_tab = SettingsTab::Search;
                }
            });
        }
        let recent = core.db(|d| d.recent_searches(8)).unwrap_or_default();
        if !recent.is_empty() && any_provider {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Recent:").color(MUTED));
                for r in recent {
                    if ui.small_button(&r).clicked() && !web_busy {
                        self.query = r;
                        self.run_search(ctx, false, true);
                    }
                }
            });
        }
        if busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching free providers…");
            });
        }
        match &self.docker {
            Some(None) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Starting local SearXNG (Docker)…");
                });
            }
            Some(Some(Err(e))) => {
                ui.label(
                    RichText::new(format!("Local SearXNG: {e}"))
                        .color(AMBER)
                        .size(12.5),
                );
            }
            _ => {}
        }
        for n in &self.search_notes {
            ui.label(RichText::new(n).color(AMBER).size(12.5));
        }
        if self.results.is_empty() {
            if !busy && !self.searched_query.is_empty() && self.search_source.is_none() {
                ui.label(
                    RichText::new(format!(
                        "{} \"{}\".{}",
                        if self.searched_web {
                            "No results for"
                        } else {
                            "Couldn't confirm an account named exactly"
                        },
                        self.searched_query,
                        if self.searched_web {
                            ""
                        } else {
                            " Press Search to look for similar names."
                        }
                    ))
                    .color(MUTED),
                );
            }
            return;
        }
        ui.label(
            RichText::new(format!(
                "{} accounts found  ·  from {}  ·  some may be other people, so check the @username",
                self.results.len(),
                self.search_source.as_deref().unwrap_or("search")
            ))
            .color(MUTED),
        );
        let ready = self.avatars_ready.clone();
        for i in 0..self.results.len() {
            let p = self.results[i].clone();
            let sel = self.checked[i];
            let frame = card().stroke(Stroke::new(
                if sel { 1.5 } else { 1.0 },
                if sel { ACCENT } else { BORDER },
            ));
            // The click area goes behind the contents, so the link and checkbox get their own clicks.
            let resp = ui
                .scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
                    ui.style_mut().interaction.selectable_labels = false;
                    frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            profile_photo(ui, &p.username, 38.0, &ready);
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(
                                            p.display_name.as_deref().unwrap_or(&p.username),
                                        )
                                        .strong()
                                        .color(Color32::WHITE),
                                    );
                                    if p.verified == Some(true) {
                                        ui.label(RichText::new("✔").color(CYAN));
                                    }
                                });
                                ui.label(RichText::new(format!("@{}", p.username)).color(MUTED));
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                check(ui, &mut self.checked[i], &format!("Select @{}", p.username));
                                ui.label(format!(
                                    "{} Followers  |  {} Videos",
                                    fmt_count(p.follower_count),
                                    fmt_count(p.video_count)
                                ));
                                ui.hyperlink_to("View on TikTok", &p.profile_url);
                            });
                        });
                    });
                })
                .response;
            if resp.clicked() {
                self.checked[i] = !self.checked[i];
            }
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let picked: Vec<Profile> = self
                .results
                .iter()
                .zip(&self.checked)
                .filter(|(_, c)| **c)
                .filter_map(|(p, _)| profile::from_username(&p.username).ok())
                .collect();
            let n = picked.len();
            if ui
                .add_enabled(n > 0, secondary(&format!("+  Add {n} to queue")))
                .clicked()
            {
                self.add_profiles(picked.clone());
                self.show_queue();
            }
            if ui
                .add_enabled(
                    n > 0 && self.running.is_none(),
                    primary(&format!("⬇  Download {n} now")),
                )
                .clicked()
            {
                self.add_profiles(picked.clone());
                for q in &mut self.queue {
                    q.selected = picked.contains(&q.profile);
                }
                self.start(ctx, false);
            }
            if self.cursor.is_some() && ui.add_enabled(!busy, secondary("Load more")).clicked() {
                self.run_search(ctx, true, true);
            }
        });
    }

    // ---------------- Downloads ----------------

    fn downloads(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.running.is_some() {
            return self.progress_view(ui);
        }
        if self.finished.is_some() {
            return self.finished_view(ui);
        }
        ui.horizontal(|ui| {
            page_header(ui, "📚", "Download Queue", "Manage profiles to download");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let n = self.queue.iter().filter(|q| q.selected).count();
                if ui
                    .add_enabled(n > 0, primary(&format!("▶  Start {n}")))
                    .clicked()
                {
                    self.start(ctx, false);
                }
                let label = if self.confirm_clear {
                    "Really clear the list?"
                } else {
                    "🗑  Clear list"
                };
                let clear = ui
                    .add_enabled(!self.queue.is_empty(), secondary(label))
                    .on_hover_text("Empties this list. Downloaded videos are kept.");
                if clear.clicked() {
                    if self.confirm_clear {
                        self.queue.clear();
                        self.save_queue();
                    }
                    self.confirm_clear = !self.confirm_clear;
                } else if clear.clicked_elsewhere() {
                    self.confirm_clear = false;
                }
            });
        });
        card().show(ui, |ui| {
            ui.label(RichText::new("Add profile(s)").strong().color(Color32::WHITE));
            ui.horizontal(|ui| {
                let te = ui.add(
                    egui::TextEdit::singleline(&mut self.add_input)
                        .hint_text("@username, profile link or video link  (several: separate with spaces)")
                        .desired_width(ui.available_width() - 98.0)
                        .min_size(vec2(0.0, 32.0)),
                );
                let enter = te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                // A second share link has to wait until the first one is opened.
                let free = self.resolving.is_none();
                let add = primary("+ Add").min_size(vec2(90.0, 32.0));
                if (ui.add_enabled(free, add).clicked() || enter) && free {
                    match parse_many(&self.add_input) {
                        Ok((ps, share)) => {
                            self.add_profiles(ps);
                            self.resolve_links(ctx, share);
                            self.add_input.clear();
                            self.add_error = None;
                        }
                        Err(e) => self.add_error = Some(e),
                    }
                }
            });
            if self.resolving.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Opening share link…");
                });
            }
            if let Some(e) = &self.add_error {
                ui.label(RichText::new(e).color(ACCENT));
            }
        });
        ui.add_space(8.0);
        if self.queue.is_empty() {
            ui.label(
                RichText::new(
                    "The queue is empty. Add a profile above or pick accounts on the Search page.",
                )
                .color(MUTED),
            );
            return;
        }
        let out_root = self
            .core
            .as_ref()
            .map(|a| a.paths.output.clone())
            .unwrap_or_default();
        let mut remove = None;
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::horizontal().show(ui, |ui| {
                egui::Grid::new("queue")
                    .num_columns(7)
                    .spacing(vec2(18.0, 10.0))
                    .striped(true)
                    .show(ui, |ui| {
                        for h in ["", "#", "Profile", "Videos", "Output Folder", "Status"] {
                            ui.label(RichText::new(h).color(MUTED).strong());
                        }
                        ui.label("");
                        ui.end_row();
                        for (i, q) in self.queue.iter_mut().enumerate() {
                            check(
                                ui,
                                &mut q.selected,
                                &format!("Download @{}", q.profile.username),
                            );
                            ui.label((i + 1).to_string());
                            ui.horizontal(|ui| {
                                avatar(ui, &q.profile.username, 26.0);
                                ui.label(
                                    RichText::new(format!("@{}", q.profile.username))
                                        .color(Color32::WHITE),
                                );
                            });
                            ui.label(q.found.map(|f| f.to_string()).unwrap_or_else(|| "—".into()));
                            let dir = out_root.join(folder_name(&q.profile.username));
                            if ui
                                .link(format!("output\\{}\\", folder_name(&q.profile.username)))
                                .on_hover_text(dir.display().to_string())
                                .clicked()
                            {
                                open_folder(&dir);
                            }
                            status_badge(ui, q.status);
                            if ui
                                .small_button("Remove")
                                .on_hover_text("Remove from queue")
                                .clicked()
                            {
                                remove = Some(i);
                            }
                            ui.end_row();
                        }
                    });
            });
        });
        if let Some(i) = remove {
            self.queue.remove(i);
            self.save_queue();
        }
    }

    fn progress_view(&mut self, ui: &mut egui::Ui) {
        // Profiles added during the run are still Ready: they aren't part of it.
        let active: Vec<&QueueItem> = self
            .queue
            .iter()
            .filter(|q| q.status != Status::Ready)
            .collect();
        let added = self
            .queue
            .iter()
            .filter(|q| q.selected && q.status == Status::Ready)
            .count();
        ui.horizontal(|ui| {
            page_header(
                ui,
                "⬇",
                "Downloading…",
                &format!("Downloading videos from {} profile(s)", active.len()),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let stopping = self.running.as_ref().is_some_and(|r| r.stopping);
                let label = if stopping {
                    "Stopping…"
                } else {
                    "⏹  Stop All"
                };
                let b = egui::Button::new(RichText::new(label).color(ACCENT))
                    .stroke(Stroke::new(1.0, ACCENT))
                    .fill(Color32::TRANSPARENT)
                    .min_size(vec2(0.0, 32.0));
                if ui
                    .add_enabled(!stopping, b)
                    .on_hover_text("Stops safely; partial downloads resume next time")
                    .clicked()
                    && let Some(r) = &mut self.running
                {
                    let _ = r.cancel.send(true);
                    r.stopping = true;
                }
            });
        });
        let mut total_videos = 0usize;
        let mut total_done = 0usize;
        let mut total_bytes = 0i64;
        let mut total_speed = 0.0;
        for q in &active {
            let speed: f64 = self
                .jobs
                .values()
                .filter(|j| j.username == q.profile.username)
                .map(|j| j.speed)
                .sum();
            let partial: u64 = self
                .jobs
                .values()
                .filter(|j| j.username == q.profile.username)
                .map(|j| j.downloaded)
                .sum();
            total_speed += speed;
            total_bytes += q.bytes + partial as i64;
            total_videos += q.to_download.unwrap_or(0);
            total_done += q.done;
            card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    avatar(ui, &q.profile.username, 40.0);
                    ui.vertical(|ui| {
                        let title = match (q.status, q.found) {
                            (Status::Scanning, Some(f)) => {
                                format!("@{}  (scanning… {f} posts found)", q.profile.username)
                            }
                            (Status::Scanning, None) => {
                                format!("@{}  (scanning profile…)", q.profile.username)
                            }
                            (_, Some(f)) => format!("@{}  ({f} posts)", q.profile.username),
                            _ => format!("@{}", q.profile.username),
                        };
                        let frac = match q.to_download {
                            Some(0) => 1.0,
                            Some(n) => q.done as f32 / n as f32,
                            None => 0.0,
                        };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(title).strong().color(Color32::WHITE));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                status_badge(ui, q.status);
                                if q.to_download.is_some() {
                                    ui.label(
                                        RichText::new(format!("{:.0}%", frac * 100.0)).strong(),
                                    );
                                }
                            });
                        });
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .fill(ACCENT)
                                .desired_height(8.0)
                                .desired_width(ui.available_width()),
                        );
                        let eta = match (q.started, q.to_download) {
                            (Some(t), Some(n)) if q.done > 0 && n > q.done => fmt_eta(
                                t.elapsed().as_secs_f64() / q.done as f64 * (n - q.done) as f64,
                            ),
                            _ => "—".into(),
                        };
                        let mut detail = match q.to_download {
                            Some(n) => format!(
                                "{} / {n} new videos  •  {}/s  •  ETA {eta}",
                                q.done,
                                human_bytes(speed as u64)
                            ),
                            None => "Waiting…".into(),
                        };
                        if q.already > 0 {
                            detail.push_str(&format!("  •  {} already downloaded", q.already));
                        }
                        if q.failed > 0 {
                            detail.push_str(&format!("  •  {} failed", q.failed));
                        }
                        if !q.complete {
                            detail.push_str("  •  TikTok did not show every post");
                        }
                        ui.label(RichText::new(detail).color(MUTED));
                        if let Some(e) = &q.error {
                            ui.label(RichText::new(e).color(ACCENT));
                        }
                    });
                });
            });
        }
        if added > 0 {
            ui.label(
                RichText::new(format!(
                    "{added} more in the queue. Press Start again when this download finishes."
                ))
                .color(AMBER),
            );
        }
        if !self.jobs.is_empty() {
            ui.add_space(4.0);
            ui.label(RichText::new("Downloading now").strong());
            for (id, j) in &self.jobs {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("@{} · {id}", j.username))
                            .monospace()
                            .color(MUTED),
                    );
                    match j.total {
                        Some(t) if t > 0 && j.state == "downloading" => {
                            let f = j.downloaded as f32 / t as f32;
                            ui.add(
                                egui::ProgressBar::new(f)
                                    .fill(CYAN)
                                    .desired_width(220.0)
                                    .text(format!("{:.0}%", f * 100.0)),
                            );
                        }
                        _ => {
                            ui.spinner();
                        }
                    }
                    ui.label(RichText::new(&j.state).color(MUTED));
                });
            }
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(format!("⬇ Total: {total_done} / {total_videos}"));
            ui.separator();
            ui.label(format!("Speed: {}/s", human_bytes(total_speed as u64)));
            ui.separator();
            ui.label(format!(
                "Downloaded: {}",
                human_bytes(total_bytes.max(0) as u64)
            ));
        });
        self.log_view(ui);
    }

    fn log_view(&self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Activity log")
            .default_open(false)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for l in &self.log {
                            let c = if l.starts_with("[FAIL]") {
                                ACCENT
                            } else if l.starts_with("[WARN]") {
                                AMBER
                            } else if l.starts_with("[OK]") {
                                GREEN
                            } else {
                                MUTED
                            };
                            ui.label(RichText::new(l).monospace().size(12.5).color(c));
                        }
                    });
            });
    }

    fn finished_view(&mut self, ui: &mut egui::Ui) {
        let Some(f) = &self.finished else { return };
        let (icon, color, title) = if f.cancelled {
            ("⏹", AMBER, "Download Stopped")
        } else if f.failed {
            ("⚠", ACCENT, "Finished with Errors")
        } else if f.incomplete {
            ("⚠", AMBER, "Finished, Some Videos Not Listed")
        } else if f.totals.unavailable > 0 {
            ("⚠", AMBER, "Finished, Some Videos Not Available")
        } else {
            ("✔", GREEN, "Download Completed")
        };
        let mut needs_login = false;
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(icon).size(48.0).color(color));
            ui.label(
                RichText::new(title)
                    .size(26.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            let n = f.folders.len();
            let mut sub = format!("Processed {n} profile(s).");
            if f.incomplete {
                sub.push_str(" TikTok did not show all posts. Download again later.");
            }
            if f.cancelled {
                sub.push_str(" Partial downloads were kept and will resume next time.");
            }
            ui.label(RichText::new(sub).color(MUTED));
            for q in self.queue.iter().filter(|q| q.selected) {
                if let Some(e) = &q.error {
                    ui.label(RichText::new(format!("@{}: {e}", q.profile.username)).color(ACCENT));
                    needs_login |= e.contains("Log in to TikTok");
                }
            }
        });
        if needs_login {
            self.login_row(ui, &ui.ctx().clone());
        }
        let Some(f) = &self.finished else { return };
        ui.add_space(18.0);
        let t = &f.totals;
        let tiles = [
            ("✔", t.verified, "Downloaded", GREEN),
            ("⊖", t.already, "Already had", MUTED),
            ("⚠", t.unavailable, "Not available", AMBER),
            ("✖", t.failed, "Failed", ACCENT),
        ];
        let w = 150.0;
        ui.horizontal_top(|ui| {
            // Each card is 2 wider than `w` (its border), with a gap of 8.
            ui.add_space(((ui.available_width() - (w + 10.0) * 4.0) / 2.0).max(0.0));
            for (icon, n, label, c) in tiles {
                card().show(ui, |ui| {
                    ui.set_width(w - 28.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(icon).size(26.0).color(c));
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(n.to_string())
                                    .size(22.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(RichText::new(label).color(MUTED).size(12.5));
                        });
                    });
                });
            }
        });
        ui.add_space(6.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new(format!(
                    "Storage added: {}",
                    human_bytes(t.bytes_added.max(0) as u64)
                ))
                .color(MUTED),
            );
            if t.unavailable > 0 {
                ui.label(
                    RichText::new(format!(
                        "{} posts could not be downloaded: TikTok's website gave no video file, or the post is private, removed or blocked. They are checked again next time.",
                        t.unavailable
                    ))
                    .color(AMBER),
                );
            }
            if t.nonvideo > 0 {
                ui.label(
                    RichText::new(format!("{} photo or live posts were skipped.", t.nonvideo))
                        .color(MUTED),
                );
            }
            if t.cancelled > 0 {
                ui.label(
                    RichText::new(format!("{} videos were not downloaded yet.", t.cancelled))
                        .color(MUTED),
                );
            }
        });
        ui.add_space(14.0);
        let folders = f.folders.clone();
        let unfinished = t.failed + t.cancelled > 0;
        let mut retry = false;
        ui.horizontal(|ui| {
            let w = if unfinished { 690.0 } else { 460.0 };
            ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
            if unfinished {
                retry = ui.add(primary("↻  Try unfinished videos again")).clicked();
            }
            if ui.add(secondary("📁  Open Output Folder")).clicked() {
                match folders.as_slice() {
                    [one] => open_folder(one),
                    _ => {
                        if let Some(a) = &self.core {
                            open_folder(&a.paths.output);
                        }
                    }
                }
            }
            if ui.add(secondary("🕘  View History")).clicked() {
                self.page = Page::History;
                self.history_dirty = true;
            }
            if ui.add(secondary("↩  Back to Queue")).clicked() {
                self.finished = None;
            }
        });
        ui.add_space(10.0);
        self.log_view(ui);
        if retry {
            self.start(&ui.ctx().clone(), true);
        }
    }

    // ---------------- History ----------------

    fn history_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(core) = self.core.clone() else {
            return;
        };
        if self.history_dirty {
            self.history = core.db(|d| d.recent_sessions(100)).unwrap_or_default();
            self.retryable = core.db(|d| d.retryable_count()).unwrap_or(0);
            self.history_dirty = false;
        }
        ui.horizontal(|ui| {
            page_header(ui, "🕘", "Download History", "View past download records");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.history_filter)
                        .hint_text("🔍 Search history…")
                        .desired_width(200.0),
                );
                let n = self.retryable;
                if ui
                    .add_enabled(
                        n > 0 && self.running.is_none(),
                        primary(&format!("↻  Resume / retry {n}")),
                    )
                    .on_hover_text("Retry failed, cancelled and interrupted videos")
                    .clicked()
                {
                    self.start(ctx, true);
                }
            });
        });
        if self.history.is_empty() {
            ui.label(RichText::new("No downloads yet.").color(MUTED));
            return;
        }
        let filter = self
            .history_filter
            .trim()
            .trim_start_matches('@')
            .to_ascii_lowercase();
        card().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::ScrollArea::horizontal().show(ui, |ui| {
                egui::Grid::new("history")
                    .num_columns(9)
                    .spacing(vec2(22.0, 10.0))
                    .striped(true)
                    .show(ui, |ui| {
                        for h in [
                            "Date & Time",
                            "Profile",
                            "New videos",
                            "Already had",
                            "Not available",
                            "Failed",
                            "Size",
                            "Status",
                            "",
                        ] {
                            ui.label(RichText::new(h).color(MUTED).strong());
                        }
                        ui.end_row();
                        for s in &self.history {
                            if !filter.is_empty()
                                && !s.profiles.iter().any(|(u, _)| u.contains(&filter))
                            {
                                continue;
                            }
                            ui.label(&s.started);
                            ui.horizontal(|ui| match s.profiles.as_slice() {
                                [] => {
                                    ui.label(RichText::new("—").color(MUTED));
                                }
                                [(u, _)] => {
                                    avatar(ui, u, 22.0);
                                    ui.label(format!("@{u}"));
                                }
                                many => {
                                    avatar(ui, &many[0].0, 22.0);
                                    ui.label(format!("@{} +{}", many[0].0, many.len() - 1));
                                }
                            });
                            ui.label(s.verified.to_string());
                            ui.label(s.already.to_string());
                            ui.label(if s.unavailable > 0 {
                                RichText::new(s.unavailable.to_string()).color(AMBER)
                            } else {
                                RichText::new("0")
                            });
                            ui.label(if s.failed > 0 {
                                RichText::new(s.failed.to_string()).color(ACCENT)
                            } else {
                                RichText::new("0")
                            });
                            ui.label(human_bytes(s.bytes.max(0) as u64));
                            let (t, c) = match s.status.as_str() {
                                "completed" => ("Completed", GREEN),
                                "cancelled" => ("Cancelled", AMBER),
                                "incomplete" => ("Incomplete", AMBER),
                                "interrupted" => ("Interrupted", AMBER),
                                "running" => ("Running", CYAN),
                                _ => ("Failed", ACCENT_TEXT),
                            };
                            badge(ui, t, c);
                            if let Some((_, dir)) = s.profiles.first()
                                && ui
                                    .small_button("Open")
                                    .on_hover_text("Open output folder")
                                    .clicked()
                            {
                                open_folder(&core.paths.output.join(dir));
                            }
                            ui.end_row();
                        }
                    });
            });
        });
    }

    // ---------------- Settings ----------------

    fn settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        page_header(
            ui,
            "⚙",
            "Settings",
            "Configure downloader, quality, and output",
        );
        let Some(core) = self.core.clone() else {
            return;
        };
        ui.horizontal_top(|ui| {
            card().show(ui, |ui| {
                ui.set_width(150.0);
                ui.vertical(|ui| {
                    for (tab, label) in [
                        (SettingsTab::General, "⚙  General"),
                        (SettingsTab::Download, "⬇  Download"),
                        (SettingsTab::Output, "📁  Output"),
                        (SettingsTab::Search, "🔍  Search"),
                        (SettingsTab::Updater, "↻  Updater"),
                    ] {
                        let sel = self.settings_tab == tab;
                        let b = egui::Button::new(RichText::new(label).color(Color32::WHITE))
                            .stroke(Stroke::NONE)
                            .frame_when_inactive(sel)
                            .min_size(vec2(150.0, 30.0));
                        let b = if sel { b.fill(ACCENT_FILL) } else { b };
                        if ui.add(b).clicked() {
                            self.settings_tab = tab;
                        }
                    }
                });
            });
            card().show(ui, |ui| {
                ui.set_width(ui.available_width().max(420.0));
                ui.vertical(|ui| {
                    match self.settings_tab {
                        SettingsTab::General => self.settings_general(ui),
                        SettingsTab::Download => self.settings_download(ui, ctx),
                        SettingsTab::Output => self.settings_output(ui),
                        SettingsTab::Search => self.settings_search(ui, ctx),
                        SettingsTab::Updater => self.settings_updater(ui, ctx),
                    }
                    if self.settings_tab != SettingsTab::Updater {
                        ui.add_space(12.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            let changed = self.edit != *core.cfg;
                            if ui.add_enabled(changed, primary("💾  Save")).clicked() {
                                self.save_settings(&core, ctx);
                            }
                            if ui.add_enabled(changed, secondary("Undo changes")).clicked() {
                                self.edit = (*core.cfg).clone();
                                self.settings_msg = None;
                            }
                            if changed && self.edit != *core.cfg {
                                ui.label(RichText::new("Not saved yet").color(AMBER));
                            }
                        });
                        let saved = self.edit == *core.cfg;
                        if let Some((ok, m)) = &self.settings_msg
                            && (saved || !ok || m.starts_with("Key"))
                        {
                            ui.label(RichText::new(m).color(if *ok { GREEN } else { ACCENT }));
                        }
                    }
                });
            });
        });
    }

    fn setting_row(ui: &mut egui::Ui, title: &str, help: &str, add: impl FnOnce(&mut egui::Ui)) {
        ui.horizontal(|ui| {
            let text_w = (ui.available_width() - 190.0).max(200.0);
            ui.vertical(|ui| {
                ui.set_max_width(text_w);
                ui.label(RichText::new(title).strong().color(Color32::WHITE));
                ui.add(egui::Label::new(RichText::new(help).color(MUTED).size(12.5)).wrap());
            });
            ui.with_layout(Layout::right_to_left(Align::Center), add);
        });
        ui.add_space(6.0);
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("General").size(17.0).strong());
        let d = &mut self.edit.download;
        Self::setting_row(
            ui,
            "Videos at the Same Time",
            "More is faster, but TikTok may slow you down (1 is gentlest)",
            |ui| {
                egui::ComboBox::from_id_salt("jobs")
                    .selected_text(d.max_concurrent_downloads.to_string())
                    .show_ui(ui, |ui| {
                        for n in 1..=8 {
                            ui.selectable_value(&mut d.max_concurrent_downloads, n, n.to_string());
                        }
                    });
            },
        );
        Self::setting_row(
            ui,
            "Video Quality",
            "Always the highest quality TikTok offers, never re-encoded",
            |ui| {
                ui.label(RichText::new("Highest Available").color(Color32::WHITE));
            },
        );
        Self::setting_row(
            ui,
            "Videos Only",
            "Skip photo posts, carousels, audio-only posts and lives",
            |ui| {
                toggle(ui, &mut d.video_only, "Videos only");
            },
        );
        Self::setting_row(
            ui,
            "Skip Unknown Post Types",
            "Skip posts that can't be confirmed as videos",
            |ui| {
                toggle(
                    ui,
                    &mut d.skip_unknown_post_types,
                    "Skip unknown post types",
                );
            },
        );
        Self::setting_row(
            ui,
            "Auto Skip Existing",
            "Skip videos that are already downloaded",
            |ui| {
                toggle(ui, &mut d.skip_existing, "Skip existing videos");
            },
        );
    }

    fn login_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let ready = self.update_rx.is_none() && self.running.is_none();
        // Its own height: the sidebar lays out from the bottom up, where `horizontal` overlaps.
        let row = vec2(ui.available_width(), 32.0);
        ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
            if !self.logged_in {
                if ui.add_enabled(ready, primary("Log in to TikTok")).clicked() {
                    self.start_update(ctx, crate::login::log_in());
                }
            } else {
                ui.label(RichText::new("✔ Logged in").color(GREEN));
                if ui.add_enabled(ready, secondary("Log out")).clicked() {
                    self.update_msg = Some(match crate::login::log_out() {
                        Ok(()) => (true, "Login removed from this PC.".into()),
                        Err(e) => (false, format!("Could not remove the login: {e}")),
                    });
                    self.logged_in = crate::login::saved();
                }
            }
        });
        self.update_status(ui);
    }

    fn settings_download(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new("Download").size(17.0).strong());
        let d = &mut self.edit.download;
        Self::setting_row(
            ui,
            "Network Retries",
            "How often a broken connection is tried again",
            |ui| {
                if ui
                    .add(egui::DragValue::new(&mut d.retries).range(0..=50))
                    .changed()
                {
                    d.fragment_retries = d.retries;
                }
            },
        );
        Self::setting_row(
            ui,
            "Video Retries",
            "Extra attempts for a video that failed, with longer and longer pauses",
            |ui| {
                ui.add(egui::DragValue::new(&mut d.job_retries).range(0..=20));
            },
        );
        Self::setting_row(
            ui,
            "Pause Between Videos (ms)",
            "Random pause between starting videos, to be gentle on TikTok",
            |ui| {
                ui.add(
                    egui::DragValue::new(&mut d.max_start_interval_ms)
                        .range(0..=60_000)
                        .prefix("max "),
                );
                ui.add(
                    egui::DragValue::new(&mut d.min_start_interval_ms)
                        .range(0..=60_000)
                        .prefix("min "),
                );
            },
        );
        Self::setting_row(
            ui,
            "Verify Files",
            "Check that every finished file is a playable video",
            |ui| {
                toggle(ui, &mut d.verify_files, "Verify files");
            },
        );
        Self::setting_row(
            ui,
            "Resume Partial Downloads",
            "Continue half-finished videos instead of starting over",
            |ui| {
                toggle(ui, &mut d.resume, "Resume partial downloads");
            },
        );
        ui.add_space(8.0);
        ui.label(RichText::new("TikTok Login (optional)").color(Color32::WHITE));
        ui.label(RichText::new("For accounts TikTok only shows after logging in. You log in on TikTok's own page; the app never sees your password. The login is kept in Windows Credential Manager on this PC and used for all downloads. Heavy downloading could get your TikTok account limited.").color(MUTED));
        self.login_row(ui, ctx);
    }

    fn settings_output(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Output").size(17.0).strong());
        ui.label(
            RichText::new("Videos are saved to <output folder>\\<username>\\YYYYMMDD_videoID.mp4")
                .color(MUTED),
        );
        ui.add_space(6.0);
        ui.label("Output folder (absolute, or relative to the program folder):");
        ui.add(
            egui::TextEdit::singleline(&mut self.edit.app.output_dir).desired_width(f32::INFINITY),
        );
        ui.label(
            RichText::new(
                "If you change this folder, videos in the old one are downloaded again unless you move them too.",
            )
            .color(MUTED),
        );
        if let Some(core) = &self.core
            && ui
                .add(secondary("📁  Open current output folder"))
                .clicked()
        {
            open_folder(&core.paths.output);
        }
    }

    fn poll_quota(&mut self) {
        let Some(rx) = &self.quota_rx else { return };
        let mut done = false;
        loop {
            match rx.try_recv() {
                Ok((id, r)) => {
                    self.quota.insert(id, r);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            self.quota_rx = None;
        }
    }

    /// Asks each enabled provider (with the settings being edited) whether it can
    /// run for free right now, and how much free allowance is left.
    fn check_quotas(&mut self, ctx: &egui::Context) {
        let cfg = self.edit.search.clone();
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        self.quota.clear();
        self.rt.spawn(async move {
            let (providers, notes) = search::providers_from_config(&cfg);
            for n in notes {
                let id = if n.starts_with("SearXNG") {
                    "searxng"
                } else if n.starts_with("Tavily") {
                    "tavily"
                } else {
                    "apify"
                };
                let _ = tx.send((id, Err(n)));
            }
            for p in &providers {
                let r = match p.check_free().await {
                    Ok(Some(q)) => Ok(format!("Available. {q}")),
                    Ok(None) if p.id() == "searxng" => {
                        match search::search_with_retry(p.as_ref(), "tiktok", None).await {
                            Ok(_) => Ok("Available. Free, no quota.".to_string()),
                            Err(e) => Err(e.to_string()),
                        }
                    }
                    Ok(None) => Ok("Available.".to_string()),
                    Err(e) => Err(e.to_string()),
                };
                let _ = tx.send((p.id(), r));
                ctx.request_repaint();
            }
        });
        self.quota_rx = Some(rx);
    }

    fn provider_status(&self, ui: &mut egui::Ui, id: &'static str, enabled: bool) {
        let core = self.core.as_ref();
        let period = crate::db::usage_period();
        let usage = core
            .and_then(|a| a.db(|d| d.usage(id, &period)).ok())
            .unwrap_or_default();
        let used = match id {
            "tavily" => format!("{:.0} credits counted this month", usage.units),
            "apify" => format!(
                "${:.2} counted this month (worst case per run)",
                usage.units
            ),
            _ => format!("{} searches this month", usage.requests),
        };
        ui.label(RichText::new(used).color(MUTED).size(12.5));
        if usage.exhausted {
            ui.label(
                RichText::new("Its free allowance was used up at the last search. It is checked again on the next one.")
                    .color(AMBER)
                    .size(12.5),
            );
        }
        match (enabled, self.quota.get(id)) {
            (false, _) => {}
            (true, Some(Ok(m))) => {
                ui.label(RichText::new(format!("●  {m}")).color(GREEN).size(12.5));
            }
            (true, Some(Err(m))) => {
                ui.label(
                    RichText::new(format!("●  Unavailable: {m}"))
                        .color(ACCENT)
                        .size(12.5),
                );
            }
            (true, None) => {}
        }
    }

    fn secret_row(
        ui: &mut egui::Ui,
        which: (&'static str, &'static str),
        input: &mut String,
        hint: &str,
        msg: &mut Option<(bool, String)>,
    ) {
        let saved = search::secret(which).is_some();
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(input)
                    .password(true)
                    .hint_text(hint)
                    .desired_width(300.0),
            );
            if ui
                .add(secondary("Save key"))
                .on_hover_text("Stored in Windows Credential Manager, never in config.toml")
                .clicked()
            {
                *msg = Some(match search::store_secret(which, input) {
                    Ok(()) if input.trim().is_empty() => (true, "Key removed.".into()),
                    Ok(()) => (true, "Key saved to Windows Credential Manager.".into()),
                    Err(e) => (false, format!("Could not save key: {e}")),
                });
                input.clear();
            }
            ui.label(
                RichText::new(if saved { "key saved" } else { "no key" })
                    .color(if saved { GREEN } else { MUTED })
                    .size(12.5),
            );
        });
    }

    fn settings_search(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.poll_quota();
        ui.label(RichText::new("Search").size(17.0).strong());
        ui.label(RichText::new("Name search tries the enabled free providers in order: SearXNG, then Tavily, then Apify. Exact @usernames and profile URLs never need a provider.").color(MUTED));
        ui.add_space(6.0);
        Self::setting_row(
            ui,
            "Free-only mode",
            "Always on. Paid plans, pay-as-you-go and overages are never used; a provider is skipped when its free plan can't be confirmed.",
            |ui| {
                let mut on = search::FREE_ONLY;
                ui.add_enabled_ui(false, |ui| toggle(ui, &mut on, "Free-only mode"))
                    .response
                    .on_disabled_hover_text("Free-only mode can't be turned off");
            },
        );
        {
            let s = &mut self.edit.search;
            Self::setting_row(ui, "Results per Page", "1-20", |ui| {
                ui.add(egui::DragValue::new(&mut s.page_size).range(1..=20));
            });
            Self::setting_row(
                ui,
                "Cache (hours)",
                "Repeat searches are answered locally",
                |ui| {
                    ui.add(egui::DragValue::new(&mut s.cache_hours).range(1..=168));
                },
            );
            Self::setting_row(
                ui,
                "Search While Typing (ms)",
                "Pause before an automatic search; only checks the exact username and saved results",
                |ui| {
                    ui.add(egui::DragValue::new(&mut s.debounce_ms).range(300..=5000));
                },
            );
            Self::setting_row(
                ui,
                "Timeout (seconds)",
                "SearXNG and Tavily requests",
                |ui| {
                    ui.add(egui::DragValue::new(&mut s.timeout_seconds).range(1..=120));
                },
            );
        }

        // SearXNG
        ui.add_space(4.0);
        let on = self.edit.search.searxng.enabled;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::setting_row(ui, "1. SearXNG", "Free and unlimited. Use your own instance (e.g. Docker on http://localhost:8080) with `json` added to search.formats. Name the container searxng, so the app can start it for you.", |ui| {
                toggle(ui, &mut self.edit.search.searxng.enabled, "SearXNG");
            });
            ui.add(
                egui::TextEdit::singleline(&mut self.edit.search.searxng.url)
                    .hint_text("http://localhost:8080")
                    .desired_width(f32::INFINITY),
            );
            self.provider_status(ui, "searxng", on);
        });

        // Tavily
        let on = self.edit.search.tavily.enabled;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::setting_row(ui, "2. Tavily (free plan)", "1,000 free credits a month, no card. Used only on the free Researcher plan with pay-as-you-go off. 1 credit per search.", |ui| {
                toggle(ui, &mut self.edit.search.tavily.enabled, "Tavily");
            });
            Self::secret_row(ui, search::TAVILY_SECRET, &mut self.tavily_key, "tvly-… API key", &mut self.settings_msg);
            Self::setting_row(ui, "Monthly credit cap", "Stops before the free allowance runs out", |ui| {
                ui.add(
                    egui::DragValue::new(&mut self.edit.search.tavily.monthly_credit_cap)
                        .range(0..=crate::config::TAVILY_FREE_CREDITS),
                );
            });
            self.provider_status(ui, "tavily", on);
        });

        // Apify
        let on = self.edit.search.apify.enabled;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            Self::setting_row(ui, "3. Apify (Free plan)", "$5 free usage a month, no card; the Free plan pauses instead of billing. Gives follower counts and avatars. Each run is capped.", |ui| {
                toggle(ui, &mut self.edit.search.apify.enabled, "Apify");
            });
            Self::secret_row(ui, search::APIFY_SECRET, &mut self.apify_key, "apify_api_… token", &mut self.settings_msg);
            let a = &mut self.edit.search.apify;
            Self::setting_row(ui, "Actor", "TikTok user-search Actor (owner/name)", |ui| {
                ui.add(egui::TextEdit::singleline(&mut a.actor).desired_width(280.0));
            });
            Self::setting_row(ui, "Profiles per search", "1-50", |ui| {
                ui.add(egui::DragValue::new(&mut a.max_profiles).range(1..=50));
            });
            Self::setting_row(ui, "Max cost per run (USD)", "Hard cap sent with every run (maxTotalChargeUsd)", |ui| {
                ui.add(egui::DragValue::new(&mut a.max_run_usd).range(0.01..=1.0).speed(0.01).fixed_decimals(2));
            });
            Self::setting_row(ui, "Monthly cap (USD)", "Local cap, at most the free $5", |ui| {
                ui.add(
                    egui::DragValue::new(&mut a.monthly_usd_cap)
                        .range(0.0..=crate::config::APIFY_FREE_USD)
                        .speed(0.05)
                        .fixed_decimals(2),
                );
            });
            self.provider_status(ui, "apify", on);
        });

        ui.horizontal(|ui| {
            let busy = self.quota_rx.is_some();
            if ui
                .add_enabled(!busy, secondary("↻  Check free quota"))
                .on_hover_text("Asks each enabled provider for its plan and remaining free allowance (no search credits are used)")
                .clicked()
            {
                self.check_quotas(ctx);
            }
            if busy {
                ui.spinner();
            }
        });
    }

    fn start_update(
        &mut self,
        ctx: &egui::Context,
        job: impl Future<Output = anyhow::Result<String>> + Send + 'static,
    ) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        let tools = self.core.as_ref().map(|c| c.tools.clone());
        self.rt.spawn(async move {
            let r = job.await.map_err(|e| format!("{e:#}"));
            let versions = match tools {
                Some(t) => t.versions().await.ok(),
                None => None,
            };
            let _ = tx.send((r, versions));
            ctx.request_repaint();
        });
        self.update_rx = Some(rx);
        self.update_msg = None;
    }

    fn settings_updater(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.label(RichText::new("Updater").size(17.0).strong());
        let ready = self.update_rx.is_none() && self.running.is_none();
        ui.label(format!("TikTok Downloader: {}", env!("CARGO_PKG_VERSION")));
        ui.label(RichText::new("Gets the newest version of this app from GitHub. Your videos, history and settings are kept.").color(MUTED));
        ui.add_space(6.0);
        if ui.add_enabled(ready, primary("↻  Update app")).clicked() {
            self.start_update(ctx, tools::update_app());
        }
        ui.add_space(6.0);
        ui.separator();
        ui.label(format!("yt-dlp: {}", self.versions.0));
        self.old_yt_dlp_note(ui);
        ui.label(RichText::new("TikTok changes often. If downloads start failing, update yt-dlp. The previous version is restored automatically if the update fails.").color(MUTED));
        ui.add_space(6.0);
        if ui.add_enabled(ready, primary("↻  Update yt-dlp")).clicked()
            && let Some(core) = &self.core
        {
            let tools = core.tools.clone();
            self.start_update(ctx, async move { tools::update_yt_dlp(&tools).await });
        }
        if self.running.is_some() {
            ui.label(
                RichText::new("Updates are available when no downloads are running.").color(MUTED),
            );
        }
        self.update_status(ui);
    }

    fn update_status(&self, ui: &mut egui::Ui) {
        if self.update_rx.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Working…");
            });
        }
        if let Some((ok, m)) = &self.update_msg {
            ui.label(RichText::new(m).color(if *ok { GREEN } else { ACCENT }));
        }
    }

    fn save_settings(&mut self, core: &App, ctx: &egui::Context) {
        if let Err(e) = self.edit.validate() {
            self.settings_msg = Some((false, e.to_string()));
            return;
        }
        let paths = Paths::new(&core.paths.root, &self.edit);
        if let Err(e) = paths.create_all() {
            self.settings_msg = Some((false, format!("{e:#}")));
            return;
        }
        if let Err(e) = self.edit.save(&core.paths.config) {
            self.settings_msg = Some((false, format!("{e:#}")));
            return;
        }
        if let Some(c) = &mut self.core {
            c.cfg = Arc::new(self.edit.clone());
            c.paths = Arc::new(paths);
        }
        if matches!(self.docker, None | Some(Some(Err(_)))) {
            self.start_docker(ctx); // SearXNG may just have been turned on
        }
        self.settings_msg = Some((
            true,
            if self.running.is_some() {
                "Saved. Applies to the next download."
            } else {
                "Settings saved."
            }
            .into(),
        ));
    }

    // ---------------- About ----------------

    fn about(&mut self, ui: &mut egui::Ui) {
        page_header(ui, "ℹ", "About", "TikTok Downloader (Rust)");
        card().show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(t) = &self.logo {
                    ui.add(egui::Image::new(egui::load::SizedTexture::new(
                        t.id(),
                        vec2(64.0, 64.0),
                    )));
                }
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION")))
                            .strong()
                            .color(Color32::WHITE),
                    );
                    ui.label(format!("yt-dlp {}", self.versions.0));
                    ui.label(&self.versions.1);
                    ui.label(&self.versions.2);
                });
            });
        });
        ui.add_space(8.0);
        card().show(ui, |ui| {
            ui.label(RichText::new("How it works").strong());
            ui.label("Lists every accessible post on a profile with yt-dlp, skips photo/audio-only/live posts, downloads each video at the best available quality without re-encoding, checks it with FFprobe, and saves it as output\\<username>\\YYYYMMDD_videoID.mp4. Later runs only fetch new or missing videos.");
            ui.add_space(4.0);
            ui.label(RichText::new("Only download videos you own or have permission to download. Private accounts and access restrictions are never bypassed.").color(AMBER));
        });
        ui.add_space(8.0);
        if let Some(core) = &self.core {
            ui.horizontal_wrapped(|ui| {
                for (label, path) in [
                    ("📁 Output", core.paths.output.clone()),
                    ("📁 Logs", core.paths.logs.clone()),
                    ("📁 Program folder", core.paths.root.clone()),
                    ("📄 Licenses", core.paths.root.join("licenses")),
                ] {
                    if ui.add(secondary(label)).clicked() {
                        open_folder(&path);
                    }
                }
            });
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
    }

    #[test]
    fn parses_many_inputs() {
        let (ps, share) =
            parse_many("@alex, https://www.tiktok.com/@bob?lang=en\n@alex vt.tiktok.com/ZSx1/")
                .unwrap();
        assert_eq!(share, ["vt.tiktok.com/ZSx1/"]);
        let names: Vec<_> = ps.iter().map(|p| p.username.as_str()).collect();
        assert_eq!(names, ["alex", "bob"]);
        let (ps, _) = parse_many("https://www.tiktok.com/@cat/video/123?x=1").unwrap();
        assert_eq!(ps[0].username, "cat");
        assert!(ps[0].video_url.is_some());
        assert!(parse_many("   ").is_err());
        assert!(parse_many("@ok plaintext").is_err());
    }

    #[test]
    fn eta_format() {
        assert_eq!(fmt_eta(3725.0), "01:02:05");
    }
}
