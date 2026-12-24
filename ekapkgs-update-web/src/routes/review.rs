//! The review portal's routes (see [`crate::review`]): GitHub login under
//! `/auth/*`, and the review API under `/api/me` and `/api/review/*`.
//!
//! Every `/api/review` endpoint needs a session (401 otherwise). Actions
//! (`POST`) also need a same-origin request (403), a JSON body, and write
//! access of the reviewer to the PR's repository (403). Only PRs recorded in
//! `updates` (ekapkgs-update's own) can be reviewed, so the app's token never
//! serves other repositories.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::{Params, param};
use crate::error::{ApiResult, AppError};
use crate::params::repo_from_param;
use crate::review::diff::{self, MAX_FILE_LINES};
use crate::review::github::{
    self, ApiError, IssueComment, PrFile, PullRequest, Review, ReviewComment,
};
use crate::review::oauth::{self, safe_next};
use crate::review::order::{self, OpenProposalLike, ReviewItem};
use crate::review::session::{
    self, LOGIN_MINUTES, SESSION_COOKIE, SESSION_DAYS, STATE_COOKIE, Session,
};
use crate::review::store::{self, NewAction, NewEntry, PrPackage};
use crate::review::{Portal, PrKey, can_write, checks, queue};
use crate::state::AppState;

const NOT_ENABLED: &str = "The review portal is not enabled on this server: it needs a GitHub \
                           App with a client secret and the site's public URL \
                           (ekapkgs-update-web --public-url).";
/// Finished queue entries listed on the overview.
const RECENT_QUEUE: i64 = 20;
/// Portal actions listed on a PR page.
const PAGE_ACTIONS: i64 = 20;
/// Diff lines sent for one PR at most.
const MAX_TOTAL_LINES: usize = 20_000;
/// Longest review / comment / close reason accepted.
const MAX_BODY: usize = 60_000;

// ── Helpers ─────────────────────────────────────────────────────────────

fn portal(state: &AppState) -> ApiResult<Arc<Portal>> {
    state
        .portal
        .clone()
        .ok_or_else(|| AppError::NotFound(NOT_ENABLED.to_owned()))
}

/// The logged-in reviewer of a request.
struct Reviewer {
    id: String,
    session: Session,
}

fn login_required() -> AppError {
    AppError::Unauthorized("Log in with GitHub to review pull requests.".to_owned())
}

fn reviewer(portal: &Portal, headers: &HeaderMap) -> ApiResult<Reviewer> {
    let id = session::cookie(headers, SESSION_COOKIE).ok_or_else(login_required)?;
    let session = portal
        .sessions
        .get(&id, Utc::now())
        .ok_or_else(login_required)?;
    Ok(Reviewer { id, session })
}

/// State-changing requests must come from the portal's own pages: a
/// matching `Origin`, or (without one) no cross-site `Sec-Fetch-Site`.
/// The session cookie is `SameSite=Lax` too, and actions take JSON bodies,
/// which plain cross-site forms cannot send.
fn same_origin(portal: &Portal, headers: &HeaderMap) -> ApiResult<()> {
    let ok = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(origin) => origin.eq_ignore_ascii_case(&portal.config.origin()),
        None => !matches!(
            headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()),
            Some("cross-site" | "same-site")
        ),
    };
    if ok {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "Requests must come from the dashboard's own pages.".to_owned(),
        ))
    }
}

fn user_json(s: &Session) -> Value {
    json!({ "login": s.login, "name": s.name, "avatar_url": s.avatar_url })
}

fn add_cookie(response: &mut Response, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        response.headers_mut().append(header::SET_COOKIE, v);
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A small page for login outcomes outside the app.
fn message_page(status: StatusCode, message: &str) -> Response {
    (
        status,
        Html(format!(
            "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <title>Login · ekapkgs-update</title></head><body>\
             <p>{}</p><p><a href=\"/review\">Back to the review portal</a></p></body></html>",
            escape_html(message)
        )),
    )
        .into_response()
}

/// PR `owner/repo#number`, if ekapkgs-update recorded it, with its packages.
/// The key is spelled as recorded (GitHub's case).
async fn resolve(
    state: &AppState,
    owner: &str,
    repo: &str,
    number: i64,
) -> ApiResult<(PrKey, Vec<PrPackage>)> {
    let key = PrKey::new(owner, repo, number);
    if !key.is_valid() {
        return Err(AppError::NotFound(
            "There is no such pull request.".to_owned(),
        ));
    }
    let packages = store::pr_packages(state.db.pool(), &key).await?;
    let Some(first) = packages.first() else {
        return Err(AppError::NotFound(format!(
            "{key} is not a pull request ekapkgs-update recorded."
        )));
    };
    let key = PrKey::from_url(&first.pr_url).unwrap_or(key);
    Ok((key, packages))
}

/// What the PR proposes now (see [`order::proposal`]).
fn proposal_of(packages: &[PrPackage]) -> String {
    order::proposal(packages.iter().filter_map(|p| {
        p.proposed_version
            .as_deref()
            .map(|v| (p.attr_path.as_str(), v))
    }))
}

/// The reviewer's list, in review order.
async fn review_items(
    state: &AppState,
    portal: &Portal,
    skipped: &[PrKey],
    repo: Option<&str>,
) -> ApiResult<Vec<ReviewItem>> {
    let pool = state.db.pool();
    let rows = store::open_proposals(pool, repo).await?;
    let fixes = store::open_fixes(pool).await?;
    let entries = store::latest_entries(pool).await?;
    let decisions = store::latest_decisions(pool).await?;
    Ok(order::build_items(
        &rows,
        &fixes,
        &entries,
        &decisions,
        &portal.gone(),
        skipped,
    ))
}

fn item_ref(item: &ReviewItem) -> Value {
    json!({
        "owner": item.key.owner,
        "repo": item.key.repo,
        "number": item.key.number,
        "title": item.title,
    })
}

/// Where the reviewer goes after deciding on `key`.
async fn next_for(
    state: &AppState,
    portal: &Portal,
    session_id: &str,
    key: &PrKey,
) -> ApiResult<Value> {
    let skipped = portal
        .sessions
        .get(session_id, Utc::now())
        .map(|s| s.skipped)
        .unwrap_or_default();
    let items = review_items(state, portal, &skipped, None).await?;
    Ok(order::first_other(&items, key).map_or(Value::Null, item_ref))
}

// ── Login ───────────────────────────────────────────────────────────────

/// `GET /auth/login?next=/review/…`: off to GitHub.
pub async fn login(State(state): State<AppState>, Query(params): Query<Params>) -> Response {
    let Some(portal) = state.portal.as_ref() else {
        return message_page(StatusCode::NOT_FOUND, NOT_ENABLED);
    };
    let login_state = match session::random_token() {
        Ok(s) => s,
        Err(e) => {
            warn!("Could not start a login: {e:#}");
            return message_page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not start the login.",
            );
        },
    };
    portal.sessions.start_login(
        &login_state,
        safe_next(param(&params, "next").as_deref()),
        Utc::now(),
    );
    let mut response =
        Redirect::to(&portal.config.oauth.authorize_url(&login_state)).into_response();
    add_cookie(
        &mut response,
        &session::set_cookie(
            STATE_COOKIE,
            &login_state,
            LOGIN_MINUTES * 60,
            portal.config.secure_cookies(),
        ),
    );
    response
}

/// `GET /auth/callback?code=…&state=…`: GitHub sends the browser back.
pub async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<Params>,
) -> Response {
    let Some(portal) = state.portal.as_ref() else {
        return message_page(StatusCode::NOT_FOUND, NOT_ENABLED);
    };
    if let Some(error) = param(&params, "error") {
        let why = param(&params, "error_description").unwrap_or(error);
        return message_page(
            StatusCode::BAD_REQUEST,
            &format!("GitHub did not log you in: {why}"),
        );
    }
    let (Some(code), Some(login_state)) = (param(&params, "code"), param(&params, "state")) else {
        return message_page(StatusCode::BAD_REQUEST, "The login answer is incomplete.");
    };
    let started_here =
        session::cookie(&headers, STATE_COOKIE).as_deref() == Some(login_state.as_str());
    let next = started_here
        .then(|| portal.sessions.finish_login(&login_state, Utc::now()))
        .flatten();
    let Some(next) = next else {
        return message_page(
            StatusCode::BAD_REQUEST,
            "This login expired or was started in another browser. Please log in again.",
        );
    };
    let token = match portal.config.oauth.exchange(&code).await {
        Ok(t) => t,
        Err(e) => {
            warn!("Login failed: {e:#}");
            return message_page(StatusCode::BAD_GATEWAY, &format!("Login failed: {e:#}"));
        },
    };
    let user = match oauth::fetch_user(&token.access).await {
        Ok(u) => u,
        Err(e) => {
            warn!("Login failed: {e:#}");
            return message_page(
                StatusCode::BAD_GATEWAY,
                "Login failed: GitHub did not say who you are.",
            );
        },
    };
    let login = user.login.clone();
    let id = match portal.sessions.create(Session::new(
        user.login,
        user.name,
        user.avatar_url,
        token,
        Utc::now(),
    )) {
        Ok(id) => id,
        Err(e) => {
            warn!("Could not create a session: {e:#}");
            return message_page(StatusCode::INTERNAL_SERVER_ERROR, "Could not log you in.");
        },
    };
    info!("{login} logged in to the review portal");
    let secure = portal.config.secure_cookies();
    let mut response = Redirect::to(&next).into_response();
    add_cookie(
        &mut response,
        &session::set_cookie(SESSION_COOKIE, &id, SESSION_DAYS * 86_400, secure),
    );
    add_cookie(
        &mut response,
        &session::set_cookie(STATE_COOKIE, "", 0, secure),
    );
    response
}

/// `POST /auth/logout`
pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(portal) = state.portal.as_ref() else {
        return Redirect::to("/").into_response();
    };
    if let Err(e) = same_origin(portal, &headers) {
        return e.into_response();
    }
    if let Some(id) = session::cookie(&headers, SESSION_COOKIE) {
        portal.sessions.remove(&id);
    }
    let mut response = Redirect::to("/").into_response();
    add_cookie(
        &mut response,
        &session::set_cookie(SESSION_COOKIE, "", 0, portal.config.secure_cookies()),
    );
    response
}

// ── Reads ───────────────────────────────────────────────────────────────

/// `GET /api/me`: whether the portal is enabled, and who is logged in.
pub async fn me(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let Some(portal) = state.portal.as_ref() else {
        return Json(json!({ "enabled": false, "user": null }));
    };
    let user = reviewer(portal, &headers)
        .ok()
        .map(|r| user_json(&r.session));
    Json(json!({ "enabled": true, "user": user }))
}

/// `GET /api/review?repo=`: the PRs to review, in order, and the queue.
pub async fn overview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<Params>,
) -> ApiResult<Json<Value>> {
    let portal = portal(&state)?;
    let me = reviewer(&portal, &headers)?;
    let repo = param(&params, "repo").map(|r| repo_from_param(&r));
    let items = review_items(&state, &portal, &me.session.skipped, repo.as_deref()).await?;
    let queue = store::queue_overview(state.db.pool(), RECENT_QUEUE).await?;
    let repos: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT repo_name FROM updates \
         WHERE pr_url IS NOT NULL AND proposed_version IS NOT NULL ORDER BY repo_name",
    )
    .fetch_all(state.db.pool())
    .await?;
    Ok(Json(json!({
        "user": user_json(&me.session),
        "total": items.len(),
        "prs": items,
        "queue": queue,
        "repos": repos,
        "merge_method": portal.config.merge_method,
        "merge_wait_hours": portal.config.merge_wait.num_hours(),
    })))
}

fn pr_json(key: &PrKey, pr: &PullRequest) -> Value {
    json!({
        "owner": key.owner,
        "repo": key.repo,
        "number": pr.number,
        "title": pr.title,
        "html_url": pr.html_url,
        "state": pr.state,
        "merged": pr.merged,
        "draft": pr.draft,
        "user": pr.user,
        "body_html": pr.body_html,
        "created_at": pr.created_at,
        "updated_at": pr.updated_at,
        "merged_at": pr.merged_at,
        "closed_at": pr.closed_at,
        "merged_by": pr.merged_by,
        "head_ref": pr.head.ref_name,
        "head_label": pr.head.label,
        "head_sha": pr.head.sha,
        "base_ref": pr.base.ref_name,
        "labels": pr.labels,
        "mergeable": pr.mergeable,
        "mergeable_state": pr.mergeable_state,
        "commits": pr.commits,
        "additions": pr.additions,
        "deletions": pr.deletions,
        "changed_files": pr.changed_files,
    })
}

/// Files with their diffs, at most [`MAX_TOTAL_LINES`] lines in all.
fn files_json(files: &[PrFile]) -> Vec<Value> {
    let mut budget = MAX_TOTAL_LINES;
    files
        .iter()
        .map(|f| {
            let (lines, truncated) = match &f.patch {
                Some(patch) if budget > 0 => {
                    let (lines, truncated) = diff::parse_patch(patch, MAX_FILE_LINES.min(budget));
                    budget -= lines.len();
                    (Some(lines), truncated)
                },
                Some(_) => (None, true),
                None => (None, false),
            };
            json!({
                "filename": f.filename,
                "previous_filename": f.previous_filename,
                "status": f.status,
                "additions": f.additions,
                "deletions": f.deletions,
                "blob_url": f.blob_url,
                "binary": f.patch.is_none(),
                "truncated": truncated,
                "lines": lines,
            })
        })
        .collect()
}

/// Conversation comments and reviews (with their inline comments), oldest
/// first. Pending reviews and empty "commented" reviews are left out.
fn timeline_json(
    comments: &[IssueComment],
    reviews: &[Review],
    review_comments: &[ReviewComment],
) -> Vec<Value> {
    let mut inline: HashMap<i64, Vec<&ReviewComment>> = HashMap::new();
    for c in review_comments {
        if let Some(id) = c.pull_request_review_id {
            inline.entry(id).or_default().push(c);
        }
    }
    let mut items: Vec<(String, Value)> = comments
        .iter()
        .map(|c| {
            (
                c.created_at.clone(),
                json!({
                    "kind": "comment",
                    "id": c.id,
                    "user": c.user,
                    "state": null,
                    "body_html": c.body_html,
                    "created_at": c.created_at,
                    "html_url": c.html_url,
                    "commit_id": null,
                    "comments": [],
                }),
            )
        })
        .collect();
    for r in reviews {
        let attached = inline.get(&r.id).map(Vec::as_slice).unwrap_or_default();
        let empty_body = r.body_html.as_deref().is_none_or(|b| b.trim().is_empty());
        if r.state == "PENDING" || (r.state == "COMMENTED" && empty_body && attached.is_empty()) {
            continue;
        }
        let at = r.submitted_at.clone().unwrap_or_default();
        let comments: Vec<Value> = attached
            .iter()
            .map(|c| {
                json!({
                    "path": c.path,
                    "line": c.line.or(c.original_line),
                    "body_html": c.body_html,
                    "html_url": c.html_url,
                    "user": c.user,
                    "created_at": c.created_at,
                })
            })
            .collect();
        items.push((
            at.clone(),
            json!({
                "kind": "review",
                "id": r.id,
                "user": r.user,
                "state": r.state,
                "body_html": r.body_html,
                "created_at": at,
                "html_url": r.html_url,
                "commit_id": r.commit_id,
                "comments": comments,
            }),
        ));
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items.into_iter().map(|(_, v)| v).collect()
}

/// GitHub's side of a PR page, cached for a minute.
async fn github_detail(portal: &Portal, key: &PrKey) -> ApiResult<Value> {
    if let Some(cached) = portal.cached_detail(key) {
        return Ok(cached);
    }
    let token = ekapkgs_update::github::auth::token_for(&key.owner, &key.repo)
        .await
        .map_err(|e| AppError::github("Getting a GitHub token", &e))?;
    let pr = github::pull_request(key, &token)
        .await
        .map_err(|e| AppError::github(&format!("Fetching {key}"), &e))?;
    let (files, comments, reviews, review_comments, ci) = tokio::join!(
        github::files(key, &token),
        github::issue_comments(key, &token),
        github::reviews(key, &token),
        github::review_comments(key, &token),
        github::checks(key, &pr.head.sha, &token),
    );
    let files = files.map_err(|e| AppError::github(&format!("Fetching {key}'s files"), &e))?;
    let comments =
        comments.map_err(|e| AppError::github(&format!("Fetching {key}'s comments"), &e))?;
    let reviews =
        reviews.map_err(|e| AppError::github(&format!("Fetching {key}'s reviews"), &e))?;
    let review_comments = review_comments
        .map_err(|e| AppError::github(&format!("Fetching {key}'s review comments"), &e))?;
    let checks_json = match ci {
        Ok((runs, statuses)) => {
            let summary = checks::summarize(&runs, &statuses);
            json!({ "state": summary.state, "checks": summary.checks, "error": null })
        },
        Err(e) => {
            warn!("Checks of {key}: {e:#}");
            let error = match ApiError::find(&e) {
                Some(api) if api.status == StatusCode::FORBIDDEN && !api.rate_limited => {
                    "The GitHub App may not read checks: give it read access to Checks and \
                     Commit statuses."
                        .to_owned()
                },
                Some(api) => api.message.clone(),
                None => "GitHub could not be reached.".to_owned(),
            };
            json!({ "state": "unavailable", "checks": [], "error": error })
        },
    };
    let file_list = files_json(&files);
    let value = json!({
        "pr": pr_json(key, &pr),
        "files_truncated": pr.changed_files > i64::try_from(file_list.len()).unwrap_or(i64::MAX),
        "files": file_list,
        "timeline": timeline_json(&comments, &reviews, &review_comments),
        "checks": checks_json,
        "fetched_at": Utc::now().to_rfc3339(),
    });
    if pr.merged || pr.state != "open" {
        portal.forget(key);
    }
    portal.store_detail(key, value.clone());
    Ok(value)
}

/// `GET /api/review/pr/:owner/:repo/:number`: everything the review page
/// shows.
pub async fn detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
) -> ApiResult<Json<Value>> {
    let portal = portal(&state)?;
    let me = reviewer(&portal, &headers)?;
    let (key, packages) = resolve(&state, &owner, &repo, number).await?;
    let mut body = github_detail(&portal, &key).await?;

    let pool = state.db.pool();
    let fixes = store::pr_fixes(pool, &key).await?;
    let packages: Vec<Value> = packages
        .iter()
        .map(|p| {
            let fixed = match (&p.current_version, &p.proposed_version) {
                (Some(current), Some(proposed)) => order::fixes_for(
                    &[OpenProposalLike {
                        repo_name: &p.repo_name,
                        attr_path: &p.attr_path,
                        current_version: Some(current),
                        proposed_version: proposed,
                    }],
                    &fixes,
                ),
                _ => Vec::new(),
            };
            let mut v = json!(p);
            v["fixes"] = json!(fixed);
            v
        })
        .collect();
    let queue_entry = store::latest_entry(pool, &key).await?;
    let actions = store::actions_for(pool, &key, PAGE_ACTIONS).await?;
    let items = review_items(&state, &portal, &me.session.skipped, None).await?;
    let position = items.iter().position(|i| i.key == key).map(|p| p + 1);
    let next = order::next_after(&items, &key).map_or(Value::Null, item_ref);
    let permission = match portal.permission(&key, &me.session.login).await {
        Ok(p) => Some(p),
        Err(e) => {
            warn!("Permission of {} on {key}: {e:#}", me.session.login);
            None
        },
    };

    body["repo_name"] = json!(
        packages
            .first()
            .and_then(|p| p.get("repo_name").cloned())
            .unwrap_or(Value::Null)
    );
    body["packages"] = json!(packages);
    body["queue"] = json!(queue_entry);
    body["actions"] = json!(actions);
    body["position"] = json!(position);
    body["total"] = json!(items.len());
    body["next"] = next;
    body["permission"] = json!(permission);
    body["can_review"] = json!(permission.as_deref().is_some_and(can_write));
    body["user"] = user_json(&me.session);
    body["merge_method"] = json!(portal.config.merge_method);
    Ok(Json(body))
}

// ── Actions ─────────────────────────────────────────────────────────────

/// A reviewer allowed to act on a recorded PR.
struct Act {
    portal: Arc<Portal>,
    me: Reviewer,
    key: PrKey,
    packages: Vec<PrPackage>,
}

async fn act(
    state: &AppState,
    headers: &HeaderMap,
    owner: &str,
    repo: &str,
    number: i64,
) -> ApiResult<Act> {
    let portal = portal(state)?;
    same_origin(&portal, headers)?;
    let me = reviewer(&portal, headers)?;
    let (key, packages) = resolve(state, owner, repo, number).await?;
    require_write(&portal, &me, &key).await?;
    Ok(Act {
        portal,
        me,
        key,
        packages,
    })
}

async fn require_write(portal: &Portal, me: &Reviewer, key: &PrKey) -> ApiResult<()> {
    let permission = portal
        .permission(key, &me.session.login)
        .await
        .map_err(|e| AppError::github("Checking your access", &e))?;
    if can_write(&permission) {
        Ok(())
    } else {
        Err(AppError::Forbidden(format!(
            "You need write access to {}/{} to review its pull requests (yours: {permission}).",
            key.owner, key.repo
        )))
    }
}

/// The reviewer's user token, or 401 when the session can no longer act.
async fn user_token(a: &Act) -> ApiResult<String> {
    a.portal
        .user_token(&a.me.id, &a.me.session)
        .await
        .ok_or_else(|| {
            AppError::Unauthorized(
                "Your GitHub login expired. Log in again to continue.".to_owned(),
            )
        })
}

fn record<'a>(a: &'a Act, proposal: &'a str, action: &'a str) -> NewAction<'a> {
    NewAction {
        repo_name: a.packages.first().map_or("", |p| p.repo_name.as_str()),
        key: &a.key,
        head_sha: None,
        proposal,
        login: &a.me.session.login,
        action,
        body: None,
    }
}

#[derive(Debug, Deserialize)]
pub struct MergeBody {
    /// The commit the reviewer looked at.
    pub head_sha: String,
}

/// `POST /api/review/pr/:owner/:repo/:number/merge`: approve as the
/// reviewer and queue the merge.
pub async fn merge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(body): Json<MergeBody>,
) -> ApiResult<Json<Value>> {
    let a = act(&state, &headers, &owner, &repo, number).await?;
    let key = &a.key;
    let pool = state.db.pool();
    if let Some(entry) = store::latest_entry(pool, key)
        .await?
        .filter(store::QueueEntry::is_live)
    {
        return Err(AppError::Conflict(format!(
            "{key} is already queued (by {}).",
            entry.requested_by
        )));
    }
    let token = ekapkgs_update::github::auth::token_for(&key.owner, &key.repo)
        .await
        .map_err(|e| AppError::github("Getting a GitHub token", &e))?;
    let pr = github::pull_request(key, &token)
        .await
        .map_err(|e| AppError::github(&format!("Fetching {key}"), &e))?;
    if pr.merged || pr.state != "open" {
        a.portal.forget(key);
        return Err(AppError::Conflict(format!(
            "{key} is already {}.",
            if pr.merged { "merged" } else { "closed" }
        )));
    }
    if pr.head.sha != body.head_sha {
        a.portal.invalidate(key);
        return Err(AppError::Conflict(
            "New commits were pushed since this page was loaded. Reload to review them.".to_owned(),
        ));
    }
    if pr.draft {
        return Err(AppError::Conflict(format!("{key} is a draft.")));
    }

    let user_token = user_token(&a).await?;
    let approval = format!(
        "Approved in the [ekapkgs-update review portal]({}/review); queued to merge once its \
         checks pass.",
        a.portal.config.public_url
    );
    github::create_review(key, "APPROVE", &approval, &pr.head.sha, &user_token)
        .await
        .map_err(|e| AppError::github("Approving the PR", &e))?;

    let queued = store::enqueue(
        pool,
        &NewEntry {
            repo_name: a.packages.first().map_or("", |p| p.repo_name.as_str()),
            key,
            title: &pr.title,
            head_sha: &pr.head.sha,
            requested_by: &a.me.session.login,
            next_check_at: Utc::now() + queue::check_delay(0),
        },
    )
    .await?;
    if queued.is_none() {
        return Err(AppError::Conflict(format!("{key} is already queued.")));
    }
    let proposal = proposal_of(&a.packages);
    store::record_action(
        pool,
        &NewAction {
            head_sha: Some(&pr.head.sha),
            ..record(&a, &proposal, "merge")
        },
    )
    .await?;
    info!("{} queued {key} to merge", a.me.session.login);
    a.portal.queue_wake.notify_one();
    a.portal.invalidate(key);
    let next = next_for(&state, &a.portal, &a.me.id, key).await?;
    Ok(Json(json!({
        "message": format!("Approved {key} and queued it to merge once its checks pass."),
        "next": next,
    })))
}

#[derive(Debug, Deserialize)]
pub struct ReviewBody {
    /// `REQUEST_CHANGES` or `COMMENT`.
    pub event: String,
    pub body: String,
    pub head_sha: String,
}

/// `POST /api/review/pr/:owner/:repo/:number/review`: request changes or
/// comment, as the reviewer.
pub async fn review(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(body): Json<ReviewBody>,
) -> ApiResult<Json<Value>> {
    let (action, past) = match body.event.as_str() {
        "REQUEST_CHANGES" => ("request_changes", "Requested changes on"),
        "COMMENT" => ("comment", "Commented on"),
        _ => {
            return Err(AppError::BadRequest(
                "A review is REQUEST_CHANGES or COMMENT.".to_owned(),
            ));
        },
    };
    let text = body.body.trim();
    if text.is_empty() {
        return Err(AppError::BadRequest("Write what should change.".to_owned()));
    }
    if text.len() > MAX_BODY {
        return Err(AppError::BadRequest("The review is too long.".to_owned()));
    }
    if body.head_sha.trim().is_empty() {
        return Err(AppError::BadRequest(
            "Which commit was reviewed?".to_owned(),
        ));
    }
    let a = act(&state, &headers, &owner, &repo, number).await?;
    let user_token = user_token(&a).await?;
    github::create_review(&a.key, &body.event, text, &body.head_sha, &user_token)
        .await
        .map_err(|e| AppError::github("Posting the review", &e))?;
    let proposal = proposal_of(&a.packages);
    store::record_action(
        state.db.pool(),
        &NewAction {
            head_sha: Some(&body.head_sha),
            body: Some(text),
            ..record(&a, &proposal, action)
        },
    )
    .await?;
    a.portal.invalidate(&a.key);
    let next = if action == "comment" {
        Value::Null
    } else {
        next_for(&state, &a.portal, &a.me.id, &a.key).await?
    };
    Ok(Json(
        json!({ "message": format!("{past} {}.", a.key), "next": next }),
    ))
}

#[derive(Debug, Default, Deserialize)]
pub struct CloseBody {
    #[serde(default)]
    pub reason: String,
}

/// `POST /api/review/pr/:owner/:repo/:number/close`: close the PR as the
/// app, recorded like a PR closed on GitHub (the proposal is withdrawn and
/// that version backs off).
pub async fn close(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(body): Json<CloseBody>,
) -> ApiResult<Json<Value>> {
    let reason = body.reason.trim();
    if reason.len() > MAX_BODY {
        return Err(AppError::BadRequest("The reason is too long.".to_owned()));
    }
    let a = act(&state, &headers, &owner, &repo, number).await?;
    let key = &a.key;
    let pool = state.db.pool();
    if let Some(entry) = store::latest_entry(pool, key)
        .await?
        .filter(|e| e.status == "merging")
    {
        return Err(AppError::Conflict(format!(
            "{key} is being merged (queued by {}).",
            entry.requested_by
        )));
    }
    let token = ekapkgs_update::github::auth::token_for(&key.owner, &key.repo)
        .await
        .map_err(|e| AppError::github("Getting a GitHub token", &e))?;
    let mut note = format!(
        "Closed from the [ekapkgs-update review portal]({}/review) by {}.",
        a.portal.config.public_url, a.me.session.login
    );
    if !reason.is_empty() {
        note.push_str("\n\n");
        for line in reason.lines() {
            note.push_str("> ");
            note.push_str(line);
            note.push('\n');
        }
    }
    github::comment(key, &note, &token)
        .await
        .map_err(|e| AppError::github("Commenting on the PR", &e))?;
    github::close(key, &token)
        .await
        .map_err(|e| AppError::github("Closing the PR", &e))?;

    let repo_names: BTreeSet<&str> = a.packages.iter().map(|p| p.repo_name.as_str()).collect();
    for repo_name in repo_names {
        state
            .db
            .record_pr_closed(repo_name, key.number)
            .await
            .map_err(|e| AppError::Internal(format!("{e:#}")))?;
    }
    if let Some(entry) = store::latest_entry(pool, key)
        .await?
        .filter(store::QueueEntry::is_live)
    {
        store::cancel(pool, entry.id, &a.me.session.login).await?;
    }
    let proposal = proposal_of(&a.packages);
    store::record_action(
        pool,
        &NewAction {
            body: (!reason.is_empty()).then_some(reason),
            ..record(&a, &proposal, "close")
        },
    )
    .await?;
    info!("{} closed {key}", a.me.session.login);
    a.portal.forget(key);
    let next = next_for(&state, &a.portal, &a.me.id, key).await?;
    Ok(Json(
        json!({ "message": format!("Closed {key}."), "next": next }),
    ))
}

/// `POST /api/review/pr/:owner/:repo/:number/skip`: put the PR at the end of
/// the reviewer's list.
pub async fn skip(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((owner, repo, number)): Path<(String, String, i64)>,
    Json(_): Json<Value>,
) -> ApiResult<Json<Value>> {
    let portal = portal(&state)?;
    same_origin(&portal, &headers)?;
    let me = reviewer(&portal, &headers)?;
    let (key, _) = resolve(&state, &owner, &repo, number).await?;
    portal.sessions.update(&me.id, |s| s.skip(&key));
    let next = next_for(&state, &portal, &me.id, &key).await?;
    Ok(Json(
        json!({ "message": format!("Skipped {key}."), "next": next }),
    ))
}

/// `POST /api/review/queue/:id/cancel`: take a PR off the merge queue.
pub async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Json(_): Json<Value>,
) -> ApiResult<Json<Value>> {
    let portal = portal(&state)?;
    same_origin(&portal, &headers)?;
    let me = reviewer(&portal, &headers)?;
    let pool = state.db.pool();
    let Some(entry) = store::entry(pool, id).await? else {
        return Err(AppError::NotFound(
            "There is no such queue entry.".to_owned(),
        ));
    };
    let key = entry.key();
    require_write(&portal, &me, &key).await?;
    if !store::cancel(pool, id, &me.session.login).await? {
        return Err(AppError::Conflict(format!(
            "{key} is already being merged or has left the queue."
        )));
    }
    let packages = store::pr_packages(pool, &key).await?;
    let proposal = proposal_of(&packages);
    store::record_action(
        pool,
        &NewAction {
            repo_name: &entry.repo_name,
            key: &key,
            head_sha: Some(&entry.head_sha),
            proposal: &proposal,
            login: &me.session.login,
            action: "cancel",
            body: None,
        },
    )
    .await?;
    info!("{} took {key} off the merge queue", me.session.login);
    portal.invalidate(&key);
    Ok(Json(
        json!({ "message": format!("Took {key} off the queue."), "next": null }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::github::User;

    fn user(login: &str) -> User {
        User {
            login: login.to_owned(),
            avatar_url: None,
            html_url: None,
        }
    }

    #[test]
    fn timeline_orders_and_filters() {
        let comments = vec![IssueComment {
            id: 1,
            user: Some(user("bot")),
            body_html: Some("<p>Supersedes #3</p>".to_owned()),
            created_at: "2026-12-01T10:00:00Z".to_owned(),
            html_url: "https://github.com/o/r/pull/7#issuecomment-1".to_owned(),
        }];
        let review = |id: i64, state: &str, body: &str, at: &str| Review {
            id,
            user: Some(user("alice")),
            body_html: Some(body.to_owned()),
            state: state.to_owned(),
            submitted_at: Some(at.to_owned()),
            html_url: format!("https://github.com/o/r/pull/7#pullrequestreview-{id}"),
            commit_id: None,
        };
        let reviews = vec![
            review(10, "APPROVED", "", "2026-12-01T12:00:00Z"),
            review(11, "COMMENTED", "", "2026-12-01T09:00:00Z"),
            review(12, "COMMENTED", "", "2026-12-01T11:00:00Z"),
            review(13, "PENDING", "draft", "2026-12-01T13:00:00Z"),
        ];
        let inline = vec![ReviewComment {
            pull_request_review_id: Some(12),
            user: Some(user("alice")),
            body_html: Some("<p>nit</p>".to_owned()),
            path: "pkgs/hello/default.nix".to_owned(),
            line: None,
            original_line: Some(4),
            created_at: "2026-12-01T11:00:00Z".to_owned(),
            html_url: "https://github.com/o/r/pull/7#discussion_r100".to_owned(),
        }];
        let items = timeline_json(&comments, &reviews, &inline);
        let ids: Vec<i64> = items.iter().map(|i| i["id"].as_i64().unwrap()).collect();
        // The empty COMMENTED review 11 and the pending one are dropped.
        assert_eq!(ids, [1, 12, 10]);
        assert_eq!(items[1]["comments"][0]["line"], 4);
        assert_eq!(items[2]["state"], "APPROVED");
    }

    #[test]
    fn diffs_have_a_total_budget() {
        let file = |name: &str, patch: Option<&str>| PrFile {
            filename: name.to_owned(),
            previous_filename: None,
            status: "modified".to_owned(),
            additions: 1,
            deletions: 1,
            patch: patch.map(str::to_owned),
            blob_url: None,
        };
        let files = vec![
            file("a.nix", Some("@@ -1 +1 @@\n-a\n+b")),
            file("logo.png", None),
        ];
        let json = files_json(&files);
        assert_eq!(json[0]["lines"].as_array().unwrap().len(), 3);
        assert_eq!(json[0]["truncated"], false);
        assert_eq!(json[1]["binary"], true);
        assert!(json[1]["lines"].is_null());
    }

    #[test]
    fn html_is_escaped_in_message_pages() {
        assert_eq!(
            escape_html("<b>\"x\" & y</b>"),
            "&lt;b&gt;&quot;x&quot; &amp; y&lt;/b&gt;"
        );
    }
}
