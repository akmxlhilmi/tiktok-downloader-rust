use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Days since 1970-01-01 for a civil (proleptic Gregorian) date.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "YYYY-MM-DD HH:MM:SSZ" for a unix timestamp.
pub fn utc_string(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

const MIGRATIONS: &[&str] = &[
    r#"
CREATE TABLE profiles(
    id INTEGER PRIMARY KEY,
    provider_account_id TEXT,
    username TEXT NOT NULL UNIQUE,
    display_name TEXT,
    canonical_url TEXT NOT NULL,
    output_dir TEXT NOT NULL UNIQUE COLLATE NOCASE,
    last_seen_at INTEGER,
    last_selected_at INTEGER
);
CREATE TABLE search_history(
    id INTEGER PRIMARY KEY,
    query TEXT NOT NULL,
    provider TEXT NOT NULL,
    searched_at INTEGER NOT NULL
);
CREATE TABLE sessions(
    id INTEGER PRIMARY KEY,
    started_at INTEGER NOT NULL,
    finished_at INTEGER,
    status TEXT NOT NULL,
    discovery_complete INTEGER NOT NULL DEFAULT 0,
    discovered INTEGER NOT NULL DEFAULT 0,
    video_posts INTEGER NOT NULL DEFAULT 0,
    nonvideo INTEGER NOT NULL DEFAULT 0,
    already INTEGER NOT NULL DEFAULT 0,
    verified INTEGER NOT NULL DEFAULT 0,
    failed INTEGER NOT NULL DEFAULT 0,
    cancelled INTEGER NOT NULL DEFAULT 0,
    bytes_added INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE session_profiles(
    session_id INTEGER NOT NULL REFERENCES sessions(id),
    profile_id INTEGER NOT NULL REFERENCES profiles(id),
    status TEXT NOT NULL,
    discovery_complete INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(session_id, profile_id)
);
CREATE TABLE videos(
    id INTEGER PRIMARY KEY,
    profile_id INTEGER NOT NULL REFERENCES profiles(id),
    post_id TEXT NOT NULL,
    post_url TEXT NOT NULL,
    post_type TEXT,
    upload_date TEXT,
    status TEXT NOT NULL,
    filepath TEXT,
    container TEXT,
    width INTEGER,
    height INTEGER,
    fps REAL,
    bitrate INTEGER,
    codec TEXT,
    audio_codec TEXT,
    bytes INTEGER,
    verified_at INTEGER,
    last_error TEXT,
    UNIQUE(profile_id, post_id)
);
CREATE TABLE jobs(
    id INTEGER PRIMARY KEY,
    session_id INTEGER NOT NULL REFERENCES sessions(id),
    video_id INTEGER NOT NULL REFERENCES videos(id),
    state TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at INTEGER NOT NULL,
    next_retry_at INTEGER,
    UNIQUE(session_id, video_id)
);
"#,
    r#"
CREATE TABLE search_cache(
    query TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    results TEXT NOT NULL,
    fetched_at INTEGER NOT NULL
);
CREATE TABLE api_usage(
    provider TEXT NOT NULL,
    period TEXT NOT NULL,
    requests INTEGER NOT NULL DEFAULT 0,
    units REAL NOT NULL DEFAULT 0,
    exhausted INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(provider, period)
);
"#,
];

/// Calendar month ("YYYY-MM", UTC) that API usage is counted in.
pub fn usage_period() -> String {
    utc_string(now())[..7].to_string()
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Usage {
    pub requests: i64,
    pub units: f64,
    pub exhausted: bool,
}

/// Video statuses that should be retried by "resume / retry failed".
pub const RETRYABLE: &str = "('failed','cancelled','missing','queued','downloading','verifying')";

pub struct Db {
    pub conn: Connection,
}

#[derive(Debug, Clone)]
pub struct ProfileRow {
    pub id: i64,
    pub username: String,
    pub account_id: Option<String>,
    pub canonical_url: String,
    pub output_dir: String,
}

#[derive(Debug, Clone)]
pub struct VideoRow {
    pub id: i64,
    pub post_id: String,
    pub post_url: String,
    pub status: String,
    pub filepath: Option<String>,
    pub bytes: Option<i64>,
}

#[derive(Debug, Default, Clone)]
pub struct MediaInfo {
    pub filepath: String,
    pub container: String,
    pub width: i64,
    pub height: i64,
    pub fps: Option<f64>,
    pub bitrate: Option<i64>,
    pub codec: String,
    pub audio_codec: Option<String>,
    pub bytes: i64,
}

#[derive(Debug, Default, Clone)]
pub struct Counters {
    pub discovered: i64,
    pub video_posts: i64,
    pub nonvideo: i64,
    /// Private, removed, blocked or unrecognized posts. Not stored in the session row.
    pub unavailable: i64,
    pub already: i64,
    pub verified: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub bytes_added: i64,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(
            // NORMAL skips a disk flush per row: a power cut can lose the last rows, never corrupt.
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
        )?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version as usize > MIGRATIONS.len() {
            bail!("database is from a newer version of this program");
        }
        for (i, m) in MIGRATIONS.iter().enumerate().skip(version as usize) {
            let tx = conn.unchecked_transaction()?;
            tx.execute_batch(m)?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    fn profile_by(&self, sql_where: &str, arg: &dyn rusqlite::ToSql) -> Result<Option<ProfileRow>> {
        let sql = format!(
            "SELECT id, username, provider_account_id, canonical_url, output_dir FROM profiles WHERE {sql_where}"
        );
        Ok(self
            .conn
            .query_row(&sql, [arg], |r| {
                Ok(ProfileRow {
                    id: r.get(0)?,
                    username: r.get(1)?,
                    account_id: r.get(2)?,
                    canonical_url: r.get(3)?,
                    output_dir: r.get(4)?,
                })
            })
            .optional()?)
    }

    pub fn profile_by_id(&self, id: i64) -> Result<Option<ProfileRow>> {
        self.profile_by("id = ?1", &id)
    }

    /// Gets or creates the profile, giving it a folder name no other profile uses.
    pub fn assign_profile(
        &self,
        username: &str,
        canonical_url: &str,
        base_dir: &str,
    ) -> Result<ProfileRow> {
        if let Some(p) = self.profile_by("username = ?1", &username)? {
            self.conn.execute(
                "UPDATE profiles SET last_selected_at=?1 WHERE id=?2",
                params![now(), p.id],
            )?;
            return Ok(p);
        }
        let mut candidate = base_dir.to_string();
        let mut n = 2;
        while self.profile_by("output_dir = ?1", &candidate)?.is_some() {
            candidate = format!("{base_dir}~{n}");
            n += 1;
        }
        self.conn.execute(
            "INSERT INTO profiles(username, canonical_url, output_dir, last_selected_at) VALUES(?1,?2,?3,?4)",
            params![username, canonical_url, candidate, now()],
        )?;
        Ok(self
            .profile_by("username = ?1", &username)?
            .expect("just inserted"))
    }

    /// Records the stable account id. Returns Err with an explanation when the
    /// username now belongs to a different account than before.
    pub fn bind_account(
        &self,
        p: &ProfileRow,
        account_id: &str,
        display_name: Option<&str>,
    ) -> Result<Option<String>> {
        if let Some(existing) = &p.account_id
            && existing != account_id
        {
            bail!(
                "@{} now belongs to a different account (id {account_id}, previously {existing}). \
                     Refusing to mix it into folder '{}'. Rename or move that folder to reconcile manually.",
                p.username,
                p.output_dir
            );
        }
        let other = self
            .conn
            .query_row(
                "SELECT username, output_dir FROM profiles WHERE provider_account_id=?1 AND id<>?2",
                params![account_id, p.id],
                |r| Ok(format!("this account was previously downloaded as @{} into '{}'; not merging automatically", r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        self.conn.execute(
            "UPDATE profiles SET provider_account_id=?1, display_name=COALESCE(?2, display_name), last_seen_at=?3 WHERE id=?4",
            params![account_id, display_name, now(), p.id],
        )?;
        Ok(other)
    }

    pub fn add_search(&self, query: &str, provider: &str, keep: u32) -> Result<()> {
        self.conn.execute(
            "INSERT INTO search_history(query, provider, searched_at) VALUES(?1,?2,?3)",
            params![query, provider, now()],
        )?;
        self.conn.execute(
            "DELETE FROM search_history WHERE id NOT IN (SELECT id FROM search_history ORDER BY id DESC LIMIT ?1)",
            [keep],
        )?;
        Ok(())
    }

    /// A cached search no older than `max_age` seconds: (provider label, results JSON).
    pub fn cache_get(&self, query: &str, max_age: i64) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT provider, results FROM search_cache WHERE query=?1 AND fetched_at >= ?2",
                params![query, now() - max_age],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn cache_put(&self, query: &str, provider: &str, results: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO search_cache(query, provider, results, fetched_at) VALUES(?1,?2,?3,?4)",
            params![query, provider, results, now()],
        )?;
        self.conn.execute(
            "DELETE FROM search_cache WHERE fetched_at < ?1",
            [now() - 7 * 86_400],
        )?;
        Ok(())
    }

    pub fn cache_forget(&self, query: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM search_cache WHERE query=?1", [query])?;
        Ok(())
    }

    pub fn usage(&self, provider: &str, period: &str) -> Result<Usage> {
        Ok(self
            .conn
            .query_row(
                "SELECT requests, units, exhausted FROM api_usage WHERE provider=?1 AND period=?2",
                params![provider, period],
                |r| {
                    Ok(Usage {
                        requests: r.get(0)?,
                        units: r.get(1)?,
                        exhausted: r.get(2)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn add_usage(&self, provider: &str, period: &str, units: f64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO api_usage(provider, period, requests, units) VALUES(?1,?2,1,?3)
             ON CONFLICT(provider, period) DO UPDATE SET requests=requests+1, units=units+?3",
            params![provider, period, units],
        )?;
        Ok(())
    }

    pub fn mark_exhausted(&self, provider: &str, period: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO api_usage(provider, period, exhausted) VALUES(?1,?2,1)
             ON CONFLICT(provider, period) DO UPDATE SET exhausted=1",
            params![provider, period],
        )?;
        Ok(())
    }

    /// Lets the user re-enable a provider after it was marked used up (e.g. the plan renewed).
    pub fn clear_exhausted(&self, provider: &str, period: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE api_usage SET exhausted=0 WHERE provider=?1 AND period=?2",
            params![provider, period],
        )?;
        Ok(())
    }

    pub fn recent_searches(&self, limit: u32) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT query FROM search_history GROUP BY query ORDER BY MAX(id) DESC LIMIT ?1",
        )?;
        let rows = st
            .query_map([limit], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn start_session(&self) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO sessions(started_at, status) VALUES(?1,'running')",
            [now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_session(
        &self,
        id: i64,
        status: &str,
        discovery_complete: bool,
        c: &Counters,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET finished_at=?1, status=?2, discovery_complete=?3, discovered=?4, video_posts=?5,
             nonvideo=?6, already=?7, verified=?8, failed=?9, cancelled=?10, bytes_added=?11 WHERE id=?12",
            params![now(), status, discovery_complete, c.discovered, c.video_posts, c.nonvideo, c.already,
                    c.verified, c.failed, c.cancelled, c.bytes_added, id],
        )?;
        Ok(())
    }

    pub fn set_session_profile(
        &self,
        session: i64,
        profile: i64,
        status: &str,
        complete: bool,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO session_profiles(session_id, profile_id, status, discovery_complete) VALUES(?1,?2,?3,?4)
             ON CONFLICT(session_id, profile_id) DO UPDATE SET status=excluded.status, discovery_complete=excluded.discovery_complete",
            params![session, profile, status, complete],
        )?;
        Ok(())
    }

    /// Inserts a discovered post or refreshes its URL/date; returns the row.
    pub fn upsert_video(
        &self,
        profile_id: i64,
        post_id: &str,
        url: &str,
        upload_date: Option<&str>,
    ) -> Result<VideoRow> {
        self.conn.execute(
            "INSERT INTO videos(profile_id, post_id, post_url, upload_date, status) VALUES(?1,?2,?3,?4,'discovered')
             ON CONFLICT(profile_id, post_id) DO UPDATE SET post_url=excluded.post_url,
             upload_date=COALESCE(excluded.upload_date, upload_date)",
            params![profile_id, post_id, url, upload_date],
        )?;
        self.video(profile_id, post_id)
    }

    pub fn video(&self, profile_id: i64, post_id: &str) -> Result<VideoRow> {
        Ok(self.conn.query_row(
            "SELECT id, post_id, post_url, status, filepath, bytes FROM videos WHERE profile_id=?1 AND post_id=?2",
            params![profile_id, post_id],
            video_row,
        )?)
    }

    pub fn retryable_videos(&self, profile_id: i64) -> Result<Vec<VideoRow>> {
        let sql = format!(
            "SELECT id, post_id, post_url, status, filepath, bytes FROM videos WHERE profile_id=?1 AND status IN {RETRYABLE} ORDER BY post_id DESC"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st
            .query_map([profile_id], video_row)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn profiles_with_retryable(&self) -> Result<Vec<(ProfileRow, i64)>> {
        let sql = format!(
            "SELECT profile_id, COUNT(*) FROM videos WHERE status IN {RETRYABLE} GROUP BY profile_id ORDER BY profile_id"
        );
        let mut st = self.conn.prepare(&sql)?;
        let ids: Vec<(i64, i64)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = vec![];
        for (id, n) in ids {
            if let Some(p) = self.profile_by_id(id)? {
                out.push((p, n));
            }
        }
        Ok(out)
    }

    pub fn set_video_status(
        &self,
        video_id: i64,
        status: &str,
        post_type: Option<&str>,
        err: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE videos SET status=?1, post_type=COALESCE(?2, post_type), last_error=?3 WHERE id=?4",
            params![status, post_type, err, video_id],
        )?;
        Ok(())
    }

    pub fn complete_video(
        &self,
        video_id: i64,
        m: &MediaInfo,
        upload_date: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE videos SET status='completed', post_type='video', filepath=?1, container=?2, width=?3, height=?4,
             fps=?5, bitrate=?6, codec=?7, audio_codec=?8, bytes=?9, verified_at=?10, last_error=NULL,
             upload_date=COALESCE(?11, upload_date) WHERE id=?12",
            params![m.filepath, m.container, m.width, m.height, m.fps, m.bitrate, m.codec, m.audio_codec,
                    m.bytes, now(), upload_date, video_id],
        )?;
        Ok(())
    }

    pub fn set_job(
        &self,
        session: i64,
        video_id: i64,
        state: &str,
        attempts: u32,
        err: Option<&str>,
        next_retry_at: Option<i64>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO jobs(session_id, video_id, state, attempts, last_error, updated_at, next_retry_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(session_id, video_id) DO UPDATE SET state=excluded.state, attempts=excluded.attempts,
             last_error=excluded.last_error, updated_at=excluded.updated_at, next_retry_at=excluded.next_retry_at",
            params![session, video_id, state, attempts, err, now(), next_retry_at],
        )?;
        Ok(())
    }

    /// Marks work left mid-flight by a crashed or cancelled run as resumable.
    pub fn reset_interrupted(&self) -> Result<usize> {
        let n = self.conn.execute(
            "UPDATE videos SET status='cancelled' WHERE status IN ('downloading','verifying')",
            [],
        )?;
        self.conn.execute(
            "UPDATE sessions SET status='interrupted', finished_at=COALESCE(finished_at, started_at) WHERE status='running'",
            [],
        )?;
        Ok(n)
    }

    pub fn completed_ids(&self, profile_id: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT post_id FROM videos WHERE profile_id=?1 AND status='completed' ORDER BY post_id",
        )?;
        let rows = st
            .query_map([profile_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn recent_sessions(&self, limit: u32) -> Result<Vec<SessionRow>> {
        let mut st = self.conn.prepare(
            "SELECT id, datetime(started_at,'unixepoch','localtime'), status,
                    verified, already, failed, bytes_added, discovered - video_posts - nonvideo
             FROM sessions ORDER BY id DESC LIMIT ?1",
        )?;
        let mut rows: Vec<SessionRow> = st
            .query_map([limit], |r| {
                Ok(SessionRow {
                    id: r.get(0)?,
                    started: r.get(1)?,
                    status: r.get(2)?,
                    verified: r.get(3)?,
                    already: r.get(4)?,
                    failed: r.get(5)?,
                    bytes: r.get(6)?,
                    unavailable: r.get(7)?,
                    profiles: vec![],
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut st = self.conn.prepare(
            "SELECT p.username, p.output_dir FROM session_profiles sp JOIN profiles p ON p.id=sp.profile_id
             WHERE sp.session_id=?1 ORDER BY p.username",
        )?;
        for s in &mut rows {
            s.profiles = st
                .query_map([s.id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
        }
        Ok(rows)
    }

    pub fn retryable_count(&self) -> Result<i64> {
        let sql = format!("SELECT COUNT(*) FROM videos WHERE status IN {RETRYABLE}");
        Ok(self.conn.query_row(&sql, [], |r| r.get(0))?)
    }
}

#[derive(Debug, Clone)]
pub struct SessionRow {
    pub id: i64,
    pub started: String,
    pub status: String,
    pub verified: i64,
    pub already: i64,
    pub failed: i64,
    pub unavailable: i64,
    pub bytes: i64,
    /// (username, output folder name)
    pub profiles: Vec<(String, String)>,
}

fn video_row(r: &rusqlite::Row) -> rusqlite::Result<VideoRow> {
    Ok(VideoRow {
        id: r.get(0)?,
        post_id: r.get(1)?,
        post_url: r.get(2)?,
        status: r.get(3)?,
        filepath: r.get(4)?,
        bytes: r.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_cache_expires_and_usage_counts() {
        let db = Db::open_in_memory().unwrap();
        db.cache_put("alex", "SearXNG", "[]").unwrap();
        assert_eq!(db.cache_get("alex", 3600).unwrap().unwrap().0, "SearXNG");
        db.conn
            .execute(
                "UPDATE search_cache SET fetched_at = fetched_at - 90000",
                [],
            )
            .unwrap();
        assert!(
            db.cache_get("alex", 24 * 3600).unwrap().is_none(),
            "older than 24h"
        );
        let p = usage_period();
        assert_eq!(p.len(), 7);
        db.add_usage("tavily", &p, 1.0).unwrap();
        db.add_usage("tavily", &p, 1.0).unwrap();
        db.mark_exhausted("tavily", &p).unwrap();
        let u = db.usage("tavily", &p).unwrap();
        assert_eq!((u.requests, u.units, u.exhausted), (2, 2.0, true));
        db.clear_exhausted("tavily", &p).unwrap();
        assert!(!db.usage("tavily", &p).unwrap().exhausted);
        assert_eq!(db.usage("apify", &p).unwrap(), Usage::default());
    }

    #[test]
    fn civil_date_math() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(utc_string(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc_string(1_797_528_432), "2026-12-17 17:27:12Z");
        let secs = days_from_civil(2024, 2, 29) * 86_400 + 3_661;
        assert_eq!(utc_string(secs), "2024-02-29 01:01:01Z");
    }

    #[test]
    fn folder_collisions_get_unique_dirs() {
        let db = Db::open_in_memory().unwrap();
        let a = db.assign_profile("abc.", "u", "abc_dot").unwrap();
        let b = db.assign_profile("abc_dot", "u", "abc_dot").unwrap();
        assert_eq!(a.output_dir, "abc_dot");
        assert_eq!(b.output_dir, "abc_dot~2");
        // Case-insensitive like the Windows filesystem.
        let c = db.assign_profile("x", "u", "ABC_DOT").unwrap();
        assert_eq!(c.output_dir, "ABC_DOT~3");
        // Same username keeps its folder.
        assert_eq!(
            db.assign_profile("abc.", "u", "zzz").unwrap().output_dir,
            "abc_dot"
        );
    }

    #[test]
    fn account_id_mismatch_is_refused() {
        let db = Db::open_in_memory().unwrap();
        let p = db.assign_profile("alex", "u", "alex").unwrap();
        db.bind_account(&p, "111", None).unwrap();
        let p = db.profile_by_id(p.id).unwrap().unwrap();
        assert!(db.bind_account(&p, "222", None).is_err());
        let q = db.assign_profile("alex_new", "u", "alex_new").unwrap();
        let note = db.bind_account(&q, "111", None).unwrap();
        assert!(note.unwrap().contains("@alex"));
    }

    #[test]
    fn video_lifecycle_and_retry_queue() {
        let db = Db::open_in_memory().unwrap();
        let p = db.assign_profile("alex", "u", "alex").unwrap();
        let v = db
            .upsert_video(p.id, "1", "url1", Some("20260101"))
            .unwrap();
        db.upsert_video(p.id, "2", "url2", None).unwrap();
        db.set_video_status(v.id, "downloading", None, None)
            .unwrap();
        assert_eq!(db.reset_interrupted().unwrap(), 1);
        db.set_video_status(db.video(p.id, "2").unwrap().id, "failed", None, Some("x"))
            .unwrap();
        assert_eq!(db.retryable_videos(p.id).unwrap().len(), 2);
        db.complete_video(
            v.id,
            &MediaInfo {
                filepath: "alex/a.mp4".into(),
                bytes: 5,
                ..Default::default()
            },
            None,
        )
        .unwrap();
        assert_eq!(db.completed_ids(p.id).unwrap(), ["1"]);
        assert_eq!(db.profiles_with_retryable().unwrap()[0].1, 1);
        // Re-discovery doesn't reset status.
        assert_eq!(
            db.upsert_video(p.id, "1", "url1b", None).unwrap().status,
            "completed"
        );
    }
}
