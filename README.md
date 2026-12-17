# TikTok Profile Downloader

Portable Windows CLI that downloads every accessible **video** post of a TikTok profile at the
best available quality (no re-encoding), into `output\<username>\YYYYMMDD_videoID.ext`.
The project specification lives in `CLAUDE.md`.

## Use

```powershell
.\tiktok-downloader.exe                                  # interactive menu
.\tiktok-downloader.exe "https://www.tiktok.com/@user"   # or "@user"; several allowed
.\tiktok-downloader.exe --search "alex"                  # needs a search provider (below)
.\tiktok-downloader.exe --retry-failed                   # resume failed / cancelled / interrupted
.\tiktok-downloader.exe "@user" --dry-run                # show what would download
.\tiktok-downloader.exe --update                         # update yt-dlp (backup + rollback)
```

Options: `--output DIR`, `--jobs N` (1-16, default 3), `--limit N` (testing aid; first N posts),
`-y` (skip confirmation after search).
Exit codes: `0` ok, `1` failures or incomplete discovery, `2` bad input or setup, `130` cancelled.
Ctrl+C stops safely: partial `.part` files stay in `staging\` and resume on the next run.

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

yt-dlp can't search, so search is **disabled** by default. To enable the Brave Search web-API
provider, set `[search] provider = "brave"` in `config.toml` and put the key in the
`BRAVE_SEARCH_API_KEY` environment variable. The results come from a web index: they may be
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
- **Enumeration stops early or extraction errors**: TikTok changes often, so update yt-dlp (menu
  option 4 or `--update`).
- **"another instance is already downloading this profile"**: another running instance holds the
  lock for that profile. The lock is released when that instance exits.
- Logs: `logs\downloader.log` (whole app) and `logs\<username>.log` (per-profile history of sessions, failures and summaries).
- A startup warning that yt-dlp is old means it is more than 90 days old: update it.
