//! GitHub API integration and utilities

pub mod app;
pub mod auth;
pub mod webhook;

use std::sync::OnceLock;

use anyhow::Context;
use regex::Regex;
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;

use crate::vcs_sources::HttpStatusError;
use tracing::debug;

pub mod existing_prs;

/// User-Agent value sent with every GitHub API request.
const GITHUB_USER_AGENT: &str = "ekapkgs-update";
/// Value of the `Accept` header recommended by the GitHub REST API docs.
const GITHUB_ACCEPT: &str = "application/vnd.github+json";
/// Value of the `X-GitHub-Api-Version` header pinning the API version.
const GITHUB_API_VERSION: &str = "2022-11-28";

/// Build a `RequestBuilder` pre-configured with the GitHub-specific headers
/// (`User-Agent`, `Accept`, `X-GitHub-Api-Version`) and, when supplied, a
/// `Bearer` `Authorization` header.
///
/// This consolidates the three repeated header sets into one place so the
/// API-version and accept-type strings only ever live in one location.
///
/// # Arguments
/// * `client` - HTTP client to use
/// * `method` - GitHub-style method selector (`Method::Get` or `Method::Post`)
/// * `url` - Fully-qualified request URL
/// * `token` - Optional GitHub personal access token; when `Some`, an `Authorization: Bearer
///   <token>` header is attached
fn github_request_builder(
    client: &Client,
    method: reqwest::Method,
    url: &str,
    token: Option<&str>,
) -> RequestBuilder {
    let mut request = client
        .request(method, url)
        .header("User-Agent", GITHUB_USER_AGENT)
        .header("Accept", GITHUB_ACCEPT)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION);

    if let Some(token_str) = token {
        request = request.header("Authorization", format!("Bearer {token_str}"));
    }

    request
}

/// GitHub release information from the API
#[derive(Debug, Deserialize)]
pub struct GithubRelease {
    pub tag_name: String,
    pub prerelease: bool,
    /// Unpublished; only listed to accounts with push access, and its tag
    /// may not exist yet.
    #[serde(default)]
    pub draft: bool,
}

/// Represents a GitHub repository with owner and name
#[derive(Debug)]
pub struct GithubRepo {
    pub owner: String,
    pub repo: String,
}

/// GitHub tag information from the API
#[derive(Debug, Deserialize)]
pub struct GithubTag {
    pub name: String,
}

/// GitHub PR creation response from the API
#[derive(Debug, Deserialize)]
pub struct GithubPullRequest {
    pub html_url: String,
    pub number: i64,
}

/// Detailed PR info returned by the single-PR endpoint.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct GithubPullRequestDetail {
    pub number: i64,
    pub html_url: String,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    pub head: GithubPrRef,
    pub base: GithubPrRef,
    pub mergeable: Option<bool>,
    /// Number of commits on the PR.
    #[serde(default)]
    pub commits: Option<u64>,
    /// The PR's author (`None` for a deleted account).
    #[serde(default)]
    pub user: Option<GithubPrUser>,
}

/// The account that opened a PR.
#[derive(Debug, Deserialize)]
pub struct GithubPrUser {
    pub login: String,
}

/// A git ref (head or base) on a PR.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct GithubPrRef {
    /// Branch name (e.g. `update/hello/2.0`).
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// Full commit SHA.
    pub sha: String,
    /// Repository the ref lives in (`None` when it was deleted).
    #[serde(default)]
    pub repo: Option<GithubPrRepo>,
}

/// The repository of a PR's head or base.
#[derive(Debug, Deserialize)]
pub struct GithubPrRepo {
    /// `owner/repo`.
    pub full_name: String,
}

/// A file changed in a pull request.
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct GithubPrFile {
    pub filename: String,
    pub status: String,
}

/// Parse GitHub URL to extract owner and repo
///
/// Supports various GitHub URL formats:
/// - HTTPS: `https://github.com/owner/repo`
/// - SSH: `git@github.com:owner/repo.git`
/// - With paths: `https://github.com/owner/repo/archive/v1.0.0.tar.gz`
///
/// # Arguments
/// * `url` - GitHub URL to parse
///
/// # Returns
/// `Some(GithubRepo)` if the URL is a valid GitHub URL, `None` otherwise
///
/// # Example
/// ```
/// use ekapkgs_update::github::parse_github_url;
///
/// let repo = parse_github_url("https://github.com/owner/repo").unwrap();
/// assert_eq!(repo.owner, "owner");
/// assert_eq!(repo.repo, "repo");
/// ```
pub fn parse_github_url(url: &str) -> Option<GithubRepo> {
    static GITHUB_URL_REGEX: OnceLock<Regex> = OnceLock::new();
    let github_regex = GITHUB_URL_REGEX.get_or_init(|| {
        // `downloads/` is GitHub's retired file hosting
        // (`github.com/downloads/<owner>/<repo>/<file>`). `.git` only ends
        // the repo name as a suffix: `notofonts.github.io` is a repo name.
        // API URLs (`api.github.com/repos/<owner>/<repo>/tarball/<ref>`) put
        // the repo after `repos/`.
        Regex::new(
            r"(?:api\.github\.com/repos/|github\.com[:/](?:downloads/)?)([^/]+)/([^/]+?)(?:\.git)?(?:/|$)",
        )
            .expect("hard-coded GitHub URL regex must compile")
    });
    let caps = github_regex.captures(url)?;

    Some(GithubRepo {
        owner: caps.get(1)?.as_str().to_owned(),
        repo: caps.get(2)?.as_str().to_owned(),
    })
}

/// Fetch tags from GitHub API
///
/// Retrieves all tags from a repository.
/// Tags are returned in reverse chronological order (newest first).
///
/// # Arguments
/// * `owner` - Repository owner/organization
/// * `repo` - Repository name
/// * `token` - Optional GitHub personal access token for authentication
///
/// # Returns
/// A vector of tags, or an empty vector if no tags exist
pub async fn fetch_github_tags(
    owner: &str,
    repo: &str,
    token: Option<&str>,
) -> anyhow::Result<Vec<GithubTag>> {
    let tags = fetch_paginated(owner, repo, "tags", "GitHub tags API request", token).await?;
    debug!("Fetched {} total tags for {}/{}", tags.len(), owner, repo);
    Ok(tags)
}

/// Pages of `GET /repos/{owner}/{repo}/{endpoint}` at 100 items each, up to
/// [`MAX_PAGES`] pages, newest first (the order of both list endpoints).
async fn fetch_paginated<T: serde::de::DeserializeOwned>(
    owner: &str,
    repo: &str,
    endpoint: &str,
    what: &'static str,
    token: Option<&str>,
) -> anyhow::Result<Vec<T>> {
    const PER_PAGE: usize = 100;
    let client = crate::http::client();
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let url = format!(
            "https://api.github.com/repos/{owner}/{repo}/{endpoint}?per_page={PER_PAGE}&page={page}"
        );
        debug!("Fetching {} from {} (page {})", endpoint, url, page);

        let response = github_request_builder(&client, reqwest::Method::GET, &url, token)
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if !response.status().is_success() {
            return Err(HttpStatusError::from_response(what, &response).into());
        }
        let items: Vec<T> = response
            .json()
            .await
            .with_context(|| format!("decode JSON from {url}"))?;
        let count = items.len();
        all.extend(items);
        if count < PER_PAGE {
            break;
        }
    }
    Ok(all)
}

/// Cap on list pagination (1000 tags or releases), against runaway paging.
const MAX_PAGES: u32 = 10;

/// Fetch all releases from GitHub API
///
/// Retrieves the repository's releases (paginated, up to 1000).
/// Releases are returned in reverse chronological order (newest first).
///
/// # Arguments
/// * `owner` - Repository owner/organization
/// * `repo` - Repository name
/// * `token` - Optional GitHub personal access token for authentication
///
/// # Returns
/// A vector of releases
pub async fn fetch_github_releases(
    owner: &str,
    repo: &str,
    token: Option<&str>,
) -> anyhow::Result<Vec<GithubRelease>> {
    fetch_paginated(
        owner,
        repo,
        "releases",
        "GitHub releases API request",
        token,
    )
    .await
}

/// Fetch the release published for one tag (`GET /repos/{o}/{r}/releases/tags/{tag}`).
///
/// Returns `None` when the tag has no release (404): a bare tag.
pub async fn fetch_github_release_by_tag(
    owner: &str,
    repo: &str,
    tag: &str,
    token: Option<&str>,
) -> anyhow::Result<Option<GithubRelease>> {
    let mut url = reqwest::Url::parse("https://api.github.com/repos")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("GitHub API URL cannot have path segments"))?
        .extend([owner, repo, "releases", "tags", tag]);

    debug!("Fetching release for tag from {}", url);

    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::GET, url.as_str(), token)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(HttpStatusError::from_response("GitHub release API request", &response).into());
    }
    let release: GithubRelease = response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))?;
    Ok(Some(release))
}

/// Whether the repository has published any release, prereleases included
/// (`GET /repos/{o}/{r}/releases?per_page=1`; drafts are only listed to
/// collaborators). `false` for projects that only push tags.
pub async fn has_published_releases(
    owner: &str,
    repo: &str,
    token: Option<&str>,
) -> anyhow::Result<bool> {
    let mut url = reqwest::Url::parse("https://api.github.com/repos")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("GitHub API URL cannot have path segments"))?
        .extend([owner, repo, "releases"]);
    url.query_pairs_mut().append_pair("per_page", "1");

    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::GET, url.as_str(), token)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !response.status().is_success() {
        return Err(
            HttpStatusError::from_response("GitHub releases API request", &response).into(),
        );
    }
    let releases: Vec<serde_json::Value> = response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))?;
    Ok(!releases.is_empty())
}

/// Create a pull request on GitHub
///
/// # Arguments
/// * `owner` - Repository owner/organization
/// * `repo` - Repository name
/// * `title` - PR title
/// * `body` - PR description/body
/// * `head` - Branch name containing the changes (e.g., "update/foo-1.2.3")
/// * `base` - Target branch to merge into (e.g., "main" or "master")
/// * `token` - GitHub personal access token for authentication
///
/// # Returns
/// The created pull request information (URL and number)
pub async fn create_pull_request(
    owner: &str,
    repo: &str,
    title: &str,
    body: &str,
    head: &str,
    base: &str,
    token: &str,
) -> anyhow::Result<GithubPullRequest> {
    create_pull_request_with_options(owner, repo, title, body, head, base, token, false).await
}

pub async fn create_pull_request_with_options(
    owner: &str,
    repo: &str,
    title: &str,
    body: &str,
    head: &str,
    base: &str,
    token: &str,
    draft: bool,
) -> anyhow::Result<GithubPullRequest> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls");

    debug!("Creating PR at {} (draft: {})", url, draft);

    let client = crate::http::client();
    let request_body = serde_json::json!({
        "title": title,
        "body": body,
        "head": head,
        "base": base,
        "draft": draft,
    });

    let response = github_request_builder(&client, reqwest::Method::POST, &url, Some(token))
        .json(&request_body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let error_text = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub PR creation failed with status {status}: {error_text}");
    }

    let pr: GithubPullRequest = response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))?;
    debug!("Created PR #{}: {}", pr.number, pr.html_url);

    Ok(pr)
}

/// Find the open pull request whose head is `head` (`owner:branch`).
pub async fn find_open_pull_request(
    owner: &str,
    repo: &str,
    head: &str,
    token: &str,
) -> anyhow::Result<Option<GithubPullRequest>> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls");
    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::GET, &url, Some(token))
        .query(&[("head", head), ("state", "open")])
        .send()
        .await
        .with_context(|| format!("GET {url}?head={head}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub PR lookup failed with status {status}: {body}");
    }

    let prs: Vec<GithubPullRequest> = response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))?;
    Ok(prs.into_iter().next())
}

/// Replace the title and body of an existing pull request.
pub async fn update_pull_request(
    owner: &str,
    repo: &str,
    pr_number: i64,
    title: &str,
    body: &str,
    token: &str,
) -> anyhow::Result<GithubPullRequest> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{pr_number}");
    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::PATCH, &url, Some(token))
        .json(&serde_json::json!({ "title": title, "body": body }))
        .send()
        .await
        .with_context(|| format!("PATCH {url}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub PR update failed with status {status}: {body}");
    }

    response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))
}

/// Add `labels` to a pull request (the issues labels API; labels it
/// already has are kept, and GitHub creates missing labels).
pub async fn add_labels(
    owner: &str,
    repo: &str,
    pr_number: i64,
    labels: &[&str],
    token: &str,
) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/issues/{pr_number}/labels");
    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::POST, &url, Some(token))
        .json(&serde_json::json!({ "labels": labels }))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub label request failed with status {status}: {body}");
    }
    Ok(())
}

/// Fetch details for a single pull request.
pub async fn get_pull_request(
    owner: &str,
    repo: &str,
    pr_number: u64,
    token: Option<&str>,
) -> anyhow::Result<GithubPullRequestDetail> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{pr_number}");
    debug!("Fetching PR details from {}", url);

    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::GET, &url, token)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub PR fetch failed with status {status}: {body}");
    }

    response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))
}

/// Whether a pull request is open, closed or merged (`GET /pulls/{n}`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct GithubPullRequestState {
    /// `open` or `closed`.
    pub state: String,
    /// Closed by a merge.
    #[serde(default)]
    pub merged: bool,
}

/// Fetch the state of pull request `pr_number`. A non-success status is an
/// [`HttpStatusError`] (with the rate-limit headers taken into account), so
/// callers can tell a rate limit from a missing PR.
pub async fn get_pull_request_state(
    owner: &str,
    repo: &str,
    pr_number: i64,
    token: &str,
) -> anyhow::Result<GithubPullRequestState> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{pr_number}");
    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::GET, &url, Some(token))
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !response.status().is_success() {
        let err = HttpStatusError::from_response("GitHub pull request lookup", &response);
        return Err(anyhow::Error::new(err).context(format!("GET {url}")));
    }
    response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))
}

/// List files changed by a pull request.
pub async fn get_pull_request_files(
    owner: &str,
    repo: &str,
    pr_number: u64,
    token: Option<&str>,
) -> anyhow::Result<Vec<GithubPrFile>> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{pr_number}/files");
    debug!("Fetching PR files from {}", url);

    let client = crate::http::client();
    let mut all_files = Vec::new();
    let mut page = 1u32;

    loop {
        let response = github_request_builder(&client, reqwest::Method::GET, &url, token)
            .query(&[("per_page", "100"), ("page", &page.to_string())])
            .send()
            .await
            .with_context(|| format!("GET {url}?page={page}"))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response
                .text()
                .await
                .with_context(|| format!("read error body from {url}"))?;
            anyhow::bail!("GitHub PR files fetch failed with status {status}: {body}");
        }

        let files: Vec<GithubPrFile> = response
            .json()
            .await
            .with_context(|| format!("decode JSON from {url}"))?;
        let count = files.len();
        all_files.extend(files);

        if count < 100 {
            break;
        }
        page += 1;
    }

    Ok(all_files)
}

/// Create a review on a pull request.
///
/// `event` should be one of `"APPROVE"`, `"REQUEST_CHANGES"`, or `"COMMENT"`.
pub async fn create_pull_request_review(
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
    event: &str,
    token: &str,
) -> anyhow::Result<()> {
    create_pull_request_review_with_comments(owner, repo, pr_number, body, event, &[], token).await
}

/// An inline comment to attach to a PR review.
#[derive(Debug, Clone)]
pub struct ReviewComment {
    /// File path relative to the repo root.
    pub path: String,
    /// Line number in the *new* version of the file to comment on.
    pub line: u64,
    /// Comment body (Markdown).
    pub body: String,
}

/// Create a review on a pull request, optionally with inline comments.
///
/// `event` should be one of `"APPROVE"`, `"REQUEST_CHANGES"`, or `"COMMENT"`.
pub async fn create_pull_request_review_with_comments(
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
    event: &str,
    comments: &[ReviewComment],
    token: &str,
) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{pr_number}/reviews");
    debug!(
        "Creating PR review at {} (event: {}, {} inline comment(s))",
        url,
        event,
        comments.len()
    );

    let client = crate::http::client();
    let comments_json: Vec<serde_json::Value> = comments
        .iter()
        .map(|c| {
            serde_json::json!({
                "path": c.path,
                "line": c.line,
                "body": c.body,
            })
        })
        .collect();

    let mut request_body = serde_json::json!({
        "body": body,
        "event": event,
    });
    if !comments_json.is_empty() {
        request_body["comments"] = serde_json::Value::Array(comments_json);
    }

    let response = github_request_builder(&client, reqwest::Method::POST, &url, Some(token))
        .json(&request_body)
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let error_text = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub PR review creation failed with status {status}: {error_text}");
    }

    Ok(())
}

/// Merge a pull request using the merge API.
///
/// `merge_method` should be one of `"merge"`, `"squash"`, or `"rebase"`.
pub async fn merge_pull_request(
    owner: &str,
    repo: &str,
    pr_number: u64,
    merge_method: &str,
    head_sha: &str,
    token: &str,
) -> anyhow::Result<()> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/pulls/{pr_number}/merge");
    debug!(
        "Merging PR #{} at {} (method: {})",
        pr_number, url, merge_method
    );

    let client = crate::http::client();
    // `sha`: GitHub refuses the merge (409) when the PR's head has moved
    // since, so commits pushed after the review are never merged unreviewed.
    let request_body = serde_json::json!({
        "merge_method": merge_method,
        "sha": head_sha,
    });

    let response = github_request_builder(&client, reqwest::Method::PUT, &url, Some(token))
        .json(&request_body)
        .send()
        .await
        .with_context(|| format!("PUT {url}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let error_text = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub PR merge failed with status {status}: {error_text}");
    }

    debug!("PR #{} merged successfully", pr_number);
    Ok(())
}

/// Ensure a fork of the given repository exists for the authenticated user.
///
/// If the fork already exists, this is a no-op. Otherwise, creates a new fork
/// via the GitHub API. Returns the clone URL of the fork.
///
/// GitHub's fork API is idempotent — calling it when a fork already exists
/// returns the existing fork rather than creating a duplicate.
/// What the API says about a repository (the pre-flight check's view).
#[derive(Debug, Clone, Deserialize)]
pub struct RepoInfo {
    pub full_name: String,
    #[serde(default)]
    pub fork: bool,
    /// The repository it was forked from (forks only).
    #[serde(default)]
    pub parent: Option<RepoParent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoParent {
    pub full_name: String,
}

/// Fetch `owner/repo`, plus the token's classic OAuth scopes when GitHub
/// reports them (`X-OAuth-Scopes`: classic personal access tokens; `None`
/// for fine-grained tokens and installation tokens). A non-success status is
/// an [`HttpStatusError`].
pub async fn get_repo_info(
    owner: &str,
    repo: &str,
    token: &str,
) -> anyhow::Result<(RepoInfo, Option<Vec<String>>)> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}");
    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::GET, &url, Some(token))
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !response.status().is_success() {
        let err = HttpStatusError::from_response("GitHub repository lookup", &response);
        return Err(anyhow::Error::new(err).context(format!("GET {url}")));
    }
    let scopes = response
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .map(parse_oauth_scopes);
    let info = response
        .json()
        .await
        .with_context(|| format!("decode JSON from {url}"))?;
    Ok((info, scopes))
}

/// `X-OAuth-Scopes: repo, workflow` → `["repo", "workflow"]`.
pub fn parse_oauth_scopes(header: &str) -> Vec<String> {
    header
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub async fn ensure_fork_exists(owner: &str, repo: &str, token: &str) -> anyhow::Result<String> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}/forks");
    debug!("Ensuring fork exists for {}/{}", owner, repo);

    let client = crate::http::client();
    let response = github_request_builder(&client, reqwest::Method::POST, &url, Some(token))
        .json(&serde_json::json!({}))
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    // 202 = fork created, 200 = fork already existed
    let status = response.status();
    if !status.is_success() && status.as_u16() != 202 {
        let error_text = response
            .text()
            .await
            .with_context(|| format!("read error body from {url}"))?;
        anyhow::bail!("GitHub fork creation failed with status {status}: {error_text}");
    }

    #[derive(Deserialize)]
    struct ForkResponse {
        clone_url: String,
        full_name: String,
    }

    let fork: ForkResponse = response.json().await.context("parse fork response JSON")?;

    debug!("Fork available: {} ({})", fork.full_name, fork.clone_url);
    Ok(fork.clone_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    pub use crate::vcs_sources::extract_version_from_tag;

    /// Helper for testing URL parsing with expected owner/repo values.
    ///
    /// Asserts that the URL parses successfully and returns the parsed repo
    /// for further assertions.
    fn assert_parses_to(url: &str, expected_owner: &str, expected_repo: &str) {
        let repo = parse_github_url(url).expect("URL should parse successfully");
        assert_eq!(repo.owner, expected_owner);
        assert_eq!(repo.repo, expected_repo);
    }

    #[test]
    fn test_parse_github_url_https() {
        assert_parses_to("https://github.com/owner/repo", "owner", "repo");
    }

    #[test]
    fn test_parse_github_url_git() {
        assert_parses_to("git@github.com:owner/repo.git", "owner", "repo");
    }

    #[test]
    fn test_parse_github_url_with_path() {
        assert_parses_to(
            "https://github.com/owner/repo/archive/v1.0.0.tar.gz",
            "owner",
            "repo",
        );
    }

    #[test]
    fn test_parse_github_url_shapes() {
        for (url, owner, repo) in [
            ("https://github.com/owner/repo.git", "owner", "repo"),
            ("https://github.com/owner/repo.git/", "owner", "repo"),
            (
                "https://github.com/notofonts/notofonts.github.io/releases/download/x.zip",
                "notofonts",
                "notofonts.github.io",
            ),
            (
                "https://github.com/owner/repo.github",
                "owner",
                "repo.github",
            ),
            (
                "https://github.com/downloads/petdance/tidyp/tidyp-1.04.tar.gz",
                "petdance",
                "tidyp",
            ),
        ] {
            assert_parses_to(url, owner, repo);
        }
    }

    #[test]
    fn test_parse_github_url_invalid() {
        let url = "https://gitlab.com/owner/repo";
        let result = parse_github_url(url);
        assert!(result.is_none());
    }

    #[test]
    fn test_extract_version_from_tag_names_with_digits() {
        let cases = [
            ("e2fsprogs-v1.47.0", "1.47.0"),
            ("x264-r3108", "3108"),
            ("icu4c-74_2", "74_2"),
            ("v8-12.0.1", "12.0.1"),
            ("python3.12-3.12.1", "3.12.1"),
            ("lua5.4-5.4.6", "5.4.6"),
            ("lz4-1.9.4", "1.9.4"),
            ("gtk4-4.12.0", "4.12.0"),
            ("py3_2.0", "2.0"),
            ("release/v2.3.4", "2.3.4"),
            ("1.2.3-rc-1", "1.2.3-rc-1"),
            ("2024-01-15", "2024-01-15"),
            ("v1-2", "1-2"),
            ("foo1.2", "1.2"),
            ("stable", "stable"),
        ];
        for (tag, expected) in cases {
            assert_eq!(extract_version_from_tag(tag), expected, "{tag}");
        }
    }

    #[test]
    fn test_extract_version_from_tag_v_prefix() {
        assert_eq!(extract_version_from_tag("v1.0.0"), "1.0.0");
        assert_eq!(extract_version_from_tag("v2.3.4"), "2.3.4");
    }

    #[test]
    fn test_extract_version_from_tag_release_prefix() {
        assert_eq!(extract_version_from_tag("release-1.0.0"), "1.0.0");
        assert_eq!(extract_version_from_tag("release-2.3.4"), "2.3.4");
    }

    #[test]
    fn test_extract_version_from_tag_version_prefix() {
        assert_eq!(extract_version_from_tag("version-1.2.3"), "1.2.3");
        assert_eq!(extract_version_from_tag("version-4.5.6"), "4.5.6");
    }

    #[test]
    fn test_extract_version_from_tag_no_prefix() {
        assert_eq!(extract_version_from_tag("1.0.0"), "1.0.0");
        assert_eq!(extract_version_from_tag("2.3.4"), "2.3.4");
    }

    #[test]
    fn test_extract_version_from_tag_complex_prefix() {
        assert_eq!(extract_version_from_tag("foo-bar-1.0.0"), "1.0.0");
        assert_eq!(extract_version_from_tag("myapp-v2.3.4"), "2.3.4");
    }

    #[test]
    fn test_extract_version_from_tag_no_digit() {
        assert_eq!(extract_version_from_tag("latest"), "latest");
        assert_eq!(extract_version_from_tag("main"), "main");
    }

    #[test]
    fn test_extract_version_from_tag_unstable_suffix() {
        // Test basic unstable truncation
        assert_eq!(extract_version_from_tag("1.2.3-unstable"), "1.2.3");
        assert_eq!(
            extract_version_from_tag("2.0.0-unstable-2024-01-01"),
            "2.0.0"
        );

        // Test unstable with version prefixes
        assert_eq!(extract_version_from_tag("v1.5.0-unstable"), "1.5.0");
        assert_eq!(
            extract_version_from_tag("release-3.2.1-unstable-abc123"),
            "3.2.1"
        );
        assert_eq!(extract_version_from_tag("version-4.0.0-unstable"), "4.0.0");

        // Test that non-unstable versions are unchanged
        assert_eq!(extract_version_from_tag("1.2.3-rc1"), "1.2.3-rc1");
        assert_eq!(extract_version_from_tag("v2.0.0-beta"), "2.0.0-beta");
        assert_eq!(extract_version_from_tag("1.0.0-alpha.1"), "1.0.0-alpha.1");
    }
}
