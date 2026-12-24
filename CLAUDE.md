# TikTok Profile Video Downloader — Project Goal

**Target platform:** Windows 10/11 (64-bit)  
**Application:** Native Rust CLI / terminal user interface (TUI)  
**Download engine:** yt-dlp  
**Media utilities:** FFmpeg and FFprobe  
**Distribution:** Portable Windows executable and bundled runtime binaries  
**Status:** Implemented (v0.1). At the user's request the terminal UI was replaced by an egui desktop GUI (sidebar: Home, Search, Downloads, History, Settings, About); there are no CLI flags. End-to-end tested on a public profile with `--limit`; see section 16 for what is still unverified.

## 1. Project objective

Build a fast, reliable, portable TikTok video downloader in Rust that can discover and download all accessible video posts from a selected TikTok profile at the highest available video and audio quality, without unnecessary re-encoding.

The user should only need to paste a TikTok profile URL, enter an exact username, or search for a username/display name and select a matching account. The application automatically identifies the profile, enumerates its posts, filters out non-video content, skips previously downloaded videos, downloads remaining videos, and organizes the files into a separate output folder for each profile.

The application must work without requiring the user to install Python, run a local web server, or manually operate a browser for the normal direct-profile download workflow. Search may require a separately configured provider.

## 2. Core requirements

| Feature | Required behavior |
| --- | --- |
| Profile URL input | Accept a canonical TikTok profile URL, including links with query parameters. |
| Exact username input | Accept `@username` and resolve it to a canonical profile URL. |
| Profile search | Search by partial username or display name using a separate search provider. |
| Profile selection | Show matching accounts and allow keyboard-based selection. |
| Multiple profiles | Allow selection of multiple accounts and add them to a batch queue. |
| Full profile download | Enumerate all accessible video posts, including older posts through pagination. |
| Video only | Exclude photo carousels, standalone images, audio-only posts and live streams. |
| Video quality | Select the best available playable video stream according to the quality policy. |
| Audio quality | Preserve the best compatible available audio; allow genuinely silent source videos. |
| Output organization | Save files in `output/<username>/` automatically. |
| File naming | Use `YYYYMMDD_videoID.ext`; fall back to `unknown-date_videoID.ext` when necessary. |
| Duplicate prevention | Maintain a persistent per-profile download archive and verify existing files. |
| Incremental downloads | On later runs, download new or missing videos only. |
| Resume | Preserve partial files and resume when supported by the source. |
| Concurrency | Support three concurrent video jobs by default, configurable down to one. |
| Retries | Retry transient failures with bounded backoff; continue processing other videos. |
| Progress | Show individual and aggregate progress, speed, ETA, counts and current profile. |
| Verification | Use FFprobe to verify that finished files contain a playable video stream. |
| Cancellation | Ctrl+C stops active jobs safely and preserves completed files and resumable partials. |
| History | Maintain recent searches, selected profiles, download sessions and failed jobs. |
| Updates | Provide an explicit yt-dlp update option. |
| Portability | Resolve tools and default data directories relative to the executable, not the working directory. |

## 3. Scope and boundaries

### Included

- Native Windows terminal application with a keyboard-driven menu.
- Public or otherwise legitimately accessible TikTok profiles and video posts that the user owns or has permission to download.
- Search, selection, profile enumeration, downloading, verification and local storage.
- Best available source quality, with lossless stream merging where required.
- Local history, logs, configuration and resumable queues.

### Excluded from V1

- Desktop GUI, mobile application, web dashboard or local web server.
- Photo slideshow downloads, audio extraction and live-stream recording.
- Video editing, transcoding, upscaling, watermark removal or quality enhancement.
- Bypassing private account restrictions, authentication controls, CAPTCHAs, DRM or download/access restrictions.
- Guaranteeing original uncompressed uploads, unavailable posts, unlimited search results or every historical video.

A future GUI may use `egui`, but the core logic should remain independent of any interface.

## 4. User experience

### 4.1 Main menu

```text
=============================================
       TIKTOK PROFILE DOWNLOADER v1.0
              Rust + yt-dlp
=============================================
[1] Search TikTok username / display name
[2] Enter profile URL or exact @username
[3] Download history / resume failed jobs
[4] Update yt-dlp
[5] Settings
[0] Exit

Select an option:
```

Also support direct CLI invocation:

```powershell
.\tiktok-downloader.exe "https://www.tiktok.com/@example_user"
.\tiktok-downloader.exe "@example_user"
.\tiktok-downloader.exe --search "alex"
```

No additional required arguments should be necessary for direct profile downloads. Optional flags may override settings for a single run, for example `--output`, `--jobs`, `--retry-failed`, and `--dry-run`.

### 4.2 Search and selection

The following terminal display is illustrative; accounts and statistics are fictional.

```text
Search username or display name: alex

Select profile(s):
 > [ ] Alex          @alex           125.4K followers
   [ ] Alex Official @alex.official   84.2K followers
   [ ] Alex Daily    @alexdaily       32.1K followers
   [ ] Alex Studio   @alexstudio      18.5K followers
   [ ] Alex Malaysia @alexmy           9.8K followers

Up/Down: Navigate | Space: Toggle selection
Enter: Confirm | Esc: Back
```

- Show display name, exact username, profile URL, and follower/post counts or verified status when available.
- Never invent unavailable profile statistics. Display `Unknown` or omit missing values.
- Rank exact username matches first; otherwise preserve provider relevance where appropriate.
- Deduplicate results by canonical username or stable provider account ID.
- With no boxes checked, Enter selects the highlighted profile; otherwise it confirms all checked profiles.
- Confirm the selected username(s), output path(s), and video-only mode before starting a search-driven batch.
- Show empty-result, timeout and rate-limit messages with an option to retry or enter the exact username/profile URL.
- Save recent search terms and selected profiles locally.
- Search is separate from yt-dlp and must never be simulated with fabricated results.

### 4.3 Download progress

```text
[INFO] Profile: @example_user
[INFO] Output: ./output/example_user/
[INFO] Quality: Highest available | Content: Video only
[INFO] Enumerating accessible profile posts...
[OK]   Found 150 video posts
[SKIP] 12 photo posts
[SKIP] 20 previously downloaded videos

Profile 1/2 | Completed 84/130 new videos (64.6%)
[###################-----------] 64.6%
Active downloads: 3 | Speed: 12.5 MiB/s
Failed: 0 | ETA: 00:03:10

Job 1: videoID ... 78%
Job 2: videoID ... 45%
Job 3: videoID ... 12%

Ctrl+C: Cancel safely
```

Counts and speed above are examples. While scanning, the total may be unknown. Do not display a fabricated total or ETA. If enumeration stops prematurely, mark the run as incomplete.

### 4.4 Completion summary

```text
Download session finished
Profile: @example_user
Discovered:          162 posts
Video posts:         150
Non-video skipped:    12
Already downloaded:   20
Newly verified:      128
Failed:                2
Storage added:       2.4 GiB
Output: output/example_user/

Failed items can be retried from Download History.
```

Report counts based on actual results and distinguish failed, skipped, cancelled and verified items. Return a nonzero exit status for a failed or incomplete direct CLI run; cancellation should have its own exit status.

## 5. Architecture

```mermaid
flowchart TD
    A[CLI / TUI] --> B{Input type}
    B -->|URL or exact username| C[Profile resolver]
    B -->|Search| D[Search provider]
    D --> E[Results and profile selection]
    E --> C
    C --> F[Profile enumeration via yt-dlp]
    F --> G[Post classifier and deduplication]
    G --> H[Archive and history reconciliation]
    H --> I[Download queue]
    I --> J[Quality selection and yt-dlp workers]
    J --> K[FFmpeg stream merge if needed]
    K --> L[FFprobe verification]
    L -->|Valid| M[Commit output and archive]
    L -->|Failed| N[Retry or failure record]
    N --> I
    M --> O[Summary and history]
```

Rust coordinates the application; yt-dlp handles TikTok-specific video extraction and downloads. The search provider, download runner, storage and terminal interface should be independently replaceable and testable.

## 6. Technology stack

| Component | Technology / crate | Responsibility |
| --- | --- | --- |
| Language | Rust, edition 2024 | Core application |
| CLI arguments | `clap` | Arguments, flags and subcommands |
| Simple prompts | `inquire` | MVP menu and profile selection |
| Rich TUI | `ratatui` + `crossterm` | Advanced keyboard-driven terminal UI |
| Progress | `indicatif` | CLI progress indicators |
| Async runtime | `tokio` | Workers, cancellation, process IO and concurrency |
| Processes | `std::process::Command` or `tokio::process::Command` | Launch bundled executables safely |
| HTTP client | `reqwest` | Authorized search provider requests |
| URL parsing | `url` | Parse and validate TikTok profile URLs |
| Serialization | `serde`, `serde_json` | Metadata and machine-readable process output |
| Configuration | `toml` | Local configuration file |
| Persistence | `rusqlite` | Search history, download states and failed jobs |
| Error handling | `anyhow`, `thiserror` | Contextual application errors |
| Logging | `tracing`, `tracing-subscriber` | Structured logs |
| Video extraction/download | `yt-dlp.exe` | Profile enumeration, stream extraction and downloading |
| Media merging | `ffmpeg.exe` | Lossless compatible stream merging |
| Verification | `ffprobe.exe` | Media stream and file inspection |

Use stable compatible dependency versions at implementation time and commit `Cargo.lock`. Start with a simple `inquire` interface before implementing the richer Ratatui interface. Avoid competing terminal rendering systems in the same active screen.

## 7. Profile input and search

### 7.1 Direct profile input

1. Parse and validate the URL using the `url` crate rather than string concatenation alone.
2. Accept supported TikTok hosts and the `/@username` profile path; strip query parameters and fragments.
3. Accept exact usernames in `@username` form. Plain text in search mode is a search query.
4. Reject unsupported domains, non-profile paths, empty usernames and unsafe path characters.
5. Normalize usernames and create a canonical URL: `https://www.tiktok.com/@<username>`.
6. Safely map usernames to Windows directory names, including reserved device names, trailing dots and path collisions. Never allow directory traversal.
7. Report unsupported short links clearly, or resolve them only through a bounded, validated redirect workflow if implemented.

### 7.2 Search provider design

**Important:** yt-dlp is the download engine, not a general TikTok username search engine. Do not assume a `tiktoksearch:` extractor exists. TikTok's public developer interfaces do not provide a general unrestricted public-account search API for this use case.

Implement a replaceable search provider abstraction with an interface similar to:

```rust
pub struct SearchPage {
    pub profiles: Vec<ProfileSummary>,
    pub next_cursor: Option<String>,
}

pub struct ProfileSummary {
    pub username: String,
    pub display_name: Option<String>,
    pub profile_url: String,
    pub account_id: Option<String>,
    pub follower_count: Option<u64>,
    pub video_count: Option<u64>,
    pub verified: Option<bool>,
}

pub trait ProfileSearchProvider: Send + Sync {
    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
    ) -> Result<SearchPage, SearchError>;
}
```

This is an illustrative interface, not a complete Rust module. Use generics or an object-safe async trait design if runtime provider selection is needed.

Potential backends include an authorized third-party profile-search API or a permitted web-search API that indexes public TikTok profile pages. The latter may have incomplete or stale results and must not be marketed as comprehensive native TikTok search. Evaluate provider terms, coverage, cost and credentials before choosing a backend.

Search implementation requirements:

- Support partial username and display name queries when the provider supports them.
- Handle pagination, cancellation, timeouts and bounded retries.
- Limit requests to provider quotas; cache recent searches where permitted.
- Validate returned URLs and usernames before use.
- Store API credentials in environment variables or the OS credential store, never in logs or committed configuration.
- Offer exact username and URL fallback even when search is disabled or unavailable.
- Mock the provider for tests; label mock data explicitly.

Implemented as a free-only chain (Free-only mode is permanently on): SearXNG (primary, self-hosted), then Tavily's free plan, then Apify's Free plan with a TikTok user-search Actor. Tavily and Apify are used only after a live check confirms a free plan with no pay-as-you-go/billing, are capped below their free allowance by local monthly counters, and no web provider runs on debounced as-you-type searches (only the cache and an exact-username check through TikTok's public oEmbed endpoint). Results are cached for 24 hours in SQLite. None of the three has been tested against a live account yet.

## 8. Profile enumeration and video-only filtering

Use yt-dlp to enumerate a profile as a playlist-like collection, collecting post IDs, URLs and available metadata. Enable full pagination and avoid hard-coded first-page limits.

Illustrative discovery command:

```powershell
.\bin\yt-dlp.exe --ignore-config --flat-playlist --dump-single-json --skip-download --yes-playlist -- "https://www.tiktok.com/@example_user"
```

Validate this approach against the bundled yt-dlp version. Flat entries may omit post type, dates and format metadata; they are candidates, not verified video posts. Do not assume that profile enumeration is always complete. For very large profiles, support incremental enumeration/streaming when feasible, with persistence to avoid losing discovered items.

For each unique candidate:

1. Resolve its canonical public post URL and stable video/post ID.
2. Extract available post metadata and formats as needed.
3. Reject explicit photo/carousel/image, audio-only or live content.
4. Require a valid video format. A URL containing `/video/` alone is not sufficient proof of the original post type.
5. If the extractor exposes a video rendering of a photo slideshow but cannot establish original post type, classify conservatively as unknown and skip or flag it for review rather than silently including it.
6. Reconcile against the archive and local files.
7. Add eligible missing videos to the download queue.

Strict photo-post exclusion depends on reliable source metadata. Where post type cannot be distinguished, report the limitation. Do not quietly count unknown posts as ordinary videos.

Deduplicate pinned/repeated entries by stable post ID. Preserve the source profile association, and do not follow unrelated recommendations or expand into other accounts. If a cursor repeats, extraction errors occur or enumeration is truncated, mark discovery incomplete and make retry possible.

## 9. Quality and download policy

### 9.1 Quality selection

Select the highest available source quality exposed by the extractor, prioritizing:

1. Resolution.
2. Frame rate.
3. Bitrate among otherwise comparable formats.
4. Compatible codec/container and available audio.

Use yt-dlp's format selection and sorting rather than estimating quality from file size alone.

Proposed starting options:

```text
--format bv*+ba/b/bv
--format-sort-force
--format-sort res,fps,br
--merge-output-format mp4/mkv
```

Test the selector against actual TikTok formats and the selected yt-dlp version. Prefer an audio-bearing result when audio exists and retain a video-only fallback for genuinely silent sources. The format selector alone does not enforce original post type.

- Do not upscale, artificially increase FPS, recompress or transcode by default.
- Merge separate audio/video streams with FFmpeg without re-encoding where compatible.
- Prefer MP4 when streams are compatible, with MKV or the original compatible container as fallback. Never rename a non-MP4 container to `.mp4` without actual remuxing.
- Do not request watermark removal or modify downloaded content unnecessarily.
- Record actual container, resolution, FPS, bitrate when known, codec and size in the database.

TikTok may provide only compressed or lower-resolution versions of the upload. `Highest available` is not a guarantee of 4K or the creator's original file.

### 9.2 Download command baseline

Illustrative per-video worker command (PowerShell):

```powershell
.\bin\yt-dlp.exe `
  --ignore-config `
  --no-playlist `
  --continue `
  --no-overwrites `
  --newline `
  --progress `
  --windows-filenames `
  --retries 5 `
  --fragment-retries 5 `
  --extractor-retries 3 `
  --abort-on-unavailable-fragments `
  --format 'bv*+ba/b/bv' `
  --format-sort-force `
  --format-sort 'res,fps,br' `
  --merge-output-format 'mp4/mkv' `
  --no-write-thumbnail `
  --no-write-info-json `
  --no-write-description `
  --no-write-subs `
  --ffmpeg-location '.\bin' `
  --paths '.\output\example_user' `
  --output '%(upload_date|unknown-date)s_%(id)s.%(ext)s' `
  -- 'https://www.tiktok.com/@example_user/video/1234567890123456789'
```

In production, use an absolute, validated staging path and per-job output handling. Pass every argument directly via Rust's process APIs; do not build shell command strings from untrusted input. Use machine-readable yt-dlp progress templates and a final filepath marker, and keep stderr diagnostics separately.

For a simpler single-process profile download MVP, yt-dlp can use `--yes-playlist`, `--no-abort-on-error`, and `--download-archive <path>`. The final concurrent architecture should manage verified archive commits centrally rather than allowing multiple workers to write to the same archive file.

## 10. Queue, concurrency and cancellation

- Support multiple selected profiles in a persistent batch queue.
- Process profiles in selection order by default; use up to three concurrent video workers across the application, not three per profile.
- Use a `tokio` semaphore for the global job limit and a shared rate limiter for extraction/download starts.
- Start conservatively and reduce concurrency when the provider or TikTok returns rate-limit errors.
- Use bounded retries and exponential backoff with jitter; honor `Retry-After` when available. Do not attempt to evade platform restrictions.
- Re-extract stale media URLs before retrying when appropriate.
- Classify private, removed, unavailable or unsupported posts as terminal/skipped unless conditions legitimately change; avoid endless retries.
- On Ctrl+C, stop accepting work, persist queue state, allow a short graceful stop and terminate tracked child process trees if needed. On Windows, consider Job Objects to include FFmpeg child processes.
- Preserve `.part` files and valid completed media. Restart safely and resume where supported.
- Avoid multiple application instances modifying the same profile concurrently, using per-profile locking or equivalent coordination.

Example state transitions:

```text
Discovered -> Classified -> Queued -> Downloading -> Verifying -> Completed
                  |             |          |             |
                  v             v          v             v
                Skipped     Cancelled   RetryWait      Failed
                                            |
                                            +------> Queued
```

## 11. Output and storage

### 11.1 Portable release layout

```text
TikTokDownloader/
├── tiktok-downloader.exe
├── config.toml
├── bin/
│   ├── yt-dlp.exe
│   ├── ffmpeg.exe
│   └── ffprobe.exe
├── output/
│   ├── example_user/
│   │   ├── 20261218_7581234567890123456.mp4
│   │   └── 20261215_7581234567890123457.mp4
│   └── another_user/
│       └── 20261210_7581234567890123458.mkv
├── archive/
│   ├── example_user.txt
│   └── another_user.txt
├── data/
│   └── downloader.db
├── logs/
│   └── example_user.log
├── staging/
│   └── example_user/
│       └── <videoID>/
└── licenses/
```

Default folders are resolved relative to `std::env::current_exe()`. A custom output root can be configured, but the username subfolder is always created automatically. If a release directory is not writable, show a clear error and allow selection of a writable location. Media-only output folders are kept separate from archives, logs and temporary files.

Use stable video IDs in filenames to avoid collisions. Sanitize names for Windows and keep paths within the chosen output root. Never overwrite unrelated existing media.

### 11.2 Archive and duplicate management

Use a persistent SQLite record keyed by stable post ID plus source profile identity. Keep per-profile text archives as an auditable export (or yt-dlp-compatible archive where applicable).

- Treat a video as completed only after successful download, verification and final file placement.
- If an archive entry exists but the file is missing or invalid, mark it missing and requeue it.
- If a valid matching file already exists, reconcile the database rather than downloading again.
- Serialize archive writes and use atomic file replacement or database transactions.
- If the application crashes between file placement and database commit, reconcile files at startup.
- Account for username changes without silently merging unrelated accounts. Use a stable account ID when available; otherwise require explicit reconciliation.
- No automatic deletion of existing videos if posts disappear from TikTok.

### 11.3 Suggested database tables

| Table | Important fields |
| --- | --- |
| `profiles` | id, provider_account_id, username, display_name, canonical_url, output_dir, last_seen_at |
| `search_history` | id, query, provider, searched_at |
| `sessions` | id, started_at, finished_at, status, discovery_complete, counters |
| `session_profiles` | session_id, profile_id, status, discovery_complete |
| `videos` | id, profile_id, post_id, post_url, post_type, upload_date, status, filepath, width, height, fps, bitrate, codec, bytes, verified_at |
| `jobs` | id, session_id, video_id, state, attempts, last_error, updated_at, next_retry_at |

Apply unique constraints for profile/post identity, schema migrations and transactional state changes. Avoid storing unnecessary personal information or credentials.

## 12. Verification and error handling

Use FFprobe with JSON output:

```powershell
.\bin\ffprobe.exe -v error -show_streams -show_format -of json 'output\example_user\video.mp4'
```

A successful verification requires:

- Process success and parseable metadata.
- Existing, nonempty file with a real video stream (not just attached cover art).
- Valid positive video dimensions and a reasonable duration when available.
- Audio stream when the source was known to contain audio.
- Container/extension consistency where detectable.

FFprobe metadata validation is a lightweight check, not proof that every frame decodes. An optional deeper verification can decode streams with FFmpeg without producing a new output file. If validation fails, do not mark the video completed; preserve or quarantine the failed file and provide a retry path.

Handle invalid URLs, missing tools, unsupported posts, unavailable search providers, HTTP failures, extraction errors, rate limits, expired media URLs, disk-full conditions, permissions, corrupt files and interrupted processes. Continue other independent jobs where safe. Record diagnostic reasons without exposing tokens, cookies or sensitive signed media URLs.

## 13. Configuration

Example `config.toml` (proposed defaults):

```toml
[app]
output_dir = "output"
archive_dir = "archive"
data_dir = "data"
logs_dir = "logs"
staging_dir = "staging"

[tools]
yt_dlp = "bin/yt-dlp.exe"
ffmpeg = "bin/ffmpeg.exe"
ffprobe = "bin/ffprobe.exe"

[download]
max_concurrent_downloads = 3
retries = 5
fragment_retries = 5
extractor_retries = 3
min_start_interval_ms = 1000
max_start_interval_ms = 3000
resume = true
skip_existing = true
verify_files = true
video_only = true
skip_unknown_post_types = true
quality = "best_available"
format_selector = "bv*+ba/b/bv"
format_sort = "res,fps,br"
merge_output_format = "mp4/mkv"
filename_template = "%(upload_date|unknown-date)s_%(id)s.%(ext)s"

[search]
provider = "disabled"
page_size = 20
timeout_seconds = 15
max_retries = 3
recent_search_limit = 25

[logging]
level = "info"
```

The example leaves search disabled until a real authorized provider is configured. Validate configuration values and resolve relative paths against the executable directory. The settings screen should let users change output location, concurrency, retry limits and provider settings; credentials should remain outside plain-text configuration.

## 14. Dependency management and updates

- On startup, locate bundled `yt-dlp.exe`, `ffmpeg.exe` and `ffprobe.exe`. Optionally allow an explicitly configured PATH fallback.
- Check each binary's version and report missing or incompatible tools.
- Show installed yt-dlp version and offer an explicit update action when no downloads are active.
- Use the official release channel and verify checksums/signatures where provided. Stage updates, preserve the previous working binary and support rollback.
- Respect redistribution obligations for selected yt-dlp and FFmpeg builds and include required license notices and corresponding source information where applicable.
- Do not download or execute arbitrary binaries from provider results.

Development installation example:

```powershell
winget install yt-dlp.yt-dlp
winget install Gyan.FFmpeg
```

Install Rust using rustup. For the portable release, bundle appropriate Windows binaries under `bin/`; end users should not need Python or Rust installed.

## 15. Proposed source project structure

```text
tiktok-downloader/
├── Cargo.toml
├── Cargo.lock
├── goal.md
├── README.md
├── config.toml
├── src/
│   ├── main.rs
│   ├── app.rs
│   ├── config.rs
│   ├── error.rs
│   ├── search/
│   │   ├── mod.rs
│   │   ├── provider.rs
│   │   ├── tiktok.rs
│   │   └── models.rs
│   ├── profile/
│   │   ├── mod.rs
│   │   ├── resolver.rs
│   │   ├── metadata.rs
│   │   └── classifier.rs
│   ├── downloader/
│   │   ├── mod.rs
│   │   ├── ytdlp.rs
│   │   ├── ffmpeg.rs
│   │   ├── quality.rs
│   │   ├── queue.rs
│   │   ├── progress.rs
│   │   └── verifier.rs
│   ├── storage/
│   │   ├── mod.rs
│   │   ├── archive.rs
│   │   ├── database.rs
│   │   └── history.rs
│   ├── tools/
│   │   ├── mod.rs
│   │   └── updater.rs
│   └── ui/
│       ├── mod.rs
│       ├── menu.rs
│       ├── search.rs
│       ├── selection.rs
│       └── progress.rs
├── tests/
│   ├── fixtures/
│   ├── profile_resolution.rs
│   ├── search_provider.rs
│   ├── queue.rs
│   └── archive.rs
├── bin/
├── output/
├── archive/
├── data/
├── logs/
├── staging/
└── licenses/
```

Exclude downloaded media, logs, staging files, local database files, secrets and large runtime binaries from the source repository as appropriate. Keep reproducible packaging instructions.

## 16. Development roadmap

### Phase 1 — Functional CLI MVP

- [x] Initialize the Rust project and CLI argument parsing.
- [x] Resolve TikTok profile URL and exact username input.
- [x] Create portable paths and detect bundled dependencies.
- [x] Download an accessible profile using yt-dlp with the best-quality policy.
- [x] Implement resume, duplicate archive and video-only eligibility checks.
- [ ] Test enumeration with older posts and mixed video/photo profiles. (Mixed video/photo verified on the first 12 posts; a full multi-page run is still untested.)
- [x] Verify media with FFprobe and report results.

### Phase 2 — Search and selection

- [x] Evaluate and select an authorized live search provider. (Free-only chain: SearXNG, Tavily free, Apify Free; Brave removed. Tested with mock HTTP only, not live accounts.)
- [x] Implement provider abstraction, response models and pagination.
- [x] Implement partial username/display-name search and exact username fallback.
- [x] Add keyboard-driven result navigation and multiple-profile selection.
- [x] Implement recent searches and unavailable-provider handling.

### Phase 3 — Reliable batch downloading

- [x] Separate enumeration from per-video download jobs.
- [x] Implement SQLite history, persistent queues and archive reconciliation.
- [x] Add bounded concurrent workers, rate limiting and retry backoff.
- [x] Implement cancellation, resume and retry-failed behavior.
- [x] Add staging, verification and safe final file commits.
- [x] Add aggregate progress and session summaries.

### Phase 4 — Rich terminal UI and release

- [x] Replace the terminal UI with an egui desktop GUI (user decision; Ratatui not used).
- [x] Add settings, history, logs and dependency update/rollback.
- [x] Test Windows paths, process cleanup and portable execution. (Run from another folder with PATH tools disabled; real Ctrl+C left no orphan processes.)
- [x] Package release executable and approved dependency binaries with licenses.
- [x] Write user README, troubleshooting and build instructions.

Build command:

```powershell
cargo build --release
```

Copy the release executable into the portable package root alongside `bin/` and `config.toml` before testing its executable-relative paths.

## 17. Acceptance criteria and tests

| Test | Expected result |
| --- | --- |
| Valid profile URL with query string | Correct canonical profile and username folder. |
| Exact `@username` | Works without a search provider. |
| Invalid domain or traversal-like input | Rejected safely before process launch or folder creation. |
| Video URL | Adds the video's creator to the queue. |
| Windows reserved or colliding folder name | Safely mapped or rejected without overwriting another profile. |
| Partial username/display-name search | Real results from configured provider, selectable by keyboard. |
| Search provider offline / empty | Clear status and direct-input fallback; no fake accounts. |
| Multi-select accounts | Profiles enter queue and save to separate folders. |
| Profile with multiple pages | Older accessible videos are discovered; truncation is reported. |
| Mixed video/photo/live posts | Only confidently identified eligible videos are downloaded. |
| Multiple available quality formats | Chosen stream follows configured quality policy without re-encoding. |
| Silent video and audio-bearing video | Appropriate streams retained for each. |
| Existing valid archived file | Skipped on rerun. |
| Missing file with existing archive entry | Requeued and downloaded. |
| Interrupted download | Partial file retained and resumed where supported. |
| Transient network/rate-limit error | Bounded retry/backoff; other jobs continue safely. |
| Failed FFprobe verification | Not committed as complete; retry/failure recorded. |
| Ctrl+C during download | Queue persisted and child processes cleaned up. |
| Disk full or unwritable output | Clear error; no false completion. |
| Portable executable run from another directory | Finds bundled tools and intended output root. |
| Missing binary or failed update | Clear error and safe recovery/rollback. |
| Incomplete profile enumeration | Summary explicitly indicates incomplete discovery. |

Use unit tests for URL validation, classification, filenames and queue transitions; mock provider and process adapters for integration tests; use small, authorized real-world fixtures for end-to-end tests. Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test` before releasing.

## 18. Known limitations and unresolved decisions

- **Search provider:** Free-only providers (SearXNG, Tavily free plan, Apify Free plan). Public SearXNG instances usually disable JSON output, so users need their own instance; Tavily/Apify need a free account key. Web-index results (SearXNG/Tavily) carry no follower counts. Exact usernames and profile URLs remain supported independently.
- **TikTok extraction:** Website/API changes, availability, permissions, regional behavior and rate limits can prevent or truncate profile enumeration. Do not promise every historical post.
- **Post classification:** yt-dlp metadata may not always distinguish original photo posts from video posts. Strict mode should skip unknown types rather than violate video-only requirements.
- **Quality:** Only source formats actually available to the extractor can be downloaded. Original upload quality is not guaranteed.
- **Resume and validation:** Resume depends on server support and stable media resources; FFprobe metadata checks do not guarantee full decode integrity.
- **Implementation choices:** SQLite, a staging directory, a three-worker default, conservative unknown-post handling and staged CLI-to-TUI development are proposed design decisions. They can be changed during implementation.
- **Verification status:** This file is a project specification, not working code. The commands, extractor behavior, provider support and portable packaging must be validated during development against the selected tool versions.

## 19. Reference resources

- Rust: https://www.rust-lang.org/
- Rust installation: https://rustup.rs/
- yt-dlp repository and documentation: https://github.com/yt-dlp/yt-dlp
- yt-dlp releases: https://github.com/yt-dlp/yt-dlp/releases
- FFmpeg: https://ffmpeg.org/
- FFprobe documentation: https://ffmpeg.org/ffprobe.html
- Ratatui: https://ratatui.rs/
- Rust crates: https://crates.io/
- TikTok developer documentation: https://developers.tiktok.com/

## 20. Definition of done

The application is complete when a Windows user can launch the portable executable, search for and select one or more real TikTok profiles (or directly enter an exact username/profile URL), and download all discoverable, eligible and permitted video posts at the best available quality into automatically named profile folders. Subsequent runs must skip valid existing videos, recover missing or interrupted downloads, and accurately report failures and incomplete discovery. The downloader must preserve source quality, avoid downloading photo/audio-only content, and require no Python installation or local web server.
