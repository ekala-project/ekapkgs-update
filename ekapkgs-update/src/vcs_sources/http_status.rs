//! Typed HTTP status failures from upstream release endpoints.
//!
//! Release fetchers return this (wrapped in `anyhow::Error`) for a non-success
//! response, so callers can tell a missing project (404/410) from a transient
//! failure without matching on message text.

use std::fmt;

use reqwest::StatusCode;

/// A release endpoint answered with a non-success HTTP status.
#[derive(Debug, Clone)]
pub struct HttpStatusError {
    /// What was requested, e.g. `"GitHub tags API request"`.
    pub request: &'static str,
    pub status: StatusCode,
    /// The response says the client is throttled: 429, or a 403 carrying
    /// rate-limit headers (GitHub answers an exhausted rate limit with 403
    /// and `x-ratelimit-remaining: 0`, a secondary limit with `retry-after`).
    rate_limited: bool,
}

impl HttpStatusError {
    /// A status without response headers: only 429 counts as a rate limit.
    pub fn new(request: &'static str, status: StatusCode) -> Self {
        Self {
            request,
            status,
            rate_limited: status == StatusCode::TOO_MANY_REQUESTS,
        }
    }

    /// The status of `response`, with its rate-limit headers taken into
    /// account (a plain 403 is a permission error, not throttling).
    pub fn from_response(request: &'static str, response: &reqwest::Response) -> Self {
        let status = response.status();
        let headers = response.headers();
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let throttled_403 = status == StatusCode::FORBIDDEN
            && (header("x-ratelimit-remaining") == Some("0") || header("retry-after").is_some());
        Self {
            request,
            status,
            rate_limited: status == StatusCode::TOO_MANY_REQUESTS || throttled_403,
        }
    }

    /// The project does not exist at the requested location.
    pub fn is_not_found(&self) -> bool {
        matches!(self.status, StatusCode::NOT_FOUND | StatusCode::GONE)
    }

    /// The platform is throttling us (see [`Self::from_response`]).
    pub fn is_rate_limited(&self) -> bool {
        self.rate_limited
    }

    /// The first `HttpStatusError` in an error's chain.
    pub fn find(err: &anyhow::Error) -> Option<&Self> {
        err.chain().find_map(|e| e.downcast_ref::<Self>())
    }
}

impl fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} failed with status: {}", self.request, self.status)
    }
}

impl std::error::Error for HttpStatusError {}

/// Marks an error as a platform's API rate limit, naming the platform
/// ([`super::UpstreamSource::api_platform`]): added as context by callers
/// that know which upstream a rate-limited [`HttpStatusError`] came from.
///
/// Being throttled is not the package's fault: the update workflow's caller
/// skips the package instead of recording a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimited {
    pub platform: String,
}

impl RateLimited {
    /// `err`, marked as `platform`'s rate limit when its chain holds a
    /// rate-limited [`HttpStatusError`]; otherwise unchanged.
    pub fn mark(err: anyhow::Error, platform: String) -> anyhow::Error {
        if HttpStatusError::find(&err).is_some_and(HttpStatusError::is_rate_limited) {
            err.context(Self { platform })
        } else {
            err
        }
    }

    /// The platform whose API rate limit `err` ran into: the marked platform
    /// ([`Self::mark`]), else the request of a rate-limited
    /// [`HttpStatusError`] in its chain (e.g. `GitHub tags API request`).
    pub fn platform(err: &anyhow::Error) -> Option<String> {
        if let Some(marked) = err.downcast_ref::<Self>() {
            return Some(marked.platform.clone());
        }
        HttpStatusError::find(err)
            .filter(|e| e.is_rate_limited())
            .map(|e| e.request.to_owned())
    }
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} API rate limited", self.platform)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;

    use super::*;

    #[test]
    fn found_through_context_and_classified() {
        for (status, not_found) in [
            (StatusCode::NOT_FOUND, true),
            (StatusCode::GONE, true),
            (StatusCode::FORBIDDEN, false),
            (StatusCode::TOO_MANY_REQUESTS, false),
            (StatusCode::SERVICE_UNAVAILABLE, false),
        ] {
            let err: anyhow::Result<()> =
                Err(HttpStatusError::new("GitHub tags API request", status).into());
            let err = err.context("API poll failed for github/o/r").unwrap_err();
            let found = HttpStatusError::find(&err).expect("status error in chain");
            assert_eq!(found.is_not_found(), not_found, "{status}");
            assert_eq!(
                found.is_rate_limited(),
                status == StatusCode::TOO_MANY_REQUESTS,
                "{status}"
            );
        }
        assert!(HttpStatusError::find(&anyhow::anyhow!("timeout")).is_none());
        assert_eq!(
            HttpStatusError::new("PyPI API request", StatusCode::NOT_FOUND).to_string(),
            "PyPI API request failed with status: 404 Not Found"
        );
    }

    #[test]
    fn rate_limits_from_response_headers() {
        let response = |status: u16, headers: &[(&str, &str)]| {
            let mut builder = axum::http::Response::builder().status(status);
            for (name, value) in headers {
                builder = builder.header(*name, *value);
            }
            reqwest::Response::from(builder.body("").unwrap())
        };
        for (status, headers, limited) in [
            (429, &[][..], true),
            (403, &[("x-ratelimit-remaining", "0")][..], true),
            (403, &[("retry-after", "60")][..], true),
            // A plain 403 (private repository, blocked token) is not throttling.
            (403, &[("x-ratelimit-remaining", "4999")][..], false),
            (403, &[][..], false),
            (404, &[("x-ratelimit-remaining", "0")][..], false),
        ] {
            let err = HttpStatusError::from_response("req", &response(status, headers));
            assert_eq!(err.is_rate_limited(), limited, "{status} {headers:?}");
        }
    }

    #[test]
    fn rate_limit_platform_survives_context() {
        let status = |status| -> anyhow::Error {
            HttpStatusError::new("GitLab tags API request", status).into()
        };
        let platform = || "gitlab:gitlab.com".to_owned();
        for (err, expected) in [
            // Marked: the platform, through further context.
            (
                RateLimited::mark(status(StatusCode::TOO_MANY_REQUESTS), platform())
                    .context("version selection"),
                Some("gitlab:gitlab.com"),
            ),
            // Unmarked: the request that was throttled.
            (
                status(StatusCode::TOO_MANY_REQUESTS).context("fetching tags"),
                Some("GitLab tags API request"),
            ),
            // Not throttled: marking leaves it alone.
            (
                RateLimited::mark(status(StatusCode::NOT_FOUND), platform()),
                None,
            ),
            (
                RateLimited::mark(status(StatusCode::FORBIDDEN), platform()),
                None,
            ),
            (
                RateLimited::mark(anyhow::anyhow!("429 in a build log"), platform()),
                None,
            ),
        ] {
            assert_eq!(RateLimited::platform(&err).as_deref(), expected, "{err:#}");
        }
        let marked = RateLimited::mark(status(StatusCode::TOO_MANY_REQUESTS), platform());
        assert_eq!(
            format!("{marked:#}"),
            "gitlab:gitlab.com API rate limited: GitLab tags API request failed with status: \
             429 Too Many Requests"
        );
    }
}
