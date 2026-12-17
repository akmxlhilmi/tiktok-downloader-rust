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
- **Settings**: concurrency, videos-only, skip existing, retries, output folder, search provider and
  API key, yt-dlp update (with automatic rollback).
## What it does

1. Lists the profile with yt-dlp (all pages) and stores every post in `data\downloader.db`.
2. Skips photo posts (recognized from photo-mode metadata or "No video formats found"), live
   streams, audio-only posts and, in strict mode, posts whose type is unknown.
3. Reconciles with the database and existing files: valid files are skipped, missing ones are
   downloaded again.
4. Downloads with a global pool of workers (`bv*+ba/b/bv`, sorted by `res,fps,br`), checks each
   file with ffprobe, then moves it into `output\`. Writes `archive\<user>.txt`.
5. Retries with backoff, uses fewer workers when rate-limited, and marks private or removed posts
   unavailable.

## Search

yt-dlp can't search, so search is **off** by default. To use the Brave Search web API, pick it in
Settings → Search and save your key there. The key goes to Windows Credential Manager, never
`config.toml` (the `BRAVE_SEARCH_API_KEY` environment variable also works). The results come from a web index: they may be
incomplete, and follower counts show as `Unknown`. An exact `@username` or URL always works.

## Build and package

```powershell
cargo test; cargo clippy --all-targets -- -D warnings
.\package.ps1          # -> dist\TikTokDownloader (exe, config.toml, bin\ tools from PATH, licenses\)
```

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
