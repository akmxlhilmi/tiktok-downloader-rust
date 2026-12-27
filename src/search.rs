//! Free-only profile search. yt-dlp is NOT a search engine, so name search goes
//! through a chain of free providers (SearXNG -> Tavily free -> Apify free).
//! Paid tiers are never used: Tavily and Apify are checked against the provider's
//! own account data before every request and skipped when a zero-spend plan can't
//! be confirmed. Results are never invented; missing stats stay `None`.

use crate::config::SearchSection;
use crate::db::Db;
use crate::profile::{from_username, profile_of_any_url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

/// Free-only mode is permanent: there is no setting or code path that allows paid usage.
pub const FREE_ONLY: bool = true;

#[derive(Clone, Debug, Default)]
pub struct SearchPage {
    pub profiles: Vec<ProfileSummary>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub username: String,
    pub display_name: Option<String>,
    pub profile_url: String,
    pub account_id: Option<String>,
    pub follower_count: Option<u64>,
    pub video_count: Option<u64>,
    pub verified: Option<bool>,
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SearchError {
    Timeout,
    RateLimited(Option<u64>),
    Forbidden(String),
    QuotaExhausted(String),
    NotFree(String),
    Http(String),
    Parse(String),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out"),
            Self::RateLimited(Some(s)) => write!(f, "rate limited (retry after {s}s)"),
            Self::RateLimited(None) => write!(f, "rate limited"),
            Self::Forbidden(m) => write!(f, "access denied: {m}"),
            Self::QuotaExhausted(m) => write!(f, "free quota used up: {m}"),
            Self::NotFree(m) => write!(f, "skipped to avoid charges: {m}"),
            Self::Http(e) => write!(f, "request failed: {e}"),
            Self::Parse(e) => write!(f, "unexpected response: {e}"),
        }
    }
}

impl SearchError {
    fn retryable(&self) -> bool {
        matches!(self, Self::Timeout | Self::RateLimited(_) | Self::Http(_))
    }
}

/// Remaining free allowance as reported by the provider itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Quota {
    pub plan: String,
    pub remaining: f64,
    pub limit: f64,
    pub unit: &'static str,
}

impl fmt::Display for Quota {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.unit == "USD" {
            write!(
                f,
                "{} plan: ${:.2} of ${:.2} free left",
                self.plan, self.remaining, self.limit
            )
        } else {
            write!(
                f,
                "{} plan: {:.0} of {:.0} free {} left",
                self.plan, self.remaining, self.limit, self.unit
            )
        }
    }
}

pub type SearchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<SearchPage, SearchError>> + Send + 'a>>;
pub type QuotaFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<Quota>, SearchError>> + Send + 'a>>;

/// Object-safe so providers can be chosen at runtime from config.
pub trait ProfileSearchProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn search<'a>(&'a self, query: &'a str, cursor: Option<&'a str>) -> SearchFuture<'a>;
    /// Confirms with the provider that the next request costs nothing out of pocket.
    /// `Ok(None)` means the provider has no quota (e.g. SearXNG).
    fn check_free(&self) -> QuotaFuture<'_> {
        Box::pin(async { Ok(None) })
    }
    /// Worst-case units one request consumes (credits or USD), for local counters.
    fn cost(&self) -> f64 {
        0.0
    }
    /// Local monthly cap in the same units, never above the free allowance.
    fn monthly_cap(&self) -> Option<f64> {
        None
    }
    fn timeout(&self) -> Duration;
    fn retries(&self) -> u32;
}

// ---------------------------------------------------------------- helpers

fn http(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .user_agent("tiktok-downloader")
        .build()
        .expect("http client")
}

fn send_err(e: reqwest::Error) -> SearchError {
    if e.is_timeout() {
        SearchError::Timeout
    } else {
        SearchError::Http(e.without_url().to_string())
    }
}

/// Maps common failure statuses; provider-specific ones are handled by callers first.
fn check_status(resp: &reqwest::Response) -> Result<(), SearchError> {
    let s = resp.status().as_u16();
    match s {
        200..=299 => Ok(()),
        401 | 403 => Err(SearchError::Forbidden(format!(
            "HTTP {s} (check the key or instance settings)"
        ))),
        429 => Err(SearchError::RateLimited(
            resp.headers()
                .get("retry-after")
                .and_then(|h| h.to_str().ok())
                .and_then(|v| v.trim().parse().ok()),
        )),
        _ => Err(SearchError::Http(format!("HTTP {s}"))),
    }
}

/// "Alex Daily (@alexdaily) | TikTok" -> "Alex Daily"
fn display_name_from_title(title: &str) -> Option<String> {
    let name = title.split(" (@").next()?.trim();
    (title.contains(" (@") && !name.is_empty()).then(|| name.to_string())
}

/// Web-index results (SearXNG, Tavily) -> profiles. Only profile pages give a display name.
fn profiles_from_web_results(results: &[Value]) -> Vec<ProfileSummary> {
    results
        .iter()
        .filter_map(|r| {
            let url = r.get("url")?.as_str()?;
            let p = profile_of_any_url(url)?;
            let display_name = if p.video_url.is_none() {
                r.get("title")
                    .and_then(Value::as_str)
                    .and_then(display_name_from_title)
            } else {
                None
            };
            Some(ProfileSummary {
                display_name,
                profile_url: p.canonical_url,
                username: p.username,
                ..Default::default()
            })
        })
        .collect()
}

/// Only TikTok's own CDN is fetched for avatars.
fn safe_avatar(url: Option<&str>) -> Option<String> {
    let u = url::Url::parse(url?).ok()?;
    let host = u.host_str()?;
    (u.scheme() == "https" && (host.contains("tiktokcdn") || host.ends_with("ibyteimg.com")))
        .then(|| u.to_string())
}

// ---------------------------------------------------------------- SearXNG

/// SearXNG metasearch (self-hosted or a public instance with JSON output enabled).
/// Free and unlimited, but results come from web indexes: no follower counts.
pub struct SearxngProvider {
    client: reqwest::Client,
    base: String,
    timeout: Duration,
    retries: u32,
}

pub fn parse_searxng(v: &Value, page: u32) -> Result<SearchPage, SearchError> {
    let results = v
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchError::Parse("missing 'results'".into()))?;
    let blocked: Vec<_> = v["unresponsive_engines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| Some(format!("{}: {}", e[0].as_str()?, e[1].as_str()?)))
        .collect();
    let profiles = profiles_from_web_results(results);
    if profiles.is_empty() && !blocked.is_empty() {
        return Err(SearchError::Forbidden(format!(
            "the search engines are refusing requests right now ({}). Try again later",
            blocked.join(", ")
        )));
    }
    Ok(SearchPage {
        next_cursor: (!results.is_empty() && page < 3).then(|| (page + 1).to_string()),
        profiles,
    })
}

impl ProfileSearchProvider for SearxngProvider {
    fn id(&self) -> &'static str {
        "searxng"
    }
    fn label(&self) -> &'static str {
        "SearXNG"
    }
    fn timeout(&self) -> Duration {
        self.timeout
    }
    fn retries(&self) -> u32 {
        self.retries
    }
    fn search<'a>(&'a self, query: &'a str, cursor: Option<&'a str>) -> SearchFuture<'a> {
        Box::pin(async move {
            let page: u32 = cursor.and_then(|c| c.parse().ok()).unwrap_or(1).clamp(1, 3);
            let q = format!("site:tiktok.com {query}");
            let resp = self
                .client
                .get(format!("{}/search", self.base))
                .query(&[
                    ("q", q.as_str()),
                    ("format", "json"),
                    // Several, because each one blocks SearXNG now and then.
                    ("engines", "yahoo,duckduckgo,google cse,brave"),
                    ("pageno", &page.to_string()),
                ])
                .send()
                .await
                .map_err(send_err)?;
            if resp.status().as_u16() == 403 {
                return Err(SearchError::Forbidden(
                    "this instance doesn't allow JSON output (add `json` under search.formats in its settings.yml)".into(),
                ));
            }
            check_status(&resp)?;
            let v: Value = resp
                .json()
                .await
                .map_err(|e| SearchError::Parse(e.without_url().to_string()))?;
            parse_searxng(&v, page)
        })
    }
}

// ---------------------------------------------------------------- Tavily

/// Tavily search restricted to tiktok.com, used only on the free plan with
/// pay-as-you-go off (1 credit per basic search).
pub struct TavilyProvider {
    client: reqwest::Client,
    key: String,
    max_results: u32,
    cap: f64,
    timeout: Duration,
    retries: u32,
}

/// Decides from GET /usage whether a search can run at zero cost.
pub fn tavily_quota(v: &Value) -> Result<Quota, SearchError> {
    let acc = v
        .get("account")
        .ok_or_else(|| SearchError::NotFree("couldn't read the account plan".into()))?;
    let plan = acc
        .get("current_plan")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let p = plan.to_ascii_lowercase();
    if !(p.contains("researcher") || p.contains("free")) {
        return Err(SearchError::NotFree(format!(
            "account plan is \"{}\", not the free Researcher plan",
            if plan.is_empty() { "unknown" } else { &plan }
        )));
    }
    if acc
        .get("paygo_limit")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        > 0.0
    {
        return Err(SearchError::NotFree(
            "pay-as-you-go is turned on for this account; turn it off in the Tavily dashboard"
                .into(),
        ));
    }
    let (Some(used), Some(limit)) = (
        acc.get("plan_usage").and_then(Value::as_f64),
        acc.get("plan_limit").and_then(Value::as_f64),
    ) else {
        return Err(SearchError::NotFree(
            "couldn't read the free credit allowance".into(),
        ));
    };
    let mut remaining = limit - used;
    if let Some(k) = v.get("key")
        && let (Some(ku), Some(kl)) = (
            k.get("usage").and_then(Value::as_f64),
            k.get("limit").and_then(Value::as_f64),
        )
    {
        remaining = remaining.min(kl - ku);
    }
    if remaining < 1.0 {
        return Err(SearchError::QuotaExhausted(format!(
            "{used:.0} of {limit:.0} credits used this month"
        )));
    }
    Ok(Quota {
        plan,
        remaining,
        limit,
        unit: "credits",
    })
}

pub fn parse_tavily(v: &Value) -> Result<SearchPage, SearchError> {
    let results = v
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| SearchError::Parse("missing 'results'".into()))?;
    Ok(SearchPage {
        profiles: profiles_from_web_results(results),
        next_cursor: None,
    })
}

impl ProfileSearchProvider for TavilyProvider {
    fn id(&self) -> &'static str {
        "tavily"
    }
    fn label(&self) -> &'static str {
        "Tavily (free)"
    }
    fn timeout(&self) -> Duration {
        self.timeout
    }
    fn retries(&self) -> u32 {
        self.retries
    }
    fn cost(&self) -> f64 {
        1.0
    }
    fn monthly_cap(&self) -> Option<f64> {
        Some(self.cap)
    }
    fn check_free(&self) -> QuotaFuture<'_> {
        Box::pin(async move {
            let resp = self
                .client
                .get("https://api.tavily.com/usage")
                .bearer_auth(&self.key)
                .send()
                .await
                .map_err(send_err)?;
            check_status(&resp)?;
            let v: Value = resp
                .json()
                .await
                .map_err(|e| SearchError::Parse(e.without_url().to_string()))?;
            tavily_quota(&v).map(Some)
        })
    }
    fn search<'a>(&'a self, query: &'a str, _cursor: Option<&'a str>) -> SearchFuture<'a> {
        Box::pin(async move {
            let resp = self
                .client
                .post("https://api.tavily.com/search")
                .bearer_auth(&self.key)
                .json(&json!({
                    "query": format!("{query} TikTok profile"),
                    "search_depth": "basic",
                    "max_results": self.max_results,
                    "include_domains": ["tiktok.com"],
                }))
                .send()
                .await
                .map_err(send_err)?;
            match resp.status().as_u16() {
                432 => {
                    return Err(SearchError::QuotaExhausted(
                        "Tavily plan limit reached".into(),
                    ));
                }
                433 => {
                    return Err(SearchError::NotFree(
                        "Tavily reported pay-as-you-go use".into(),
                    ));
                }
                _ => check_status(&resp)?,
            }
            let v: Value = resp
                .json()
                .await
                .map_err(|e| SearchError::Parse(e.without_url().to_string()))?;
            parse_tavily(&v)
        })
    }
}

// ---------------------------------------------------------------- Apify

/// An Apify TikTok user-search Actor, used only on the Free plan (which pauses
/// instead of billing when the monthly allowance runs out). Every run is also
/// capped with `maxTotalChargeUsd`. Gives real profile stats and avatars.
pub struct ApifyProvider {
    client: reqwest::Client,
    token: String,
    actor: String,
    max_profiles: u32,
    max_run_usd: f64,
    cap: f64,
}

/// Decides from GET /v2/users/me and /v2/users/me/limits whether a run is free.
pub fn apify_quota(me: &Value, limits: &Value, max_run_usd: f64) -> Result<Quota, SearchError> {
    let plan = me
        .pointer("/data/plan")
        .ok_or_else(|| SearchError::NotFree("couldn't read the account plan".into()))?;
    let tier = plan.get("tier").and_then(Value::as_str).unwrap_or("");
    let paying = me
        .pointer("/data/isPaying")
        .and_then(Value::as_bool)
        .unwrap_or(true)
        || plan
            .get("isPayingCustomer")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if !tier.eq_ignore_ascii_case("FREE") || paying {
        return Err(SearchError::NotFree(format!(
            "account is on the \"{}\" tier{}; only the Free plan (no card, hard stop) is used",
            if tier.is_empty() { "unknown" } else { tier },
            if paying { " with billing" } else { "" }
        )));
    }
    let (Some(max), Some(used)) = (
        limits
            .pointer("/data/limits/maxMonthlyUsageUsd")
            .and_then(Value::as_f64),
        limits
            .pointer("/data/current/monthlyUsageUsd")
            .and_then(Value::as_f64),
    ) else {
        return Err(SearchError::NotFree(
            "couldn't read the monthly usage limit".into(),
        ));
    };
    let remaining = max - used;
    if remaining < max_run_usd {
        return Err(SearchError::QuotaExhausted(format!(
            "${used:.2} of ${max:.2} used this cycle"
        )));
    }
    Ok(Quota {
        plan: "Apify Free".into(),
        remaining,
        limit: max,
        unit: "USD",
    })
}

pub fn parse_apify(v: &Value) -> Result<SearchPage, SearchError> {
    let items = v
        .as_array()
        .ok_or_else(|| SearchError::Parse("expected a list of profiles".into()))?;
    let profiles = items
        .iter()
        .filter(|i| i.get("error").is_none())
        .filter_map(|i| {
            let p = from_username(i.get("name")?.as_str()?).ok()?;
            Some(ProfileSummary {
                display_name: i
                    .get("nickName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string),
                account_id: i.get("id").and_then(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .or_else(|| x.as_u64().map(|n| n.to_string()))
                }),
                follower_count: i.get("fans").and_then(Value::as_u64),
                video_count: i.get("video").and_then(Value::as_u64),
                verified: i.get("verified").and_then(Value::as_bool),
                avatar_url: safe_avatar(i.get("avatar").and_then(Value::as_str)),
                profile_url: p.canonical_url,
                username: p.username,
            })
        })
        .collect();
    Ok(SearchPage {
        profiles,
        next_cursor: None,
    })
}

impl ProfileSearchProvider for ApifyProvider {
    fn id(&self) -> &'static str {
        "apify"
    }
    fn label(&self) -> &'static str {
        "Apify (free)"
    }
    fn timeout(&self) -> Duration {
        Duration::from_secs(150)
    }
    fn retries(&self) -> u32 {
        0 // a retried run could be charged twice
    }
    fn cost(&self) -> f64 {
        self.max_run_usd
    }
    fn monthly_cap(&self) -> Option<f64> {
        Some(self.cap)
    }
    fn check_free(&self) -> QuotaFuture<'_> {
        Box::pin(async move {
            let get = |path: &'static str| async move {
                let resp = self
                    .client
                    .get(format!("https://api.apify.com/v2/users/me{path}"))
                    .bearer_auth(&self.token)
                    .send()
                    .await
                    .map_err(send_err)?;
                check_status(&resp)?;
                resp.json::<Value>()
                    .await
                    .map_err(|e| SearchError::Parse(e.without_url().to_string()))
            };
            let me = get("").await?;
            let limits = get("/limits").await?;
            apify_quota(&me, &limits, self.max_run_usd).map(Some)
        })
    }
    fn search<'a>(&'a self, query: &'a str, _cursor: Option<&'a str>) -> SearchFuture<'a> {
        Box::pin(async move {
            let resp = self
                .client
                .post(format!(
                    "https://api.apify.com/v2/acts/{}/run-sync-get-dataset-items",
                    self.actor.replace('/', "~")
                ))
                .bearer_auth(&self.token)
                .query(&[
                    ("maxItems", self.max_profiles.to_string()),
                    ("maxTotalChargeUsd", format!("{:.2}", self.max_run_usd)),
                    ("timeout", "120".to_string()),
                ])
                .json(
                    &json!({ "searchQueries": [query], "maxProfilesPerQuery": self.max_profiles }),
                )
                .send()
                .await
                .map_err(send_err)?;
            match resp.status().as_u16() {
                402 => {
                    return Err(SearchError::QuotaExhausted(
                        "Apify free usage used up".into(),
                    ));
                }
                408 => return Err(SearchError::Timeout),
                _ => check_status(&resp)?,
            }
            let v: Value = resp
                .json()
                .await
                .map_err(|e| SearchError::Parse(e.without_url().to_string()))?;
            parse_apify(&v)
        })
    }
}

// ---------------------------------------------------------------- secrets

const KEYRING_SERVICE: &str = "tiktok-downloader";
pub const TAVILY_SECRET: (&str, &str) = ("tavily-api-key", "TAVILY_API_KEY");
pub const APIFY_SECRET: (&str, &str) = ("apify-api-token", "APIFY_TOKEN");

/// Env var first, then Windows Credential Manager. Never config.toml.
pub fn secret((name, env): (&str, &str)) -> Option<String> {
    std::env::var(env)
        .ok()
        .or_else(|| {
            keyring::Entry::new(KEYRING_SERVICE, name)
                .ok()?
                .get_password()
                .ok()
        })
        .filter(|k| !k.trim().is_empty())
}

/// Saves to Windows Credential Manager; empty removes it.
pub fn store_secret((name, _): (&str, &str), value: &str) -> Result<(), String> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, name).map_err(|e| e.to_string())?;
    let r = if value.trim().is_empty() {
        entry.delete_credential()
    } else {
        entry.set_password(value.trim())
    };
    match r {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Enabled providers in fallback order, plus notes for enabled-but-unusable ones.
pub fn providers_from_config(
    cfg: &SearchSection,
) -> (Vec<Box<dyn ProfileSearchProvider>>, Vec<String>) {
    let t = Duration::from_secs(cfg.timeout_seconds);
    let mut out: Vec<Box<dyn ProfileSearchProvider>> = vec![];
    let mut notes = vec![];
    if cfg.searxng.enabled {
        if cfg.searxng.url.trim().is_empty() {
            notes.push("SearXNG: no instance URL set".into());
        } else {
            out.push(Box::new(SearxngProvider {
                client: http(t),
                base: cfg.searxng.url.trim().trim_end_matches('/').to_string(),
                timeout: t,
                retries: cfg.max_retries,
            }));
        }
    }
    if cfg.tavily.enabled {
        match secret(TAVILY_SECRET) {
            Some(key) => out.push(Box::new(TavilyProvider {
                client: http(t),
                key,
                max_results: cfg.page_size,
                cap: cfg.tavily.monthly_credit_cap as f64,
                timeout: t,
                retries: cfg.max_retries,
            })),
            None => notes.push("Tavily: no API key saved".into()),
        }
    }
    if cfg.apify.enabled {
        match secret(APIFY_SECRET) {
            Some(token) => out.push(Box::new(ApifyProvider {
                client: http(Duration::from_secs(150)),
                token,
                actor: cfg.apify.actor.trim().to_string(),
                max_profiles: cfg.apify.max_profiles,
                max_run_usd: cfg.apify.max_run_usd,
                cap: cfg.apify.monthly_usd_cap,
            })),
            None => notes.push("Apify: no API token saved".into()),
        }
    }
    (out, notes)
}

// ---------------------------------------------------------------- chain

/// Runs one page with a timeout and bounded retries, honoring Retry-After.
pub async fn search_with_retry(
    p: &dyn ProfileSearchProvider,
    query: &str,
    cursor: Option<&str>,
) -> Result<SearchPage, SearchError> {
    let mut attempt = 0;
    loop {
        let r = tokio::time::timeout(p.timeout(), p.search(query, cursor))
            .await
            .unwrap_or(Err(SearchError::Timeout));
        match r {
            Ok(page) => return Ok(rank_and_dedupe(page, query, &mut HashSet::new())),
            Err(e) if e.retryable() && attempt < p.retries() => {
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

#[derive(Debug, Default)]
pub struct ChainResult {
    pub page: SearchPage,
    /// Which provider answered ("SearXNG", "cache", ...); None when nothing did.
    pub source: Option<String>,
    /// One line per provider that was skipped or failed.
    pub notes: Vec<String>,
}

pub fn cache_key(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Asks TikTok's public embed service whether exactly this username exists.
pub async fn exact_profile(query: &str) -> Option<ProfileSummary> {
    let p = crate::profile::from_username(query.trim().trim_start_matches('@')).ok()?;
    let resp = http(Duration::from_secs(8))
        .get("https://www.tiktok.com/oembed")
        .query(&[("url", &p.canonical_url)])
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    exact_from_oembed(p, &resp.json().await.ok()?)
}

fn exact_from_oembed(p: crate::profile::Profile, v: &Value) -> Option<ProfileSummary> {
    let name = v.get("author_name")?.as_str()?.trim();
    Some(ProfileSummary {
        username: p.username,
        display_name: (!name.is_empty()).then(|| name.to_string()),
        profile_url: p.canonical_url,
        ..Default::default()
    })
}

/// Tries the cache, then each provider in order until one returns profiles.
/// `explicit` is false for as-you-type searches, which only read the cache: a web search per
/// pause in typing gets SearXNG blocked by the search engines and spends free credits.
/// A cursor `"<provider id>:<cursor>"` continues paging on that provider only.
pub async fn search_chain(
    providers: &[Box<dyn ProfileSearchProvider>],
    db: &Mutex<Db>,
    cfg: &SearchSection,
    query: &str,
    cursor: Option<&str>,
    explicit: bool,
) -> ChainResult {
    const { assert!(FREE_ONLY) };
    let mut res = ChainResult::default();
    let key = cache_key(query);
    let (only, inner) = match cursor.and_then(|c| c.split_once(':')) {
        Some((p, c)) => (Some(p), Some(c)),
        None => (None, None),
    };
    if cursor.is_none() {
        let max_age = cfg.cache_hours as i64 * 3600;
        if let Some((src, json)) = db
            .lock()
            .ok()
            .and_then(|d| d.cache_get(&key, max_age).ok().flatten())
            && let Ok((profiles, next_cursor)) = serde_json::from_str(&json)
        {
            res.page = SearchPage {
                profiles,
                next_cursor,
            };
            res.source = Some(format!("cache ({src}, under {}h old)", cfg.cache_hours));
            return res;
        }
    }
    if !explicit {
        return res;
    }
    let period = crate::db::usage_period();
    for p in providers {
        if only.is_some_and(|o| o != p.id()) {
            continue;
        }
        let cost = p.cost();
        let used = db
            .lock()
            .ok()
            .and_then(|d| d.usage(p.id(), &period).ok())
            .unwrap_or_default();
        if let Some(cap) = p.monthly_cap()
            && used.units + cost > cap + 1e-9
        {
            res.notes.push(format!(
                "{}: monthly cap reached ({:.2} of {:.2})",
                p.label(),
                used.units,
                cap
            ));
            continue;
        }
        if let Err(e) = p.check_free().await {
            if matches!(e, SearchError::QuotaExhausted(_)) {
                let _ = db.lock().map(|d| d.mark_exhausted(p.id(), &period));
            }
            res.notes.push(format!("{}: {e}", p.label()));
            continue;
        }
        if used.exhausted {
            let _ = db.lock().map(|d| d.clear_exhausted(p.id(), &period));
        }
        let r = search_with_retry(p.as_ref(), query, inner).await;
        // A timeout or unreadable answer may still have used credit; a refusal didn't.
        let refused = matches!(
            r,
            Err(SearchError::Forbidden(_)
                | SearchError::RateLimited(_)
                | SearchError::QuotaExhausted(_)
                | SearchError::NotFree(_))
        );
        if cost > 0.0 || r.is_ok() {
            let _ = db
                .lock()
                .map(|d| d.add_usage(p.id(), &period, if refused { 0.0 } else { cost }));
        }
        match r {
            Ok(page) if !page.profiles.is_empty() => {
                let next_cursor = page.next_cursor.map(|c| format!("{}:{c}", p.id()));
                if cursor.is_none()
                    && let Ok(json) = serde_json::to_string(&(&page.profiles, &next_cursor))
                {
                    let _ = db.lock().map(|d| d.cache_put(&key, p.label(), &json));
                }
                res.source = Some(p.label().to_string());
                res.page = SearchPage {
                    profiles: page.profiles,
                    next_cursor,
                };
                return res;
            }
            Ok(page) => {
                res.notes
                    .push(if cursor.is_some() && page.next_cursor.is_some() {
                        "No new accounts on that page. Press \"Load more\" to try the next one."
                            .into()
                    } else {
                        format!("{}: no TikTok profiles found", p.label())
                    });
                if cursor.is_some() {
                    // An empty page in the middle: let "Load more" go on to the next one.
                    res.source = Some(p.label().to_string());
                    res.page.next_cursor = page.next_cursor.map(|c| format!("{}:{c}", p.id()));
                }
            }
            Err(e) => {
                if matches!(e, SearchError::QuotaExhausted(_)) {
                    let _ = db.lock().map(|d| d.mark_exhausted(p.id(), &period));
                }
                res.notes.push(format!("{}: {e}", p.label()));
            }
        }
    }
    res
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
    // Stable: keeps provider relevance within each group.
    out.sort_by_key(|p| {
        let name = p.display_name.as_deref().unwrap_or("").to_lowercase();
        (
            p.username != q,
            !p.username.contains(&q) && !name.contains(&q),
        )
    });
    SearchPage {
        profiles: out,
        next_cursor: page.next_cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// MOCK provider for tests only: these are not real TikTok accounts.
    struct MockProvider {
        id: &'static str,
        calls: AtomicU32,
        fail_first: u32,
        quota: Result<Option<Quota>, SearchError>,
        cost: f64,
        empty: bool,
    }

    fn mock(id: &'static str) -> MockProvider {
        MockProvider {
            id,
            calls: AtomicU32::new(0),
            fail_first: 0,
            quota: Ok(None),
            cost: 0.0,
            empty: false,
        }
    }

    impl ProfileSearchProvider for MockProvider {
        fn id(&self) -> &'static str {
            self.id
        }
        fn label(&self) -> &'static str {
            self.id
        }
        fn timeout(&self) -> Duration {
            Duration::from_secs(5)
        }
        fn retries(&self) -> u32 {
            2
        }
        fn cost(&self) -> f64 {
            self.cost
        }
        fn monthly_cap(&self) -> Option<f64> {
            (self.cost > 0.0).then_some(2.0)
        }
        fn check_free(&self) -> QuotaFuture<'_> {
            let q = self.quota.clone();
            Box::pin(async move { q })
        }
        fn search<'a>(&'a self, _q: &'a str, cursor: Option<&'a str>) -> SearchFuture<'a> {
            Box::pin(async move {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n < self.fail_first {
                    return Err(SearchError::Http("mock 503".into()));
                }
                if self.empty {
                    return Ok(SearchPage::default());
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
                        next_cursor: Some("2".into()),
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
        SearchSection::default()
    }

    fn new_db() -> Mutex<Db> {
        Mutex::new(Db::open_in_memory().unwrap())
    }

    #[tokio::test]
    async fn ranks_dedupes_and_validates() {
        let page = search_with_retry(&mock("m"), "@mock_alex", None)
            .await
            .unwrap();
        let names: Vec<_> = page.profiles.iter().map(|p| p.username.as_str()).collect();
        assert_eq!(names, ["mock_alex", "mock_alexdaily"]);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_transient_errors_boundedly() {
        let p = MockProvider {
            fail_first: 2,
            ..mock("m")
        };
        assert!(search_with_retry(&p, "x", None).await.is_ok());
        let p = MockProvider {
            fail_first: 5,
            ..mock("m")
        };
        assert!(matches!(
            search_with_retry(&p, "x", None).await,
            Err(SearchError::Http(_))
        ));
        assert_eq!(p.calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn chain_falls_back_caches_and_pages() {
        let db = new_db();
        let providers: Vec<Box<dyn ProfileSearchProvider>> = vec![
            Box::new(MockProvider {
                empty: true,
                ..mock("searxng")
            }),
            Box::new(MockProvider {
                quota: Err(SearchError::NotFree("paid plan".into())),
                cost: 1.0,
                ..mock("tavily")
            }),
            Box::new(MockProvider {
                cost: 1.0,
                ..mock("apify")
            }),
        ];
        let r = search_chain(&providers, &db, &cfg(), "Mock  Alex", None, true).await;
        assert_eq!(r.source.as_deref(), Some("apify"));
        assert_eq!(r.page.profiles.len(), 2);
        assert_eq!(r.page.next_cursor.as_deref(), Some("apify:2"));
        assert_eq!(r.notes.len(), 2, "{:?}", r.notes);
        assert_eq!(
            db.lock()
                .unwrap()
                .usage("apify", &crate::db::usage_period())
                .unwrap()
                .units,
            1.0
        );
        // Second identical search is served from cache without calling providers.
        let r = search_chain(&providers, &db, &cfg(), "mock alex", None, true).await;
        assert!(r.source.unwrap().starts_with("cache"));
        assert_eq!(r.page.next_cursor.as_deref(), Some("apify:2"));
        // Paging stays on the provider that answered.
        let r = search_chain(&providers, &db, &cfg(), "mock alex", Some("apify:2"), true).await;
        assert_eq!(r.page.profiles[0].username, "mock_alex2");
    }

    #[tokio::test]
    async fn typing_never_spends_and_caps_hold() {
        let db = new_db();
        let paid: Vec<Box<dyn ProfileSearchProvider>> = vec![Box::new(MockProvider {
            cost: 1.0,
            ..mock("tavily")
        })];
        let r = search_chain(&paid, &db, &cfg(), "q1", None, false).await;
        assert!(r.source.is_none() && r.notes.is_empty());
        // Local cap is 2 units: two searches pass, the third is refused.
        for q in ["q2", "q3"] {
            assert!(
                search_chain(&paid, &db, &cfg(), q, None, true)
                    .await
                    .source
                    .is_some()
            );
        }
        let r = search_chain(&paid, &db, &cfg(), "q4", None, true).await;
        assert!(
            r.source.is_none() && r.notes[0].contains("cap"),
            "{:?}",
            r.notes
        );
        // Provider-reported exhaustion disables it for the month.
        let db = new_db();
        let gone: Vec<Box<dyn ProfileSearchProvider>> = vec![Box::new(MockProvider {
            quota: Err(SearchError::QuotaExhausted("x".into())),
            cost: 1.0,
            ..mock("tavily")
        })];
        let exhausted = || {
            db.lock()
                .unwrap()
                .usage("tavily", &crate::db::usage_period())
                .unwrap()
                .exhausted
        };
        search_chain(&gone, &db, &cfg(), "a", None, true).await;
        assert!(exhausted());
        // Once the provider confirms free allowance again, it is used again.
        let r = search_chain(&paid, &db, &cfg(), "a", None, true).await;
        assert!(r.source.is_some() && !exhausted());
    }

    /// One-shot local HTTP server: returns the request line it saw.
    async fn serve_once(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = s.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n])
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            s.write_all(resp.as_bytes()).await.unwrap();
            req
        });
        (base, h)
    }

    fn searxng_at(base: String) -> SearxngProvider {
        SearxngProvider {
            client: http(Duration::from_secs(5)),
            base,
            timeout: Duration::from_secs(5),
            retries: 0,
        }
    }

    #[tokio::test]
    async fn searxng_over_http() {
        let (base, h) = serve_once(
            "200 OK",
            r#"{"results":[{"url":"https://www.tiktok.com/@mock_alex","title":"Mock Alex (@mock_alex) | TikTok"}]}"#,
        )
        .await;
        let page = searxng_at(base).search("mock alex", None).await.unwrap();
        let req = h.await.unwrap();
        assert!(
            req.starts_with("GET /search?q=site%3Atiktok.com+mock+alex&format=json&engines=yahoo%2Cduckduckgo%2Cgoogle+cse%2Cbrave&pageno=1"),
            "{req}"
        );
        assert_eq!(page.profiles[0].username, "mock_alex");
        assert_eq!(page.profiles[0].display_name.as_deref(), Some("Mock Alex"));

        let (base, _h) = serve_once("403 Forbidden", "").await;
        let e = searxng_at(base).search("x", None).await.unwrap_err();
        assert!(
            matches!(&e, SearchError::Forbidden(m) if m.contains("json")),
            "{e}"
        );
    }

    #[test]
    fn tavily_free_plan_rules() {
        let u = |plan: &str, used: u32, paygo: u32| {
            json!({"key": {"usage": 0, "limit": null},
                   "account": {"current_plan": plan, "plan_usage": used, "plan_limit": 1000, "paygo_usage": 0, "paygo_limit": paygo}})
        };
        assert_eq!(
            tavily_quota(&u("Researcher", 60, 0)).unwrap().remaining,
            940.0
        );
        assert!(matches!(
            tavily_quota(&u("Bootstrap", 0, 0)),
            Err(SearchError::NotFree(_))
        ));
        assert!(matches!(
            tavily_quota(&u("Researcher", 0, 100)),
            Err(SearchError::NotFree(_))
        ));
        assert!(matches!(
            tavily_quota(&u("Researcher", 1000, 0)),
            Err(SearchError::QuotaExhausted(_))
        ));
        assert!(matches!(
            tavily_quota(&json!({})),
            Err(SearchError::NotFree(_))
        ));
    }

    #[test]
    fn apify_free_plan_rules() {
        let me = |tier: &str, paying: bool| json!({"data": {"isPaying": paying, "plan": {"tier": tier}}});
        let lim = |used: f64| json!({"data": {"limits": {"maxMonthlyUsageUsd": 5.0}, "current": {"monthlyUsageUsd": used}}});
        assert!(
            (apify_quota(&me("FREE", false), &lim(1.0), 0.1)
                .unwrap()
                .remaining
                - 4.0)
                .abs()
                < 1e-9
        );
        assert!(matches!(
            apify_quota(&me("STARTER", false), &lim(0.0), 0.1),
            Err(SearchError::NotFree(_))
        ));
        assert!(matches!(
            apify_quota(&me("FREE", true), &lim(0.0), 0.1),
            Err(SearchError::NotFree(_))
        ));
        assert!(matches!(
            apify_quota(&me("FREE", false), &lim(4.95), 0.1),
            Err(SearchError::QuotaExhausted(_))
        ));
        assert!(matches!(
            apify_quota(&json!({}), &lim(0.0), 0.1),
            Err(SearchError::NotFree(_))
        ));
    }

    #[test]
    fn parses_provider_payloads() {
        let web = json!({"results": [
            {"title": "Alex Daily (@alexdaily) | TikTok", "url": "https://www.tiktok.com/@alexdaily?lang=en"},
            {"title": "some video", "url": "https://www.tiktok.com/@alex/video/123"},
            {"title": "Tag page", "url": "https://www.tiktok.com/tag/alex"},
            {"title": "Other", "url": "https://example.com/@alex"}
        ]});
        let p = parse_searxng(&web, 1).unwrap();
        assert_eq!(p.profiles.len(), 2);
        assert_eq!(p.profiles[0].display_name.as_deref(), Some("Alex Daily"));
        assert_eq!(p.profiles[1].display_name, None);
        assert_eq!(
            p.profiles[1].follower_count, None,
            "web results never get invented stats"
        );
        assert_eq!(p.next_cursor.as_deref(), Some("2"));
        assert_eq!(parse_tavily(&web).unwrap().profiles.len(), 2);
        assert!(parse_searxng(&json!({"x": 1}), 1).is_err());
        let blocked = json!({"results": [], "unresponsive_engines": [["duckduckgo", "CAPTCHA"]]});
        let e = parse_searxng(&blocked, 1).unwrap_err();
        assert!(e.to_string().contains("duckduckgo: CAPTCHA") && !e.retryable());
        assert!(parse_searxng(&json!({"results": []}), 1).is_ok());

        let alex = || crate::profile::from_username("alex").unwrap();
        let p = exact_from_oembed(alex(), &json!({"author_name": "Alex A"})).unwrap();
        assert_eq!(
            (p.username.as_str(), p.display_name.as_deref()),
            ("alex", Some("Alex A"))
        );
        assert!(exact_from_oembed(alex(), &json!({"code": 400})).is_none());

        let items = json!([
            {"name": ".amool344", "nickName": "Coffee", "fans": 317400, "video": 4156, "verified": false,
             "avatar": "https://p16-sign-va.tiktokcdn.com/a.jpeg", "id": "123"},
            {"name": "evil", "avatar": "http://attacker.example/x.png"},
            {"name": "../x"},
            {"error": "not found", "errorCode": "SEARCH_QUERY_PROFILE_NOT_FOUND"}
        ]);
        let p = parse_apify(&items).unwrap();
        assert_eq!(p.profiles.len(), 2);
        assert_eq!(p.profiles[0].username, ".amool344");
        assert_eq!(p.profiles[0].follower_count, Some(317400));
        assert!(p.profiles[0].avatar_url.is_some());
        assert_eq!(p.profiles[1].avatar_url, None);
        assert_eq!(p.profiles[1].follower_count, None);
    }

    #[tokio::test]
    async fn typing_only_reads_the_cache_even_for_free_providers() {
        let db = new_db();
        let free: Vec<Box<dyn ProfileSearchProvider>> = vec![Box::new(mock("searxng"))];
        let r = search_chain(&free, &db, &cfg(), "mock alex", None, false).await;
        assert!(r.source.is_none() && r.page.profiles.is_empty() && r.notes.is_empty());
        search_chain(&free, &db, &cfg(), "mock alex", None, true).await;
        let r = search_chain(&free, &db, &cfg(), "mock alex", None, false).await;
        assert!(r.source.unwrap().starts_with("cache"));
    }

    #[test]
    fn ranks_exact_then_name_matches_then_the_rest() {
        let mk = |u: &str, name: Option<&str>| ProfileSummary {
            username: u.into(),
            display_name: name.map(Into::into),
            profile_url: format!("https://www.tiktok.com/@{u}"),
            ..Default::default()
        };
        let page = SearchPage {
            profiles: vec![
                mk("bob", None),
                mk("carol", Some("ALEX C")),
                mk("dave", Some("Dave")),
                mk("xalex", None),
                mk("alex", None),
            ],
            next_cursor: None,
        };
        let page = rank_and_dedupe(page, "@Alex", &mut HashSet::new());
        let names: Vec<_> = page.profiles.iter().map(|p| p.username.as_str()).collect();
        assert_eq!(names, ["alex", "carol", "xalex", "bob", "dave"]);
    }
}
