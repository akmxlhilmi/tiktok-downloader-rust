//! Replaceable profile-search providers. yt-dlp is NOT a search engine; search
//! needs a separately configured provider and never invents results.

use crate::config::SearchSection;
use crate::profile::profile_of_any_url;
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct SearchPage {
    pub profiles: Vec<ProfileSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProfileSummary {
    pub username: String,
    pub display_name: Option<String>,
    pub profile_url: String,
    pub account_id: Option<String>,
    pub follower_count: Option<u64>,
    pub video_count: Option<u64>,
    pub verified: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SearchError {
    Disabled,
    MissingCredentials(String),
    Timeout,
    RateLimited(Option<u64>),
    Http(String),
    Parse(String),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => write!(
                f,
                "search is turned off: choose a provider in Settings > Search"
            ),
            Self::MissingCredentials(v) => write!(
                f,
                "no search API key: enter it in Settings > Search (or set the {v} environment variable)"
            ),
            Self::Timeout => write!(f, "search timed out"),
            Self::RateLimited(Some(s)) => {
                write!(f, "search provider rate limit reached (retry after {s}s)")
            }
            Self::RateLimited(None) => write!(f, "search provider rate limit reached"),
            Self::Http(e) => write!(f, "search request failed: {e}"),
            Self::Parse(e) => write!(f, "unexpected search response: {e}"),
        }
    }
}

impl SearchError {
    fn retryable(&self) -> bool {
        matches!(self, Self::Timeout | Self::RateLimited(_) | Self::Http(_))
    }
}

pub type SearchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<SearchPage, SearchError>> + Send + 'a>>;

/// Object-safe so the provider can be chosen at runtime from config.
pub trait ProfileSearchProvider: Send + Sync {
    fn search<'a>(&'a self, query: &'a str, cursor: Option<&'a str>) -> SearchFuture<'a>;
}

#[cfg(test)]
pub struct DisabledProvider;

#[cfg(test)]
impl ProfileSearchProvider for DisabledProvider {
    fn search<'a>(&'a self, _: &'a str, _: Option<&'a str>) -> SearchFuture<'a> {
        Box::pin(async { Err(SearchError::Disabled) })
    }
}

pub const BRAVE_KEY_ENV: &str = "BRAVE_SEARCH_API_KEY";

/// Brave Search web API restricted to tiktok.com. Results come from a web index:
/// they can be incomplete or stale and carry no follower counts. Not native TikTok search.
pub struct BraveProvider {
    client: reqwest::Client,
    key: String,
    page_size: u32,
}

impl BraveProvider {
    pub fn new(key: String, page_size: u32, timeout: Duration) -> Self {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent("tiktok-downloader")
            .build()
            .expect("http client");
        Self {
            client,
            key,
            page_size,
        }
    }
}

/// "Alex Daily (@alexdaily) | TikTok" -> "Alex Daily"
fn display_name_from_title(title: &str) -> Option<String> {
    let name = title.split(" (@").next()?.trim();
    (title.contains(" (@") && !name.is_empty()).then(|| name.to_string())
}

pub fn parse_brave_response(v: &serde_json::Value, offset: u32) -> Result<SearchPage, SearchError> {
    let results = v
        .pointer("/web/results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    if v.get("web").is_none() && v.get("query").is_none() {
        return Err(SearchError::Parse(
            "missing 'web' and 'query' objects".into(),
        ));
    }
    let profiles = results
        .iter()
        .filter_map(|r| {
            let url = r.get("url")?.as_str()?;
            let p = profile_of_any_url(url)?;
            let is_profile_page = crate::profile::parse_input(url).is_ok();
            Some(ProfileSummary {
                display_name: if is_profile_page {
                    r.get("title")
                        .and_then(|t| t.as_str())
                        .and_then(display_name_from_title)
                } else {
                    None
                },
                profile_url: p.canonical_url,
                username: p.username,
                ..Default::default()
            })
        })
        .collect();
    let more = v
        .pointer("/query/more_results_available")
        .and_then(|m| m.as_bool())
        .unwrap_or(false);
    Ok(SearchPage {
        profiles,
        next_cursor: (more && offset < 9).then(|| (offset + 1).to_string()),
    })
}

impl ProfileSearchProvider for BraveProvider {
    fn search<'a>(&'a self, query: &'a str, cursor: Option<&'a str>) -> SearchFuture<'a> {
        Box::pin(async move {
            let offset: u32 = cursor.and_then(|c| c.parse().ok()).unwrap_or(0).min(9);
            let q = format!("site:tiktok.com {query}");
            let resp = self
                .client
                .get("https://api.search.brave.com/res/v1/web/search")
                .header("Accept", "application/json")
                .header("X-Subscription-Token", &self.key)
                .query(&[
                    ("q", q.as_str()),
                    ("count", &self.page_size.to_string()),
                    ("offset", &offset.to_string()),
                ])
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        SearchError::Timeout
                    } else {
                        SearchError::Http(e.without_url().to_string())
                    }
                })?;
            let status = resp.status();
            if status.as_u16() == 429 {
                let after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.trim().parse().ok());
                return Err(SearchError::RateLimited(after));
            }
            if status.as_u16() == 401 || status.as_u16() == 403 {
                return Err(SearchError::Http(format!(
                    "{status} â€” check {BRAVE_KEY_ENV}"
                )));
            }
            if !status.is_success() {
                return Err(SearchError::Http(status.to_string()));
            }
            let v: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| SearchError::Parse(e.without_url().to_string()))?;
            parse_brave_response(&v, offset)
        })
    }
}

const KEYRING_SERVICE: &str = "tiktok-downloader";

/// The search API key saved in Windows Credential Manager, if any.
pub fn stored_api_key() -> Option<String> {
    keyring::Entry::new(KEYRING_SERVICE, "brave-search-api-key")
        .ok()?
        .get_password()
        .ok()
        .filter(|k| !k.trim().is_empty())
}

/// Saves the key in Windows Credential Manager (never in config.toml); empty removes it.
pub fn store_api_key(key: &str) -> Result<(), String> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, "brave-search-api-key").map_err(|e| e.to_string())?;
    let r = if key.trim().is_empty() {
        entry.delete_credential()
    } else {
        entry.set_password(key.trim())
    };
    match r {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn provider_from_config(
    cfg: &SearchSection,
) -> Result<Box<dyn ProfileSearchProvider>, SearchError> {
    match cfg.provider.as_str() {
        "brave" => {
            let key = std::env::var(BRAVE_KEY_ENV)
                .ok()
                .filter(|k| !k.trim().is_empty())
                .or_else(stored_api_key)
                .ok_or_else(|| SearchError::MissingCredentials(BRAVE_KEY_ENV.into()))?;
            Ok(Box::new(BraveProvider::new(
                key,
                cfg.page_size,
                Duration::from_secs(cfg.timeout_seconds),
            )))
        }
        _ => Err(SearchError::Disabled),
    }
}

/// Runs one page with timeout and bounded retries, honoring Retry-After.
pub async fn search_with_retry(
    p: &dyn ProfileSearchProvider,
    query: &str,
    cursor: Option<&str>,
    cfg: &SearchSection,
) -> Result<SearchPage, SearchError> {
    let mut attempt = 0;
    loop {
        let r = match tokio::time::timeout(
            Duration::from_secs(cfg.timeout_seconds),
            p.search(query, cursor),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => Err(SearchError::Timeout),
        };
        match r {
            Ok(page) => return Ok(rank_and_dedupe(page, query, &mut HashSet::new())),
            Err(e) if e.retryable() && attempt < cfg.max_retries => {
                attempt += 1;
                let wait = match e {
                    SearchError::RateLimited(Some(s)) => s.min(60),
                    _ => 1u64 << attempt.min(5),
                };
                tokio::time::sleep(Duration::from_secs(wait)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Re-validates provider output, dedupes by username/account id (also against
/// `seen` from earlier pages) and ranks exact username matches first.
pub fn rank_and_dedupe(page: SearchPage, query: &str, seen: &mut HashSet<String>) -> SearchPage {
    let q = query.trim().trim_start_matches('@').to_ascii_lowercase();
    let mut out: Vec<ProfileSummary> = vec![];
    for mut p in page.profiles {
        let Some(valid) = profile_of_any_url(&p.profile_url) else {
            continue;
        };
        if valid.username != p.username.to_ascii_lowercase() {
            continue;
        }
        p.username = valid.username;
        p.profile_url = valid.canonical_url;
        let key_user = format!("u:{}", p.username);
        let key_id = p.account_id.as_ref().map(|i| format!("i:{i}"));
        if seen.contains(&key_user) || key_id.as_ref().is_some_and(|k| seen.contains(k)) {
            // Merge a display name learned from a later duplicate.
            if let Some(existing) = out.iter_mut().find(|e| e.username == p.username)
                && existing.display_name.is_none()
            {
                existing.display_name = p.display_name;
            }
            continue;
        }
        seen.insert(key_user);
        if let Some(k) = key_id {
            seen.insert(k);
        }
        out.push(p);
    }
    out.sort_by_key(|p| p.username != q); // stable: keeps provider relevance otherwise
    SearchPage {
        profiles: out,
        next_cursor: page.next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// MOCK provider for tests only â€” these are not real TikTok accounts.
    struct MockProvider {
        calls: AtomicU32,
        fail_first: u32,
    }

    impl ProfileSearchProvider for MockProvider {
        fn search<'a>(&'a self, _q: &'a str, cursor: Option<&'a str>) -> SearchFuture<'a> {
            Box::pin(async move {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n < self.fail_first {
                    return Err(SearchError::Http("mock 503".into()));
                }
                let mk = |u: &str| ProfileSummary {
                    username: u.into(),
                    profile_url: format!("https://www.tiktok.com/@{u}"),
                    ..Default::default()
                };
                Ok(match cursor {
                    None => SearchPage {
                        profiles: vec![
                            mk("mock_alexdaily"),
                            mk("mock_alex"),
                            mk("mock_alex"),
                            mk("bad/../x"),
                        ],
                        next_cursor: Some("1".into()),
                    },
                    Some(_) => SearchPage {
                        profiles: vec![mk("mock_alex2")],
                        next_cursor: None,
                    },
                })
            })
        }
    }

    fn cfg() -> SearchSection {
        SearchSection {
            max_retries: 2,
            timeout_seconds: 5,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn mock_search_ranks_dedupes_and_validates() {
        let p = MockProvider {
            calls: AtomicU32::new(0),
            fail_first: 0,
        };
        let page = search_with_retry(&p, "@mock_alex", None, &cfg())
            .await
            .unwrap();
        let names: Vec<_> = page.profiles.iter().map(|p| p.username.as_str()).collect();
        assert_eq!(names, ["mock_alex", "mock_alexdaily"]);
        assert_eq!(page.next_cursor.as_deref(), Some("1"));
    }

    #[tokio::test(start_paused = true)]
    async fn mock_search_retries_transient_errors() {
        let p = MockProvider {
            calls: AtomicU32::new(0),
            fail_first: 2,
        };
        assert!(search_with_retry(&p, "x", None, &cfg()).await.is_ok());
        let p = MockProvider {
            calls: AtomicU32::new(0),
            fail_first: 5,
        };
        assert!(matches!(
            search_with_retry(&p, "x", None, &cfg()).await,
            Err(SearchError::Http(_))
        ));
        assert_eq!(p.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn disabled_provider_never_returns_results() {
        assert_eq!(
            DisabledProvider.search("alex", None).await.unwrap_err(),
            SearchError::Disabled
        );
        assert!(provider_from_config(&SearchSection::default()).is_err());
    }

    #[test]
    fn parses_brave_json() {
        let v = serde_json::json!({
            "query": {"original": "site:tiktok.com alex", "more_results_available": true},
            "web": {"results": [
                {"title": "Alex Daily (@alexdaily) | TikTok", "url": "https://www.tiktok.com/@alexdaily?lang=en"},
                {"title": "some video", "url": "https://www.tiktok.com/@alex/video/123"},
                {"title": "Tag page", "url": "https://www.tiktok.com/tag/alex"},
                {"title": "Other", "url": "https://example.com/@alex"}
            ]}
        });
        let page = parse_brave_response(&v, 0).unwrap();
        assert_eq!(page.profiles.len(), 2);
        assert_eq!(page.profiles[0].display_name.as_deref(), Some("Alex Daily"));
        assert_eq!(page.profiles[1].username, "alex");
        assert_eq!(page.profiles[1].display_name, None);
        assert_eq!(page.next_cursor.as_deref(), Some("1"));
        assert!(parse_brave_response(&serde_json::json!({"x":1}), 0).is_err());
    }
}
