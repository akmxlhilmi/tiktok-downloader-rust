# TikTok Profile Downloader

Portable Windows desktop app (egui) that downloads every accessible **video** post of a TikTok
profile at the best available quality (no re-encoding), into `output\<username>\YYYYMMDD_videoID.ext`.
The project specification lives in `CLAUDE.md`.

## Use

Double-click `tiktok-downloader.exe`.

- **Downloads**: paste a profile URL or `@username` (several at once, separated by spaces), tick the
  profiles, press **Start**. Progress shows per profile (videos done/total, speed, ETA from the real
  completion rate). **Stop All** cancels safely; closing the window does the same. Partial `.part`
  files stay in `staging\` and resume next time. The queue is saved in `data\queue.json`.
- **Search**: find accounts by name (needs a search provider, below), tick them, add to the queue.
- **History**: past sessions; **Resume / retry** re-runs failed, cancelled and interrupted videos.
- **Settings**: concurrency, videos-only, skip existing, retries, output folder, free search
  providers (with usage and remaining free quota), and updates for the app
  itself and yt-dlp.

**Accounts that need a login** (for example with TikTok's audience controls): click **Log in to
TikTok** in Settings → Download. You log in on TikTok's own page in a separate window; the app keeps
only the resulting session cookies, in Windows Credential Manager, and gives yt-dlp a temporary copy
per process. The hidden window that looks up an account uses the login too. **Log out** removes them from this PC. Needs Microsoft's WebView2 (part of Windows 11).

## What it does

1. Lists the profile with yt-dlp (all pages) and stores every post in `data\downloader.db`.
2. Skips photo posts (recognized from photo-mode metadata or "No video formats found"), live
   streams, posts for which TikTok's website gives no video file (reported as "Not available") and, in strict mode, posts whose type is unknown.
3. Reconciles with the database and existing files: valid files are skipped, missing ones are
   downloaded again. Posts skipped earlier as unavailable or non-video are checked again.
4. Downloads with a global pool of workers (`bv*+ba/b/bv`, sorted by `res,fps,br`), checks each
   file with ffprobe, then moves it into `output\`. Writes `archive\<user>.txt`.
5. Retries with backoff, uses fewer workers when rate-limited, and marks private or removed posts
   unavailable.

## Search

yt-dlp can't search TikTok, so name search uses **free providers only** (Free-only mode is
permanently on). Turn them on in Settings → Search. They're tried in this order:

1. **SearXNG**: free and unlimited. Point it at your own instance (for example
   `docker run -d --name searxng -p 8080:8080 searxng/searxng` (keep that name) with `json` added under `search.formats` in its
   `settings.yml`). Results come from web indexes, so follower counts show as `Unknown`.
   If the URL is on this PC (`localhost`), the app starts Docker Desktop and the `searxng`
   container through the Docker CLI when it opens, and when it closes it stops only what it started
   (Docker itself is left running if other containers are using it). Docker Desktop starts in the
   tray: the app turns off Docker's "Open Docker Dashboard when Docker Desktop starts" setting.
2. **Tavily** (free plan, 1,000 credits a month, no card): before every search the app reads
   Tavily's `/usage` and skips it unless the account is on the free Researcher plan with
   pay-as-you-go off and credits left. Codes 432/433 stop it for the month.
3. **Apify** (Free plan, $5 a month, no card; the plan pauses instead of billing): skipped unless
   `/users/me` shows the FREE tier with no billing. Each run is capped with `maxTotalChargeUsd`. It uses
   the `clockworks/tiktok-user-search-scraper` Actor, which provides follower/video counts and avatars.

Other safeguards:
- Local monthly counters cap each provider at or below its free allowance.
- Searches are cached for 24 hours in `data\downloader.db`.
- An exact username is checked with TikTok itself and listed first. While you type, only that check
  and the cache are used; press Search to look for similar names. Tavily and Apify run only when
  you press Search.
- Keys are stored in Windows Credential Manager (or the `TAVILY_API_KEY` / `APIFY_TOKEN` environment
  variables), never in `config.toml`.
- An exact `@username` or profile URL always works, even with every provider off.
- Share links from the TikTok app (`vt.tiktok.com/…`, `vm.tiktok.com/…`) are opened (tiktok.com
  redirects only, at most 5) and the profile they point to is added.
- A video link adds its creator. If yt-dlp can't list an account (for example one with embedding
  turned off), the app opens its profile page in a hidden browser window to find its channel id.
  Private accounts stay unavailable.

## Build and package

```powershell
cargo test; cargo clippy --all-targets -- -D warnings
.\package.ps1          # -> ..\TikTokDownloader (exe, config.toml, bin\ tools from PATH, licenses\); -Dest <folder> to change
.\release.ps1          # publishes the Cargo.toml version as a GitHub release (needs gh, signed in)
```

**Settings → Updater → Update app** installs the latest GitHub release: it checks the download's
SHA-256, keeps the previous exe as `tiktok-downloader.old.exe`, and takes effect when you reopen the
app. To ship a new version, raise `version` in `Cargo.toml`, commit, push, then run `release.ps1`.

Development tools: `winget install yt-dlp.yt-dlp Gyan.FFmpeg` plus Rust via rustup. The app icon (`assets\icon.ico`) is embedded at build time by `build.rs`, which needs `rc.exe` from the Windows SDK (installed with the MSVC build tools).
Check `licenses\THIRD-PARTY.txt` before you redistribute the bundled FFmpeg build.

## Troubleshooting

- **"missing required tool(s)"**: put `yt-dlp.exe`, `ffmpeg.exe` and `ffprobe.exe` in `bin\`, or set
  `allow_path_fallback = true` in `config.toml`.
- **Enumeration stops early or extraction errors**: TikTok changes often, so update yt-dlp (Settings →
  Updater).
- **"another instance is already downloading this profile"**: another running instance holds the
  lock for that profile. The lock is released when that instance exits.
- Logs: `logs\downloader.log` (whole app) and `logs\<username>.log` (per-profile history of sessions, failures and summaries).
- A startup warning that yt-dlp is old means it is more than 90 days old: update it.
