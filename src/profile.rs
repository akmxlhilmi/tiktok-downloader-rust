use std::fmt;
use url::Url;

#[derive(Clone, Debug)]
pub struct Profile {
    pub username: String,
    pub canonical_url: String,
    /// One of the account's videos, when the user pasted a video link.
    pub video_url: Option<String>,
}

/// The same account, however it was entered.
impl PartialEq for Profile {
    fn eq(&self, other: &Self) -> bool {
        self.username == other.username
    }
}
impl Eq for Profile {}

#[derive(Debug, PartialEq, Eq)]
pub enum InputError {
    Empty,
    PlainText,
    BadUrl,
    UnsupportedHost(String),
    ShortLink,
    NotProfilePath,
    BadUsername(String),
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "input is empty"),
            Self::PlainText => write!(
                f,
                "plain text is not a profile; type @username, paste a profile or video link, or use the Search page"
            ),
            Self::BadUrl => write!(f, "not a valid URL"),
            Self::UnsupportedHost(h) => write!(f, "unsupported domain '{h}' (only tiktok.com)"),
            Self::ShortLink => write!(f, "share links are opened when you add them"),
            Self::NotProfilePath => write!(
                f,
                "not a profile or video link; expected https://www.tiktok.com/@username"
            ),
            Self::BadUsername(u) => write!(
                f,
                "invalid username '{u}' (1-24 characters: letters, digits, '_' or '.')"
            ),
        }
    }
}

impl std::error::Error for InputError {}

/// TikTok usernames: 1-24 chars of a-z, 0-9, '_' and '.'. Case-insensitive.
pub fn normalize_username(raw: &str) -> Result<String, InputError> {
    let u = raw.trim().to_ascii_lowercase();
    let ok = (1..=24).contains(&u.len())
        && u.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.')
        && !u.chars().all(|c| c == '.');
    if ok {
        Ok(u)
    } else {
        Err(InputError::BadUsername(raw.trim().to_string()))
    }
}

pub fn from_username(raw: &str) -> Result<Profile, InputError> {
    let username = normalize_username(raw)?;
    Ok(Profile {
        canonical_url: format!("https://www.tiktok.com/@{username}"),
        username,
        video_url: None,
    })
}

fn tiktok_url(input: &str) -> Result<Url, InputError> {
    let with_scheme = if input.contains("://") {
        input.to_string()
    } else {
        format!("https://{input}")
    };
    let url = Url::parse(&with_scheme).map_err(|_| InputError::BadUrl)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(InputError::BadUrl);
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    match host.as_str() {
        "tiktok.com" | "www.tiktok.com" | "m.tiktok.com" if url.path().starts_with("/t/") => {
            Err(InputError::ShortLink)
        }
        "tiktok.com" | "www.tiktok.com" | "m.tiktok.com" => Ok(url),
        "vm.tiktok.com" | "vt.tiktok.com" => Err(InputError::ShortLink),
        _ => Err(InputError::UnsupportedHost(host)),
    }
}

/// Parses `@username`, a TikTok profile URL, or a video URL (which means its creator).
/// Query string and fragment are dropped.
pub fn parse_input(input: &str) -> Result<Profile, InputError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(InputError::Empty);
    }
    if let Some(name) = s.strip_prefix('@') {
        return from_username(name);
    }
    let looks_like_url = s.contains("://") || s.contains("tiktok.com");
    if !looks_like_url {
        return Err(InputError::PlainText);
    }
    let url = tiktok_url(s)?;
    let segs: Vec<&str> = url
        .path_segments()
        .map(|p| p.filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    match segs.as_slice() {
        [first] if first.starts_with('@') => from_username(&first[1..]),
        _ => profile_of_any_url(s).ok_or(InputError::NotProfilePath),
    }
}

/// True for TikTok app share links (vm./vt.tiktok.com and tiktok.com/t/).
pub fn is_short_link(input: &str) -> bool {
    tiktok_url(input.trim()) == Err(InputError::ShortLink)
}

/// Where a share link led: a profile, or a video that names its creator.
pub fn profile_from_resolved(final_url: &str) -> Result<Profile, String> {
    parse_input(final_url)
        .map_err(|_| "that share link doesn't lead to a TikTok profile or video".into())
}

/// Follows a TikTok share link (bounded, tiktok.com hosts only).
pub async fn resolve_short_link(input: &str) -> Result<Profile, String> {
    let policy = reqwest::redirect::Policy::custom(|a| {
        let host = a.url().host_str().unwrap_or("").to_ascii_lowercase();
        if a.previous().len() >= 5 {
            a.error("too many redirects")
        } else if host == "tiktok.com" || host.ends_with(".tiktok.com") {
            a.follow()
        } else {
            a.stop()
        }
    });
    let client = reqwest::Client::builder()
        .redirect(policy)
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let s = input.trim();
    if !is_short_link(s) {
        return Err("not a TikTok share link".into());
    }
    let url = if s.contains("://") {
        s.to_string()
    } else {
        format!("https://{s}")
    };
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("couldn't open the share link: {}", e.without_url()))?;
    profile_from_resolved(resp.url().as_str())
}

/// The profile a TikTok URL belongs to, whether it is a profile or a post URL.
/// Used to validate search results.
pub fn profile_of_any_url(input: &str) -> Option<Profile> {
    let url = tiktok_url(input).ok()?;
    let mut segs = url.path_segments()?.filter(|x| !x.is_empty());
    let mut p = from_username(segs.next()?.strip_prefix('@')?).ok()?;
    if segs.next() == Some("video")
        && let Some(id) = segs.next()
        && id.chars().all(|c| c.is_ascii_digit())
    {
        p.video_url = Some(format!("{}/video/{id}", p.canonical_url));
    }
    Some(p)
}

const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Maps a validated username to a safe Windows folder name. Collisions between
/// different usernames are resolved by the database (see `Db::assign_output_dir`).
pub fn folder_name(username: &str) -> String {
    let mut name: String = username
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Windows strips trailing dots, which would silently alias "abc." and "abc".
    let trimmed = name.trim_end_matches('.').len();
    if trimmed < name.len() {
        let dots = name.len() - trimmed;
        name.truncate(trimmed);
        name.push_str(&"_dot".repeat(dots));
    }
    let stem = name.split('.').next().unwrap_or("");
    if RESERVED.contains(&stem.to_ascii_lowercase().as_str()) {
        name.insert(0, '_');
    }
    if name.is_empty() || name.chars().all(|c| c == '.') {
        name = "_".into();
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_links_are_recognized_and_resolved_safely() {
        assert!(is_short_link("https://vt.tiktok.com/ZSabc123/"));
        assert!(is_short_link("vm.tiktok.com/ZSabc123"));
        assert!(is_short_link("https://www.tiktok.com/t/ZTabc123/"));
        assert!(!is_short_link("https://www.tiktok.com/@alex"));
        assert!(!is_short_link("https://vt.example.com/x"));
        assert_eq!(
            profile_from_resolved("https://www.tiktok.com/@alex?_t=8abc&_r=1")
                .unwrap()
                .username,
            "alex"
        );
        let p =
            profile_from_resolved("https://www.tiktok.com/@alex/video/7581234567890123456?_r=1")
                .unwrap();
        assert_eq!(p.username, "alex");
        assert_eq!(
            p.video_url.as_deref(),
            Some("https://www.tiktok.com/@alex/video/7581234567890123456")
        );
        assert!(profile_from_resolved("https://www.tiktok.com/login").is_err());
    }

    #[test]
    fn profile_url_with_query() {
        let p =
            parse_input("https://www.tiktok.com/@Example_User?lang=en&is_from_webapp=1#x").unwrap();
        assert_eq!(p.username, "example_user");
        assert_eq!(p.canonical_url, "https://www.tiktok.com/@example_user");
        assert_eq!(parse_input("tiktok.com/@a.b/").unwrap().username, "a.b");
        assert_eq!(
            parse_input("http://m.tiktok.com/@abc").unwrap().username,
            "abc"
        );
    }

    #[test]
    fn exact_username() {
        assert_eq!(
            parse_input("@example_user").unwrap().username,
            "example_user"
        );
        assert_eq!(
            parse_input("  @Alex.Daily ").unwrap().username,
            "alex.daily"
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(parse_input(""), Err(InputError::Empty));
        assert_eq!(parse_input("example_user"), Err(InputError::PlainText));
        assert!(matches!(
            parse_input("https://evil.com/@x"),
            Err(InputError::UnsupportedHost(_))
        ));
        assert!(matches!(
            parse_input("https://tiktok.com.evil.com/@x"),
            Err(InputError::UnsupportedHost(_))
        ));
        assert_eq!(
            parse_input("https://vm.tiktok.com/ZMabc/"),
            Err(InputError::ShortLink)
        );
        assert_eq!(
            parse_input("https://www.tiktok.com/explore"),
            Err(InputError::NotProfilePath)
        );
        assert!(parse_input("@").is_err());
        assert!(parse_input("@..").is_err());
        assert!(parse_input("@../../windows").is_err());
        assert!(parse_input("@a\\b").is_err());
        assert!(parse_input("@this_name_is_way_too_long_for_tiktok").is_err());
        assert!(parse_input("ftp://www.tiktok.com/@abc").is_err());
    }

    #[test]
    fn folder_names_are_windows_safe() {
        assert_eq!(folder_name("example_user"), "example_user");
        assert_eq!(folder_name("con"), "_con");
        assert_eq!(folder_name("nul.x"), "_nul.x");
        assert_eq!(folder_name("lpt1"), "_lpt1");
        assert_eq!(folder_name("abc."), "abc_dot");
        assert_eq!(folder_name("abc.."), "abc_dot_dot");
        assert_eq!(folder_name("console"), "console");
        assert_ne!(folder_name("abc."), folder_name("abc"));
    }

    #[test]
    fn any_url_profile() {
        assert_eq!(
            profile_of_any_url("https://www.tiktok.com/@alex/video/123")
                .unwrap()
                .username,
            "alex"
        );
        assert!(profile_of_any_url("https://www.tiktok.com/tag/alex").is_none());
        assert!(profile_of_any_url("https://example.com/@alex").is_none());
    }
}
