//! Structured error types for update workflow diagnosis
//!
//! This module provides detailed, categorized error types that help LLMs and humans
//! understand what went wrong during an update. Each error type includes relevant
//! context and suggested remediation actions.

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::types::UpdatePhase;
use crate::failure_category::{FailureCategory, FailureInput};

/// Structured error types for LLM understanding
///
/// Each variant contains detailed context about the failure, enabling
/// programmatic diagnosis and remediation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
// The `*Error` names are part of the serialized and stored format
// (`build_error`, `error_type = 'BuildError'`), so they are kept.
#[allow(clippy::enum_variant_names)]
pub enum UpdateError {
    /// Failed to extract package metadata from Nix
    MetadataError {
        phase: UpdatePhase,
        attr_path: String,
        details: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        nix_error: Option<String>,
    },

    /// Network-related failure
    NetworkError {
        phase: UpdatePhase,
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        status_code: Option<u16>,
        details: String,
    },

    /// Hash mismatch during fetch or build
    HashMismatchError {
        phase: UpdatePhase,
        context: String, // "source" or "cargo" or "npm" etc
        expected: String,
        actual: String,
    },

    /// Build failed with Nix
    BuildError {
        phase: UpdatePhase,
        exit_code: i32,
        stderr: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        suspected_cause: Option<BuildFailureCause>,
    },

    /// Tests failed
    TestError {
        phase: UpdatePhase,
        #[serde(skip_serializing_if = "Option::is_none")]
        test_name: Option<String>,
        output: String,
        exit_code: i32,
    },

    /// Git operation failed
    GitError {
        phase: UpdatePhase,
        operation: String, // "commit", "push", "create-branch", etc
        details: String,
    },

    /// Version selection constraints couldn't be satisfied
    VersionConstraintError {
        phase: UpdatePhase,
        current_version: String,
        available_versions: Vec<String>,
        constraint: String,
        reason: String,
    },

    /// Infrastructure/tooling failure
    InfrastructureError {
        phase: UpdatePhase,
        component: String, // "database", "worktree", "nix-eval", etc
        details: String,
    },
}

/// Common build failure patterns for quick diagnosis
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum BuildFailureCause {
    MissingDependency { package: String },
    CompilerError { error_type: String },
    LinkError { missing_symbol: String },
    ObsoletePatch { patch_file: String },
    IncompatibleVersion { component: String, issue: String },
    TestFailure { test: String },
    Unknown,
}

impl UpdateError {
    /// Generate LLM-friendly description
    pub fn to_llm_context(&self) -> serde_json::Value {
        json!({
            "error_type": self.error_type_name(),
            "phase": self.phase(),
            "summary": self.summary(),
            "details": self.details(),
            "suggested_actions": self.suggested_actions(),
            "relevant_files": self.relevant_files(),
        })
    }

    /// Short error type name
    pub fn error_type_name(&self) -> &'static str {
        match self {
            Self::MetadataError { .. } => "MetadataError",
            Self::NetworkError { .. } => "NetworkError",
            Self::HashMismatchError { .. } => "HashMismatchError",
            Self::BuildError { .. } => "BuildError",
            Self::TestError { .. } => "TestError",
            Self::GitError { .. } => "GitError",
            Self::VersionConstraintError { .. } => "VersionConstraintError",
            Self::InfrastructureError { .. } => "InfrastructureError",
        }
    }

    /// Get the phase where error occurred
    pub fn phase(&self) -> UpdatePhase {
        match self {
            Self::MetadataError { phase, .. }
            | Self::NetworkError { phase, .. }
            | Self::HashMismatchError { phase, .. }
            | Self::BuildError { phase, .. }
            | Self::TestError { phase, .. }
            | Self::GitError { phase, .. }
            | Self::VersionConstraintError { phase, .. }
            | Self::InfrastructureError { phase, .. } => *phase,
        }
    }

    /// One-line summary
    pub fn summary(&self) -> String {
        match self {
            Self::BuildError {
                suspected_cause: Some(cause),
                ..
            } => match cause {
                BuildFailureCause::MissingDependency { package } => {
                    format!("Build failed: missing dependency '{}'", package)
                },
                BuildFailureCause::CompilerError { error_type } => {
                    format!("Build failed: compiler error ({})", error_type)
                },
                BuildFailureCause::LinkError { missing_symbol } => {
                    format!(
                        "Build failed: link error (missing symbol '{}')",
                        missing_symbol
                    )
                },
                BuildFailureCause::ObsoletePatch { patch_file } => {
                    format!("Build failed: obsolete patch '{}'", patch_file)
                },
                BuildFailureCause::IncompatibleVersion { component, issue } => {
                    format!("Build failed: incompatible {} ({})", component, issue)
                },
                BuildFailureCause::TestFailure { test } => {
                    format!("Build failed: test '{}' failed", test)
                },
                BuildFailureCause::Unknown => "Build failed: unknown cause".to_owned(),
            },
            Self::TestError {
                test_name: Some(name),
                ..
            } => {
                format!("Test '{}' failed", name)
            },
            Self::NetworkError {
                url,
                status_code: Some(code),
                ..
            } => {
                format!("Network error fetching {} (HTTP {})", url, code)
            },
            Self::HashMismatchError { context, .. } => {
                format!("Hash mismatch in {}", context)
            },
            Self::MetadataError { attr_path, .. } => {
                format!("Failed to extract metadata for {}", attr_path)
            },
            Self::GitError { operation, .. } => {
                format!("Git operation failed: {}", operation)
            },
            Self::VersionConstraintError { constraint, .. } => {
                format!("No version satisfies constraint: {}", constraint)
            },
            Self::InfrastructureError { component, .. } => {
                format!("Infrastructure failure: {}", component)
            },
            _ => format!("{}: {}", self.error_type_name(), self.details()),
        }
    }

    /// Detailed context
    pub fn details(&self) -> String {
        match self {
            Self::BuildError { stderr, .. } => stderr.clone(),
            Self::TestError { output, .. } => output.clone(),
            Self::HashMismatchError {
                expected, actual, ..
            } => {
                format!("Expected hash: {}\nActual hash: {}", expected, actual)
            },
            Self::VersionConstraintError { reason, .. } => reason.clone(),
            Self::MetadataError { details, .. }
            | Self::NetworkError { details, .. }
            | Self::GitError { details, .. }
            | Self::InfrastructureError { details, .. } => details.clone(),
        }
    }

    /// Suggested remediation actions for LLM
    pub fn suggested_actions(&self) -> Vec<String> {
        match self {
            Self::HashMismatchError { .. } => vec![
                "Verify the source URL is correct".to_owned(),
                "Check if upstream changed the release artifact".to_owned(),
                "Try fetching manually and inspecting the hash".to_owned(),
            ],
            Self::BuildError {
                suspected_cause: Some(BuildFailureCause::ObsoletePatch { patch_file }),
                ..
            } => vec![
                format!("Remove or update obsolete patch: {}", patch_file),
                "Check if the patch is still needed in new version".to_owned(),
            ],
            Self::BuildError {
                suspected_cause: Some(BuildFailureCause::MissingDependency { package }),
                ..
            } => vec![
                format!("Add missing dependency: {}", package),
                "Check if the dependency name changed in new version".to_owned(),
            ],
            Self::TestError { .. } => vec![
                "Review test output for specific failures".to_owned(),
                "Check if tests need to be disabled or patched".to_owned(),
                "Verify test dependencies are available".to_owned(),
            ],
            Self::NetworkError { .. } => vec![
                "Check network connectivity".to_owned(),
                "Verify the URL is correct and accessible".to_owned(),
                "Check if authentication/credentials are needed".to_owned(),
            ],
            Self::GitError { .. } => vec![
                "Check git configuration and credentials".to_owned(),
                "Verify remote repository permissions".to_owned(),
            ],
            Self::VersionConstraintError { .. } => vec![
                "Review version selection strategy".to_owned(),
                "Check if a newer version is available".to_owned(),
                "Consider relaxing version constraints".to_owned(),
            ],
            _ => vec![
                "Review error details".to_owned(),
                "Check if similar updates have failed before".to_owned(),
            ],
        }
    }

    /// Files likely relevant to fixing this error
    pub fn relevant_files(&self) -> Vec<String> {
        let mut files = vec!["Package Nix file".to_owned()];

        match self {
            Self::BuildError { .. } => {
                files.push("Build logs".to_owned());
                files.push("Diff of changes made".to_owned());
            },
            Self::TestError { .. } => {
                files.push("Test output".to_owned());
                files.push("Package test configuration".to_owned());
            },
            Self::HashMismatchError { .. } => {
                files.push("Source URL".to_owned());
                files.push("Upstream release info".to_owned());
            },
            _ => {
                files.push("Diff of changes made".to_owned());
            },
        }

        files
    }
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary())
    }
}

impl std::error::Error for UpdateError {}

/// Convert anyhow errors to UpdateError when phase context is available
impl UpdateError {
    /// Wrap a generic error with phase context
    #[allow(dead_code)]
    pub fn from_anyhow(phase: UpdatePhase, error: &anyhow::Error) -> Self {
        UpdateError::InfrastructureError {
            phase,
            component: "unknown".to_owned(),
            details: format!("{:#}", error),
        }
    }

    /// Classify an untyped workflow error into a structured [`UpdateError`]
    /// based on the phase it occurred in and its message.
    pub fn classify(phase: UpdatePhase, attr_path: &str, error: &anyhow::Error) -> Self {
        let details = format!("{error:#}");
        // Without warnings: nix's substituter noise (`unable to download
        // '…/nix-cache-info': HTTP error 401`) is not this failure's cause.
        let lower = crate::failure_category::strip_warnings(&details).to_ascii_lowercase();
        let category = crate::failure_category::classify(&FailureInput {
            log: &details,
            phase: Some(phase.as_str()),
            attr_path,
            ..FailureInput::default()
        });
        let failed_download = matches!(
            category.category,
            FailureCategory::Network | FailureCategory::SourceNotFound
        );
        // A failed derivation build is a network error only when it was a
        // download that failed.
        let network_build = !crate::failure_category::is_build_failure(&details) || failed_download;
        let status_code = http_status_code(&lower);
        let looks_network = failed_download
            || status_code.is_some()
            || [
                "error sending request",
                "connection refused",
                "couldn't resolve host",
                "could not resolve host",
                "timed out",
                "rate limit",
                "http status",
                "status code",
                "unable to download",
            ]
            .iter()
            .any(|needle| lower.contains(needle));

        match phase {
            UpdatePhase::MetadataExtraction | UpdatePhase::SourceDiscovery => {
                UpdateError::MetadataError {
                    phase,
                    attr_path: attr_path.to_owned(),
                    details,
                    nix_error: None,
                }
            },
            UpdatePhase::VersionSelection if !looks_network => {
                UpdateError::VersionConstraintError {
                    phase,
                    current_version: String::new(),
                    available_versions: Vec::new(),
                    constraint: String::new(),
                    reason: details,
                }
            },
            UpdatePhase::VersionSelection => UpdateError::NetworkError {
                phase,
                url: String::new(),
                status_code,
                details,
            },
            UpdatePhase::SourceHashUpdate | UpdatePhase::DependencyHashUpdate
                if looks_network && network_build =>
            {
                UpdateError::NetworkError {
                    phase,
                    url: String::new(),
                    status_code,
                    details,
                }
            },
            UpdatePhase::SourceHashUpdate
            | UpdatePhase::DependencyHashUpdate
            | UpdatePhase::Build
            | UpdatePhase::PatchRecovery => UpdateError::BuildError {
                phase,
                exit_code: 1,
                suspected_cause: crate::failure_category::build_failure_cause(&category),
                stderr: details,
            },
            UpdatePhase::Testing => UpdateError::TestError {
                phase,
                test_name: None,
                output: details,
                exit_code: 1,
            },
            UpdatePhase::PrCreation if looks_network => UpdateError::NetworkError {
                phase,
                url: String::new(),
                status_code,
                details,
            },
            UpdatePhase::PrCreation => UpdateError::GitError {
                phase,
                operation: "commit/push/pr".to_owned(),
                details,
            },
            UpdatePhase::AgentFix => UpdateError::InfrastructureError {
                phase,
                component: "agent".to_owned(),
                details,
            },
        }
    }
}

/// The HTTP status of a failed request mentioned in `lower` (lowercased
/// error text), only where it reads as one: `HTTP 404`, `HTTP error 404`,
/// `status 404`, `status code 404`, `status: 404` or a reason phrase
/// (`404 Not Found`). A bare number (a version, a line number, a hash
/// fragment) is not a status.
fn http_status_code(lower: &str) -> Option<u16> {
    const CODES: [(u16, &str); 6] = [
        (403, "forbidden"),
        (404, "not found"),
        (429, "too many requests"),
        (500, "internal server error"),
        (502, "bad gateway"),
        (503, "service unavailable"),
    ];
    const PREFIXES: [&str; 6] = [
        "http ",
        "http error ",
        "http status ",
        "status ",
        "status code ",
        "status: ",
    ];
    CODES.into_iter().find_map(|(code, reason)| {
        let with_prefix = PREFIXES.iter().any(|prefix| {
            let needle = format!("{prefix}{code}");
            lower.match_indices(&needle).any(|(i, m)| {
                let after = lower[i + m.len()..].chars().next();
                !after.is_some_and(|c| c.is_ascii_alphanumeric())
            })
        });
        let with_reason = lower.contains(&format!("{code} {reason}"));
        (with_prefix || with_reason).then_some(code)
    })
}

#[cfg(test)]
mod classify_tests {
    use super::*;

    #[test]
    fn classify_by_phase_and_message() {
        let cases = [
            (
                UpdatePhase::MetadataExtraction,
                "eval failed",
                "MetadataError",
            ),
            (
                UpdatePhase::VersionSelection,
                "No compatible releases found",
                "VersionConstraintError",
            ),
            (
                UpdatePhase::VersionSelection,
                "error sending request for url",
                "NetworkError",
            ),
            (
                UpdatePhase::SourceHashUpdate,
                "unable to download 'https://x': HTTP error 404",
                "NetworkError",
            ),
            (
                UpdatePhase::Build,
                "builder for '/nix/store/x.drv' failed",
                "BuildError",
            ),
            (UpdatePhase::Testing, "tests failed", "TestError"),
            (UpdatePhase::PrCreation, "git push failed", "GitError"),
            (
                UpdatePhase::AgentFix,
                "agent timed out",
                "InfrastructureError",
            ),
        ];
        for (phase, message, expected) in cases {
            let err = UpdateError::classify(phase, "pkg", &anyhow::anyhow!("{message}"));
            assert_eq!(err.error_type_name(), expected, "{phase}: {message}");
            assert_eq!(err.phase(), phase);
        }
    }

    #[test]
    fn http_status_codes_need_an_http_context() {
        for (message, expected) in [
            ("unable to download 'https://x': HTTP error 404", Some(404)),
            ("HTTP 503 from upstream", Some(503)),
            ("request failed with status code 429", Some(429)),
            ("status: 502", Some(502)),
            (
                "HTTP status client error (403 Forbidden) for url (https://x)",
                Some(403),
            ),
            ("404 Not Found", Some(404)),
            ("version 1.404.0 not compatible", None),
            ("error at line 500 of default.nix", None),
            ("sha256-abc500def", None),
            ("status 4041", None),
        ] {
            assert_eq!(
                http_status_code(&message.to_ascii_lowercase()),
                expected,
                "{message}"
            );
        }
    }

    /// `suspected_cause` comes from the failure classifier.
    fn cause(log: &str) -> Option<BuildFailureCause> {
        match UpdateError::classify(UpdatePhase::Build, "pkg", &anyhow::anyhow!("{log}")) {
            UpdateError::BuildError {
                suspected_cause, ..
            } => suspected_cause,
            other => panic!("not a build error: {other:?}"),
        }
    }

    #[test]
    fn suspects_common_build_causes() {
        assert!(matches!(
            cause("ModuleNotFoundError: No module named 'foo'"),
            Some(BuildFailureCause::MissingDependency { package }) if package == "foo"
        ));
        assert!(matches!(
            cause("main.c: undefined reference to `bar'"),
            Some(BuildFailureCause::LinkError { missing_symbol }) if missing_symbol == "bar"
        ));
        assert!(matches!(
            cause("applying patch /nix/store/x/fix.patch\npatching file a.c\nHunk #1 FAILED at 10."),
            Some(BuildFailureCause::ObsoletePatch { patch_file }) if patch_file == "fix.patch"
        ));
        assert!(cause("random failure").is_none());
        // "chunk" contains "hunk" and every build log says "failed": the old
        // substring check called this an obsolete patch.
        assert!(cause("processing chunk 3 of 7\nbuild failed").is_none());
    }

    #[test]
    fn build_failures_are_not_network_errors() {
        // Current nix prints `Cannot build`, which the old `builder for`
        // guard missed; the 401 is a substituter warning.
        let log = "warning: unable to download 'https://cache/nix-cache-info': HTTP error 401\n\
                   error: Cannot build '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.0.drv'.\n\
                   Reason: builder failed with exit code 1.\n\
                   Last 2 log lines:\n\
                   > Running phase: buildPhase\n\
                   > foo.c:1:2: error: expected ';'";
        let err = UpdateError::classify(
            UpdatePhase::SourceHashUpdate,
            "foo",
            &anyhow::anyhow!("{log}"),
        );
        assert_eq!(err.error_type_name(), "BuildError");
        // A source download that failed is still a network error.
        let log = "error: Cannot build '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.0.tar.gz.drv'.\n\
                   Last 2 log lines:\n\
                   > curl: (22) The requested URL returned error: 404\n\
                   > error: cannot download foo-1.0.tar.gz from any mirror";
        let err = UpdateError::classify(
            UpdatePhase::SourceHashUpdate,
            "foo",
            &anyhow::anyhow!("{log}"),
        );
        assert_eq!(err.error_type_name(), "NetworkError");
    }
}
