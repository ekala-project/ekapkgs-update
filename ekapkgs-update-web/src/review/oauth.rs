//! Logging reviewers in with the GitHub App's user authorization (the web
//! application flow): `/auth/login` sends the browser to GitHub, GitHub
//! sends it back to `/auth/callback` with a code, which is exchanged (with
//! the app's client secret) for a user access token.
//!
//! The app's callback URL (its settings, "Callback URL") must be
//! `<public url>/auth/callback`.

use anyhow::{Context, bail};
use chrono::{DateTime, Duration, Utc};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;

use super::session::UserToken;

const AUTHORIZE_URL: &str = "https://github.com/login/oauth/authorize";
const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";

/// Where a login returns to when it names no (valid) page.
pub const DEFAULT_NEXT: &str = "/review";

/// The app's OAuth side.
#[derive(Clone, Debug)]
pub struct OAuthApp {
    pub client_id: String,
    pub client_secret: String,
    /// `<public url>/auth/callback`
    pub redirect_uri: String,
}

/// The GitHub account behind a user token.
#[derive(Debug, Deserialize)]
pub struct GithubUser {
    pub login: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

impl OAuthApp {
    /// GitHub's authorization page for a login identified by `state`.
    pub fn authorize_url(&self, state: &str) -> String {
        Url::parse_with_params(
            AUTHORIZE_URL,
            [
                ("client_id", self.client_id.as_str()),
                ("redirect_uri", self.redirect_uri.as_str()),
                ("state", state),
                ("allow_signup", "false"),
            ],
        )
        .map_or_else(|_| AUTHORIZE_URL.to_owned(), String::from)
    }

    /// Exchange the callback's `code` for a user token.
    pub async fn exchange(&self, code: &str) -> anyhow::Result<UserToken> {
        self.token_request(&[
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
            ("code", code),
            ("redirect_uri", self.redirect_uri.as_str()),
        ])
        .await
        .context("exchange the GitHub authorization code")
    }

    /// A new user token from a refresh token.
    pub async fn refresh(&self, refresh_token: &str) -> anyhow::Result<UserToken> {
        self.token_request(&[
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.as_str()),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ])
        .await
        .context("refresh the GitHub user token")
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> anyhow::Result<UserToken> {
        let response = ekapkgs_update::http::client()
            .post(TOKEN_URL)
            .header("Accept", "application/json")
            .header("User-Agent", "ekapkgs-update-web")
            .form(form)
            .send()
            .await
            .with_context(|| format!("POST {TOKEN_URL}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("POST {TOKEN_URL}: HTTP {status}");
        }
        let body: Value = response.json().await.context("decode token response")?;
        parse_token_response(&body, Utc::now())
    }
}

/// The token in a token endpoint answer. GitHub reports errors with status
/// 200 and an `error` field.
pub fn parse_token_response(body: &Value, now: DateTime<Utc>) -> anyhow::Result<UserToken> {
    if let Some(error) = body.get("error").and_then(Value::as_str) {
        let description = body
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or(error);
        bail!("GitHub refused the login: {description}");
    }
    let access = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .context("GitHub's answer has no access token")?;
    let seconds = |key: &str| {
        body.get(key)
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .map(|s| now + Duration::seconds(s))
    };
    Ok(UserToken {
        access: access.to_owned(),
        expires_at: seconds("expires_in"),
        refresh: body
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned),
        refresh_expires_at: seconds("refresh_token_expires_in"),
    })
}

/// The account a user token belongs to.
pub async fn fetch_user(token: &str) -> anyhow::Result<GithubUser> {
    super::github::get_json(
        &format!("{}/user", super::github::API),
        token,
        super::github::ACCEPT_JSON,
    )
    .await
}

/// The page to return to after logging in: a path on this site, else
/// [`DEFAULT_NEXT`]. Anything that could leave the site (`//host`, `/\host`,
/// a scheme, control characters) is refused.
pub fn safe_next(next: Option<&str>) -> String {
    match next.map(str::trim) {
        Some(n)
            if n.starts_with('/')
                && !n.starts_with("//")
                && !n.starts_with("/\\")
                && !n.starts_with("/auth/")
                && !n.chars().any(|c| c.is_control() || c == '\\') =>
        {
            n.to_owned()
        },
        _ => DEFAULT_NEXT.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn next_pages_stay_on_the_site() {
        for (input, expected) in [
            (None, DEFAULT_NEXT),
            (Some(""), DEFAULT_NEXT),
            (Some("/review/o/r/1"), "/review/o/r/1"),
            (Some("/packages?q=x"), "/packages?q=x"),
            (Some("/"), "/"),
            (Some("//evil.example"), DEFAULT_NEXT),
            (Some("/\\evil.example"), DEFAULT_NEXT),
            (Some("https://evil.example/"), DEFAULT_NEXT),
            (Some("javascript:alert(1)"), DEFAULT_NEXT),
            (Some("/a\\b"), DEFAULT_NEXT),
            (Some("/a\nb"), DEFAULT_NEXT),
            (Some("/auth/login"), DEFAULT_NEXT),
        ] {
            assert_eq!(safe_next(input), expected, "{input:?}");
        }
    }

    #[test]
    fn authorize_url_carries_the_login() {
        let app = OAuthApp {
            client_id: "Iv1.abc".to_owned(),
            client_secret: "secret".to_owned(),
            redirect_uri: "https://updates.example.org/auth/callback".to_owned(),
        };
        let url = Url::parse(&app.authorize_url("st&ate")).unwrap();
        assert_eq!(url.host_str(), Some("github.com"));
        let params: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(params.contains(&("client_id".to_owned(), "Iv1.abc".to_owned())));
        assert!(params.contains(&("state".to_owned(), "st&ate".to_owned())));
        assert!(params.contains(&(
            "redirect_uri".to_owned(),
            "https://updates.example.org/auth/callback".to_owned()
        )));
        assert!(!url.as_str().contains("secret"));
    }

    #[test]
    fn token_responses() {
        let now = Utc::now();
        let expiring = parse_token_response(
            &json!({
                "access_token": "ghu_a",
                "expires_in": 28800,
                "refresh_token": "ghr_b",
                "refresh_token_expires_in": 15_897_600,
                "token_type": "bearer"
            }),
            now,
        )
        .unwrap();
        assert_eq!(expiring.access, "ghu_a");
        assert_eq!(expiring.expires_at, Some(now + Duration::hours(8)));
        assert_eq!(expiring.refresh.as_deref(), Some("ghr_b"));
        assert!(expiring.refresh_expires_at.is_some());

        let lasting = parse_token_response(&json!({ "access_token": "ghu_c" }), now).unwrap();
        assert_eq!(lasting.expires_at, None);
        assert_eq!(lasting.refresh, None);

        let refused = parse_token_response(
            &json!({
                "error": "bad_verification_code",
                "error_description": "The code passed is incorrect or expired."
            }),
            now,
        )
        .unwrap_err();
        assert!(refused.to_string().contains("incorrect or expired"));
        assert!(parse_token_response(&json!({ "access_token": "" }), now).is_err());
    }
}
