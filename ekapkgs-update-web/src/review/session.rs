//! Logged-in reviewers: sessions keyed by a random cookie value.
//!
//! A session holds the reviewer's GitHub user token, so sessions live in
//! memory only and are never written to the database; restarting the web
//! server logs everyone out.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use axum::http::{HeaderMap, header};
use chrono::{DateTime, Duration, Utc};

use super::PrKey;

/// The session cookie.
pub const SESSION_COOKIE: &str = "ekapkgs_session";
/// Cookie binding an OAuth `state` to the browser that started the login.
pub const STATE_COOKIE: &str = "ekapkgs_oauth_state";
/// How long a session lasts (the user token is refreshed within it).
pub const SESSION_DAYS: i64 = 7;
/// How long a started login may take.
pub const LOGIN_MINUTES: i64 = 10;
/// Sessions kept at most; the oldest go first.
const MAX_SESSIONS: usize = 10_000;
/// Logins in progress kept at most.
const MAX_PENDING_LOGINS: usize = 1_000;

/// A GitHub user access token (from the GitHub App's user authorization).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserToken {
    pub access: String,
    /// `None` when the app's user tokens do not expire.
    pub expires_at: Option<DateTime<Utc>>,
    pub refresh: Option<String>,
    pub refresh_expires_at: Option<DateTime<Utc>>,
}

impl UserToken {
    /// Whether the access token expires within a minute of `now`.
    pub fn needs_refresh(&self, now: DateTime<Utc>) -> bool {
        self.expires_at
            .is_some_and(|at| at - Duration::minutes(1) <= now)
    }

    /// Whether the refresh token can still be used at `now`.
    pub fn can_refresh(&self, now: DateTime<Utc>) -> bool {
        self.refresh.is_some() && self.refresh_expires_at.is_none_or(|at| at > now)
    }
}

/// A logged-in reviewer.
#[derive(Clone, Debug)]
pub struct Session {
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    pub token: UserToken,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    /// PRs this reviewer skipped, oldest skip first: they go to the end of
    /// the reviewer's list, in this order.
    pub skipped: Vec<PrKey>,
}

impl Session {
    pub fn new(
        login: String,
        name: Option<String>,
        avatar_url: Option<String>,
        token: UserToken,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            login,
            name,
            avatar_url,
            token,
            created_at: now,
            expires_at: now + Duration::days(SESSION_DAYS),
            skipped: Vec::new(),
        }
    }

    /// Move `key` to the end of the skipped list.
    pub fn skip(&mut self, key: &PrKey) {
        self.skipped.retain(|k| k != key);
        self.skipped.push(key.clone());
    }
}

/// A login waiting for GitHub's callback.
#[derive(Clone, Debug)]
struct PendingLogin {
    next: String,
    started_at: DateTime<Utc>,
}

/// Every session and login in progress.
#[derive(Default)]
pub struct Sessions {
    sessions: Mutex<HashMap<String, Session>>,
    logins: Mutex<HashMap<String, PendingLogin>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Sessions {
    /// Store `session` under a new random id and return the id.
    pub fn create(&self, session: Session) -> anyhow::Result<String> {
        let id = random_token()?;
        let mut map = lock(&self.sessions);
        let now = Utc::now();
        map.retain(|_, s| s.expires_at > now);
        if map.len() >= MAX_SESSIONS {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, s)| s.created_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(id.clone(), session);
        Ok(id)
    }

    /// The session `id`, unless unknown or expired.
    pub fn get(&self, id: &str, now: DateTime<Utc>) -> Option<Session> {
        let mut map = lock(&self.sessions);
        match map.get(id) {
            Some(s) if s.expires_at > now => Some(s.clone()),
            Some(_) => {
                map.remove(id);
                None
            },
            None => None,
        }
    }

    /// Change session `id` in place; `false` when it is gone.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Session)) -> bool {
        match lock(&self.sessions).get_mut(id) {
            Some(s) => {
                f(s);
                true
            },
            None => false,
        }
    }

    pub fn remove(&self, id: &str) {
        lock(&self.sessions).remove(id);
    }

    /// Remember a login started with `state`, to return to `next`.
    pub fn start_login(&self, state: &str, next: String, now: DateTime<Utc>) {
        let mut map = lock(&self.logins);
        map.retain(|_, p| now - p.started_at < Duration::minutes(LOGIN_MINUTES));
        if map.len() >= MAX_PENDING_LOGINS {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, p)| p.started_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(
            state.to_owned(),
            PendingLogin {
                next,
                started_at: now,
            },
        );
    }

    /// Finish the login started with `state` (once): where to go next.
    pub fn finish_login(&self, state: &str, now: DateTime<Utc>) -> Option<String> {
        let pending = lock(&self.logins).remove(state)?;
        (now - pending.started_at < Duration::minutes(LOGIN_MINUTES)).then_some(pending.next)
    }
}

/// 256 random bits, hex encoded.
pub fn random_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    openssl::rand::rand_bytes(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The value of cookie `name` in a request's `Cookie` headers.
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// A `Set-Cookie` value: HTTP-only, sent on same-site requests and
/// top-level navigations only (`SameSite=Lax`), `Secure` on HTTPS.
/// `max_age` 0 deletes the cookie.
pub fn set_cookie(name: &str, value: &str, max_age_secs: i64, secure: bool) -> String {
    format!(
        "{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}{}",
        if secure { "; Secure" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn token(expires_in_minutes: Option<i64>, now: DateTime<Utc>) -> UserToken {
        UserToken {
            access: "ghu_x".to_owned(),
            expires_at: expires_in_minutes.map(|m| now + Duration::minutes(m)),
            refresh: Some("ghr_x".to_owned()),
            refresh_expires_at: None,
        }
    }

    #[test]
    fn cookies_are_found_among_others() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; ekapkgs_session=abc ; b=2"),
        );
        headers.append(header::COOKIE, HeaderValue::from_static("c=3"));
        for (name, expected) in [
            ("ekapkgs_session", Some("abc")),
            ("a", Some("1")),
            ("c", Some("3")),
            ("ekapkgs", None),
            ("missing", None),
        ] {
            assert_eq!(cookie(&headers, name).as_deref(), expected, "{name}");
        }
        let mut empty = HeaderMap::new();
        empty.insert(header::COOKIE, HeaderValue::from_static("ekapkgs_session="));
        assert_eq!(cookie(&empty, SESSION_COOKIE), None);
    }

    #[test]
    fn set_cookie_flags() {
        assert_eq!(
            set_cookie("s", "v", 60, true),
            "s=v; Path=/; HttpOnly; SameSite=Lax; Max-Age=60; Secure"
        );
        assert_eq!(
            set_cookie("s", "", 0, false),
            "s=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0"
        );
    }

    #[test]
    fn random_tokens_are_long_and_distinct() {
        let a = random_token().unwrap();
        let b = random_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn token_refresh_windows() {
        let now = Utc::now();
        assert!(!token(None, now).needs_refresh(now));
        assert!(!token(Some(30), now).needs_refresh(now));
        assert!(token(Some(0), now).needs_refresh(now));
        assert!(token(Some(-5), now).needs_refresh(now));

        let mut t = token(Some(-5), now);
        assert!(t.can_refresh(now));
        t.refresh_expires_at = Some(now - Duration::minutes(1));
        assert!(!t.can_refresh(now));
        t.refresh = None;
        t.refresh_expires_at = None;
        assert!(!t.can_refresh(now));
    }

    #[test]
    fn sessions_expire_and_record_skips() {
        let sessions = Sessions::default();
        let now = Utc::now();
        let id = sessions
            .create(Session::new(
                "alice".to_owned(),
                None,
                None,
                token(None, now),
                now,
            ))
            .unwrap();
        assert_eq!(sessions.get(&id, now).unwrap().login, "alice");
        assert!(sessions.get("other", now).is_none());

        let a = PrKey::new("o", "r", 1);
        let b = PrKey::new("o", "r", 2);
        assert!(sessions.update(&id, |s| {
            s.skip(&a);
            s.skip(&b);
            s.skip(&a);
        }));
        assert_eq!(sessions.get(&id, now).unwrap().skipped, vec![b, a]);

        let later = now + Duration::days(SESSION_DAYS) + Duration::seconds(1);
        assert!(sessions.get(&id, later).is_none());
        // Expired sessions are dropped on access.
        assert!(sessions.get(&id, now).is_none());

        let id = sessions
            .create(Session::new(
                "bob".to_owned(),
                None,
                None,
                token(None, now),
                now,
            ))
            .unwrap();
        sessions.remove(&id);
        assert!(sessions.get(&id, now).is_none());
        assert!(!sessions.update(&id, |_| {}));
    }

    #[test]
    fn logins_finish_once_and_expire() {
        let sessions = Sessions::default();
        let now = Utc::now();
        sessions.start_login("s1", "/review".to_owned(), now);
        assert_eq!(sessions.finish_login("s1", now).as_deref(), Some("/review"));
        assert_eq!(sessions.finish_login("s1", now), None);

        sessions.start_login("s2", "/".to_owned(), now);
        let late = now + Duration::minutes(LOGIN_MINUTES);
        assert_eq!(sessions.finish_login("s2", late), None);
        assert_eq!(sessions.finish_login("unknown", now), None);
    }
}
