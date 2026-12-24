//! The GitHub REST calls of the review portal.
//!
//! Reads and the bot's writes (merge, close) use the GitHub App's
//! installation token (`ekapkgs_update::github::auth::token_for`); reviews
//! are posted with the reviewer's own user token. A non-success answer is an
//! [`ApiError`] carrying GitHub's status and message, so callers can tell a
//! refused merge (405) from a moved head (409) or throttling.

use std::fmt;

use anyhow::Context;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::PrKey;

pub const API: &str = "https://api.github.com";
/// Plain JSON.
pub const ACCEPT_JSON: &str = "application/vnd.github+json";
/// JSON with rendered Markdown (`body_html`) next to `body`.
const ACCEPT_FULL: &str = "application/vnd.github.full+json";
const API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = "ekapkgs-update-web";

/// Pages fetched at most from a paginated list (100 items each).
const MAX_PAGES: u32 = 5;

/// GitHub answered with a non-success status.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    /// GitHub's `message` (or the body), for display.
    pub message: String,
    pub rate_limited: bool,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitHub answered {}: {}", self.status, self.message)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// The first `ApiError` in an error's chain.
    pub fn find(err: &anyhow::Error) -> Option<&Self> {
        err.chain().find_map(|e| e.downcast_ref::<Self>())
    }
}

/// Whether an error is worth retrying later (network trouble, throttling,
/// GitHub's own errors), as opposed to a refusal.
pub fn is_transient(err: &anyhow::Error) -> bool {
    ApiError::find(err).is_none_or(|e| e.rate_limited || e.status.is_server_error())
}

async fn send(
    method: Method,
    url: &str,
    token: &str,
    accept: &str,
    body: Option<&Value>,
) -> anyhow::Result<reqwest::Response> {
    let mut request = ekapkgs_update::http::client()
        .request(method.clone(), url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", accept)
        .header("X-GitHub-Api-Version", API_VERSION)
        .header("Authorization", format!("Bearer {token}"));
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("{method} {url}"))?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let rate_limited = status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && (header("x-ratelimit-remaining").as_deref() == Some("0")
                || header("retry-after").is_some()));
    let text = response.text().await.unwrap_or_default();
    let message = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| ekapkgs_update::text::head(text.trim(), 300).to_owned());
    Err(anyhow::Error::new(ApiError {
        status,
        message,
        rate_limited,
    })
    .context(format!("{method} {url}")))
}

/// `GET url` decoded as `T`.
pub async fn get_json<T: DeserializeOwned>(
    url: &str,
    token: &str,
    accept: &str,
) -> anyhow::Result<T> {
    send(Method::GET, url, token, accept, None)
        .await?
        .json()
        .await
        .with_context(|| format!("decode {url}"))
}

/// Every item of a paginated list (up to [`MAX_PAGES`] pages).
async fn get_list<T: DeserializeOwned>(
    url: &str,
    token: &str,
    accept: &str,
) -> anyhow::Result<Vec<T>> {
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let sep = if url.contains('?') { '&' } else { '?' };
        let items: Vec<T> = get_json(
            &format!("{url}{sep}per_page=100&page={page}"),
            token,
            accept,
        )
        .await?;
        let count = items.len();
        all.extend(items);
        if count < 100 {
            break;
        }
    }
    Ok(all)
}

fn repo_url(key: &PrKey) -> String {
    format!("{API}/repos/{}/{}", key.owner, key.repo)
}

// ── Types (only the fields the portal uses) ─────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct User {
    pub login: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ref {
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Label {
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// A pull request (`GET /pulls/{n}`).
#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: i64,
    pub html_url: String,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub body_html: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub merged_by: Option<User>,
    pub head: Ref,
    pub base: Ref,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub mergeable_state: Option<String>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    #[serde(default)]
    pub commits: i64,
    #[serde(default)]
    pub additions: i64,
    #[serde(default)]
    pub deletions: i64,
    #[serde(default)]
    pub changed_files: i64,
}

/// A changed file (`GET /pulls/{n}/files`).
#[derive(Debug, Clone, Deserialize)]
pub struct PrFile {
    pub filename: String,
    #[serde(default)]
    pub previous_filename: Option<String>,
    pub status: String,
    #[serde(default)]
    pub additions: i64,
    #[serde(default)]
    pub deletions: i64,
    /// Missing for binary files and diffs GitHub considers too large.
    #[serde(default)]
    pub patch: Option<String>,
    #[serde(default)]
    pub blob_url: Option<String>,
}

/// A conversation comment (`GET /issues/{n}/comments`).
#[derive(Debug, Clone, Deserialize)]
pub struct IssueComment {
    pub id: i64,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub body_html: Option<String>,
    pub created_at: String,
    pub html_url: String,
}

/// A review (`GET /pulls/{n}/reviews`).
#[derive(Debug, Clone, Deserialize)]
pub struct Review {
    pub id: i64,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub body_html: Option<String>,
    pub state: String,
    #[serde(default)]
    pub submitted_at: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub commit_id: Option<String>,
}

/// An inline review comment (`GET /pulls/{n}/comments`).
#[derive(Debug, Clone, Deserialize)]
pub struct ReviewComment {
    #[serde(default)]
    pub pull_request_review_id: Option<i64>,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub body_html: Option<String>,
    pub path: String,
    #[serde(default)]
    pub line: Option<i64>,
    #[serde(default)]
    pub original_line: Option<i64>,
    pub created_at: String,
    pub html_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CheckApp {
    #[serde(default)]
    pub name: Option<String>,
}

/// A check run (`GET /commits/{sha}/check-runs`; the latest per check).
#[derive(Debug, Clone, Deserialize)]
pub struct CheckRun {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub app: Option<CheckApp>,
}

#[derive(Debug, Deserialize)]
struct CheckRuns {
    #[serde(default)]
    check_runs: Vec<CheckRun>,
}

/// A commit status (`GET /commits/{sha}/status`; the latest per context).
#[derive(Debug, Clone, Deserialize)]
pub struct CommitStatus {
    pub context: String,
    pub state: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub target_url: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CombinedStatus {
    #[serde(default)]
    statuses: Vec<CommitStatus>,
}

#[derive(Debug, Deserialize)]
struct Permission {
    permission: String,
}

#[derive(Debug, Deserialize)]
pub struct MergeResult {
    #[serde(default)]
    pub sha: Option<String>,
}

// ── Reads ───────────────────────────────────────────────────────────────

pub async fn pull_request(key: &PrKey, token: &str) -> anyhow::Result<PullRequest> {
    get_json(
        &format!("{}/pulls/{}", repo_url(key), key.number),
        token,
        ACCEPT_FULL,
    )
    .await
}

pub async fn files(key: &PrKey, token: &str) -> anyhow::Result<Vec<PrFile>> {
    get_list(
        &format!("{}/pulls/{}/files", repo_url(key), key.number),
        token,
        ACCEPT_JSON,
    )
    .await
}

pub async fn issue_comments(key: &PrKey, token: &str) -> anyhow::Result<Vec<IssueComment>> {
    get_list(
        &format!("{}/issues/{}/comments", repo_url(key), key.number),
        token,
        ACCEPT_FULL,
    )
    .await
}

pub async fn reviews(key: &PrKey, token: &str) -> anyhow::Result<Vec<Review>> {
    get_list(
        &format!("{}/pulls/{}/reviews", repo_url(key), key.number),
        token,
        ACCEPT_FULL,
    )
    .await
}

pub async fn review_comments(key: &PrKey, token: &str) -> anyhow::Result<Vec<ReviewComment>> {
    get_list(
        &format!("{}/pulls/{}/comments", repo_url(key), key.number),
        token,
        ACCEPT_FULL,
    )
    .await
}

/// The check runs and commit statuses of `sha`.
pub async fn checks(
    key: &PrKey,
    sha: &str,
    token: &str,
) -> anyhow::Result<(Vec<CheckRun>, Vec<CommitStatus>)> {
    let runs_url = format!(
        "{}/commits/{sha}/check-runs?per_page=100&filter=latest",
        repo_url(key)
    );
    let status_url = format!("{}/commits/{sha}/status?per_page=100", repo_url(key));
    let (runs, status) = tokio::join!(
        get_json::<CheckRuns>(&runs_url, token, ACCEPT_JSON),
        get_json::<CombinedStatus>(&status_url, token, ACCEPT_JSON),
    );
    Ok((runs?.check_runs, status?.statuses))
}

/// `login`'s permission on the repository: `admin`, `write`, `read` or
/// `none` (`maintain` counts as `write`, `triage` as `read`).
pub async fn permission(key: &PrKey, login: &str, token: &str) -> anyhow::Result<String> {
    let url = format!("{}/collaborators/{login}/permission", repo_url(key));
    match get_json::<Permission>(&url, token, ACCEPT_JSON).await {
        Ok(p) => Ok(p.permission),
        // Not a collaborator (and not an organization member with access).
        Err(e) if ApiError::find(&e).is_some_and(|a| a.status == StatusCode::NOT_FOUND) => {
            Ok("none".to_owned())
        },
        Err(e) => Err(e),
    }
}

// ── Writes ──────────────────────────────────────────────────────────────

/// Post a review (`APPROVE`, `REQUEST_CHANGES` or `COMMENT`) of `commit_id`
/// with the reviewer's token.
pub async fn create_review(
    key: &PrKey,
    event: &str,
    body: &str,
    commit_id: &str,
    user_token: &str,
) -> anyhow::Result<()> {
    let mut payload = json!({ "event": event, "commit_id": commit_id });
    if !body.is_empty() {
        payload["body"] = Value::String(body.to_owned());
    }
    send(
        Method::POST,
        &format!("{}/pulls/{}/reviews", repo_url(key), key.number),
        user_token,
        ACCEPT_JSON,
        Some(&payload),
    )
    .await?;
    Ok(())
}

/// Merge the PR at `sha` (GitHub refuses with 409 when the head moved).
pub async fn merge(
    key: &PrKey,
    sha: &str,
    method: &str,
    token: &str,
) -> anyhow::Result<MergeResult> {
    send(
        Method::PUT,
        &format!("{}/pulls/{}/merge", repo_url(key), key.number),
        token,
        ACCEPT_JSON,
        Some(&json!({ "merge_method": method, "sha": sha })),
    )
    .await?
    .json()
    .await
    .context("decode merge result")
}

pub async fn comment(key: &PrKey, body: &str, token: &str) -> anyhow::Result<()> {
    send(
        Method::POST,
        &format!("{}/issues/{}/comments", repo_url(key), key.number),
        token,
        ACCEPT_JSON,
        Some(&json!({ "body": body })),
    )
    .await?;
    Ok(())
}

pub async fn close(key: &PrKey, token: &str) -> anyhow::Result<()> {
    send(
        Method::PATCH,
        &format!("{}/pulls/{}", repo_url(key), key.number),
        token,
        ACCEPT_JSON,
        Some(&json!({ "state": "closed" })),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn api_error(status: u16, rate_limited: bool) -> anyhow::Error {
        anyhow::Error::new(ApiError {
            status: StatusCode::from_u16(status).unwrap(),
            message: "m".to_owned(),
            rate_limited,
        })
        .context("PUT x")
    }

    #[test]
    fn transient_errors() {
        assert!(is_transient(&anyhow::anyhow!("connection reset")));
        assert!(is_transient(&api_error(502, false)));
        assert!(is_transient(&api_error(403, true)));
        assert!(!is_transient(&api_error(403, false)));
        assert!(!is_transient(&api_error(405, false)));
        assert!(!is_transient(&api_error(409, false)));
        assert_eq!(
            ApiError::find(&api_error(409, false)).map(|e| e.status.as_u16()),
            Some(409)
        );
    }

    #[test]
    fn pull_requests_decode_without_optional_fields() {
        let pr: PullRequest = serde_json::from_value(serde_json::json!({
            "number": 7,
            "html_url": "https://github.com/o/r/pull/7",
            "title": "hello: 1 -> 2",
            "state": "open",
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z",
            "head": { "ref": "update/hello/2", "sha": "abc" },
            "base": { "ref": "master", "sha": "def" }
        }))
        .unwrap();
        assert_eq!(pr.head.ref_name, "update/hello/2");
        assert!(!pr.merged && !pr.draft);
        assert_eq!(pr.mergeable, None);
        assert!(pr.labels.is_empty());
    }
}
