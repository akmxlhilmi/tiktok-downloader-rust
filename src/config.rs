use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Config {
    pub app: AppSection,
    pub tools: ToolsSection,
    pub download: DownloadSection,
    pub search: SearchSection,
    pub logging: LoggingSection,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct AppSection {
    pub output_dir: String,
    pub archive_dir: String,
    pub data_dir: String,
    pub logs_dir: String,
    pub staging_dir: String,
}

impl Default for AppSection {
    fn default() -> Self {
        Self {
            output_dir: "output".into(),
            archive_dir: "archive".into(),
            data_dir: "data".into(),
            logs_dir: "logs".into(),
            staging_dir: "staging".into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ToolsSection {
    pub yt_dlp: String,
    pub ffmpeg: String,
    pub ffprobe: String,
    /// Fall back to tools found on PATH when the bundled ones are missing.
    pub allow_path_fallback: bool,
}

impl Default for ToolsSection {
    fn default() -> Self {
        Self {
            yt_dlp: "bin/yt-dlp.exe".into(),
            ffmpeg: "bin/ffmpeg.exe".into(),
            ffprobe: "bin/ffprobe.exe".into(),
            allow_path_fallback: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct DownloadSection {
    pub max_concurrent_downloads: usize,
    pub retries: u32,
    pub fragment_retries: u32,
    pub extractor_retries: u32,
    /// Application-level attempts per video after the first one.
    pub job_retries: u32,
    pub min_start_interval_ms: u64,
    pub max_start_interval_ms: u64,
    pub resume: bool,
    pub skip_existing: bool,
    pub verify_files: bool,
    pub video_only: bool,
    pub skip_unknown_post_types: bool,
    pub quality: String,
    pub format_selector: String,
    pub format_sort: String,
    pub merge_output_format: String,
    pub filename_template: String,
}

impl Default for DownloadSection {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: 3,
            retries: 5,
            fragment_retries: 5,
            extractor_retries: 3,
            job_retries: 3,
            min_start_interval_ms: 1000,
            max_start_interval_ms: 3000,
            resume: true,
            skip_existing: true,
            verify_files: true,
            video_only: true,
            skip_unknown_post_types: true,
            quality: "best_available".into(),
            format_selector: "bv*+ba/b/bv".into(),
            format_sort: "res,fps,br".into(),
            merge_output_format: "mp4/mkv".into(),
            filename_template: "%(upload_date|unknown-date)s_%(id)s.%(ext)s".into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct SearchSection {
    /// "disabled" or "brave" (Brave Search API, key in BRAVE_SEARCH_API_KEY).
    pub provider: String,
    pub page_size: u32,
    pub timeout_seconds: u64,
    pub max_retries: u32,
    pub recent_search_limit: u32,
}

impl Default for SearchSection {
    fn default() -> Self {
        Self {
            provider: "disabled".into(),
            page_size: 20,
            timeout_seconds: 15,
            max_retries: 3,
            recent_search_limit: 25,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct LoggingSection {
    pub level: String,
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: "info".into(),
        }
    }
}

impl Config {
    /// Loads `config.toml`, writing the defaults first if it does not exist.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if !path.exists() {
            let cfg = Config::default();
            cfg.save(path).with_context(|| {
                format!(
                    "cannot create {} — is the program folder writable?",
                    path.display()
                )
            })?;
            return Ok(cfg);
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let text = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        let d = &self.download;
        if !(1..=16).contains(&d.max_concurrent_downloads) {
            bail!("download.max_concurrent_downloads must be between 1 and 16");
        }
        if d.min_start_interval_ms > d.max_start_interval_ms {
            bail!("download.min_start_interval_ms must not exceed max_start_interval_ms");
        }
        if d.retries > 50
            || d.fragment_retries > 50
            || d.extractor_retries > 50
            || d.job_retries > 20
        {
            bail!("retry limits are too large (max 50, job_retries max 20)");
        }
        if d.format_selector.trim().is_empty() || d.format_sort.trim().is_empty() {
            bail!("download.format_selector and format_sort must not be empty");
        }
        let t = &d.filename_template;
        if !t.contains("%(id)s") || t.contains('/') || t.contains('\\') || t.contains("..") {
            bail!("download.filename_template must contain %(id)s and no path separators");
        }
        if !["disabled", "brave"].contains(&self.search.provider.as_str()) {
            bail!("search.provider must be \"disabled\" or \"brave\"");
        }
        if !(1..=20).contains(&self.search.page_size) {
            bail!("search.page_size must be between 1 and 20");
        }
        if self.search.timeout_seconds == 0 || self.search.max_retries > 10 {
            bail!("search.timeout_seconds must be > 0 and max_retries <= 10");
        }
        Ok(())
    }
}

/// Resolves a configured path against the executable directory unless it is absolute.
pub fn resolve(root: &Path, p: &str) -> PathBuf {
    let path = PathBuf::from(p);
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

#[derive(Clone, Debug)]
pub struct Paths {
    pub root: PathBuf,
    pub config: PathBuf,
    pub output: PathBuf,
    pub archive: PathBuf,
    pub data: PathBuf,
    pub logs: PathBuf,
    pub staging: PathBuf,
}

impl Paths {
    pub fn new(root: &Path, cfg: &Config) -> Self {
        Self {
            root: root.to_path_buf(),
            config: root.join("config.toml"),
            output: resolve(root, &cfg.app.output_dir),
            archive: resolve(root, &cfg.app.archive_dir),
            data: resolve(root, &cfg.app.data_dir),
            logs: resolve(root, &cfg.app.logs_dir),
            staging: resolve(root, &cfg.app.staging_dir),
        }
    }

    pub fn create_all(&self) -> Result<()> {
        for d in [
            &self.output,
            &self.archive,
            &self.data,
            &self.logs,
            &self.staging,
        ] {
            std::fs::create_dir_all(d)
                .with_context(|| format!("cannot create {} (not writable?)", d.display()))?;
        }
        Ok(())
    }
}

/// Directory of the running executable; all default paths are relative to it.
pub fn exe_dir() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("locating executable")?;
    Ok(exe
        .parent()
        .context("executable has no parent dir")?
        .to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_roundtrip() {
        let c = Config::default();
        c.validate().unwrap();
        let s = toml::to_string_pretty(&c).unwrap();
        let back: Config = toml::from_str(&s).unwrap();
        assert_eq!(back.download.max_concurrent_downloads, 3);
        assert_eq!(back.search.provider, "disabled");
    }

    #[test]
    fn rejects_bad_values() {
        let mut c = Config::default();
        c.download.max_concurrent_downloads = 0;
        assert!(c.validate().is_err());
        let mut c = Config::default();
        c.download.filename_template = "../%(id)s.%(ext)s".into();
        assert!(c.validate().is_err());
        let mut c = Config::default();
        c.search.provider = "fake".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn partial_file_uses_defaults() {
        let c: Config = toml::from_str("[download]\nmax_concurrent_downloads = 1\n").unwrap();
        assert_eq!(c.download.max_concurrent_downloads, 1);
        assert_eq!(c.download.retries, 5);
    }
}
