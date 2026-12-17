use std::fmt;
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub username: String,
    pub canonical_url: String,
}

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
                "plain text is not a profile; use @username, a profile URL, or --search"
            ),
            Self::BadUrl => write!(f, "not a valid URL"),
            Self::UnsupportedHost(h) => write!(f, "unsupported domain '{h}' (only tiktok.com)"),
            Self::ShortLink => write!(
                f,
                "short links (vm./vt.tiktok.com) are not supported; open it in a browser and paste the full profile URL"
            ),
            Self::NotProfilePath => write!(
                f,
                "not a profile URL; expected https://www.tiktok.com/@username"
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
        "tiktok.com" | "www.tiktok.com" | "m.tiktok.com" => Ok(url),
        "vm.tiktok.com" | "vt.tiktok.com" => Err(InputError::ShortLink),
        _ => Err(InputError::UnsupportedHost(host)),
    }
}

/// Parses `@username` or a TikTok profile URL (query string and fragment are dropped).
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
        _ => Err(InputError::NotProfilePath),
    }
}

/// The profile a TikTok URL belongs to, whether it is a profile or a post URL.
/// Used to validate search results.
pub fn profile_of_any_url(input: &str) -> Option<Profile> {
    let url = tiktok_url(input).ok()?;
    let first = url.path_segments()?.find(|x| !x.is_empty())?;
    from_username(first.strip_prefix('@')?).ok()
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
            parse_input("https://www.tiktok.com/@user/video/7581234567890123456"),
            Err(InputError::NotProfilePath)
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
