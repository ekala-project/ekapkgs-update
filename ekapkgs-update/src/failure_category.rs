//! Failure categories: what kind of problem a failed update ran into.
//!
//! [`classify`] is pure: it reads the stored failure (`update_logs.error_log`,
//! `phase`, `error_type`) and names one [`FailureCategory`]. Layers, first
//! match wins:
//!
//! 1. **Structured**: the tool's own messages (`Attribute 'version' not
//!    found`, "its fetcher does not follow the version", group failures, …)
//!    and the typed `error_type`/`phase`.
//! 2. **Nix structure**: `warning:` lines are dropped (substituter noise such
//!    as `unable to download '…/nix-cache-info': HTTP error 401` otherwise
//!    reads as a network error), then the first failing derivation's block
//!    is extracted: `Cannot build '<drv>'` (older nix: `builder for '<drv>'
//!    failed`) followed by `Last N log lines:` and `> `-prefixed lines. That
//!    block is the failing derivation's own tail; the rest of the log mixes
//!    in other derivations' output, so only nix-level messages (fixed-output
//!    hash mismatch, `cannot download … from any mirror`, evaluation errors,
//!    timeouts) are read from the whole log.
//! 3. **Rules**: regexes over the block only, most specific first.
//! 4. **Phase**: the last stdenv phase marker (`Running phase: <name>`) in
//!    the block.
//! 5. Otherwise [`FailureCategory::DependencyFailed`] when the failing
//!    derivation is not the package's own, else [`FailureCategory::Other`].
//!
//! Bump [`CLASSIFIER_VERSION`] whenever the rules change: stored rows
//! classified by an older version are reclassified at startup
//! (`Database::repair_derived_state`).

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::llm::types::ChatMessage;

/// Version of the rules below, stored in `update_logs.failure_category_version`.
/// Rows classified by an older version are reclassified at startup.
pub const CLASSIFIER_VERSION: i64 = 2;

/// What kind of problem a failure shows. Stored as [`Self::as_str`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    SourceNotFound,
    Network,
    UpstreamApi,
    HashMismatch,
    Eval,
    Rewrite,
    FetcherStatic,
    HashNotLocated,
    NoSdist,
    OutsideRepo,
    GitPr,
    Patch,
    SourceLayout,
    MissingDependency,
    DependencyVersion,
    Configure,
    Compile,
    Link,
    Test,
    ImportCheck,
    Install,
    Crash,
    Timeout,
    Oom,
    DependencyFailed,
    Infrastructure,
    Other,
}

impl FailureCategory {
    /// Every category, in the order the dashboard and `--stats` list them.
    pub const ALL: [FailureCategory; 27] = [
        Self::SourceNotFound,
        Self::Network,
        Self::UpstreamApi,
        Self::HashMismatch,
        Self::Eval,
        Self::Rewrite,
        Self::FetcherStatic,
        Self::HashNotLocated,
        Self::NoSdist,
        Self::OutsideRepo,
        Self::GitPr,
        Self::Patch,
        Self::SourceLayout,
        Self::MissingDependency,
        Self::DependencyVersion,
        Self::Configure,
        Self::Compile,
        Self::Link,
        Self::Test,
        Self::ImportCheck,
        Self::Install,
        Self::Crash,
        Self::Timeout,
        Self::Oom,
        Self::DependencyFailed,
        Self::Infrastructure,
        Self::Other,
    ];

    /// The snake_case name stored in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SourceNotFound => "source_not_found",
            Self::Network => "network",
            Self::UpstreamApi => "upstream_api",
            Self::HashMismatch => "hash_mismatch",
            Self::Eval => "eval",
            Self::Rewrite => "rewrite",
            Self::FetcherStatic => "fetcher_static",
            Self::HashNotLocated => "hash_not_located",
            Self::NoSdist => "no_sdist",
            Self::OutsideRepo => "outside_repo",
            Self::GitPr => "git_pr",
            Self::Patch => "patch",
            Self::SourceLayout => "source_layout",
            Self::MissingDependency => "missing_dependency",
            Self::DependencyVersion => "dependency_version",
            Self::Configure => "configure",
            Self::Compile => "compile",
            Self::Link => "link",
            Self::Test => "test",
            Self::ImportCheck => "import_check",
            Self::Install => "install",
            Self::Crash => "crash",
            Self::Timeout => "timeout",
            Self::Oom => "oom",
            Self::DependencyFailed => "dependency_failed",
            Self::Infrastructure => "infrastructure",
            Self::Other => "other",
        }
    }

    /// One-line definition (the LLM prompt lists these).
    pub fn description(self) -> &'static str {
        match self {
            Self::SourceNotFound => {
                "the new source does not exist upstream (HTTP 404/410, missing tag or repository)"
            },
            Self::Network => {
                "a download failed for a transient reason (DNS, connection, 5xx, retries exhausted)"
            },
            Self::UpstreamApi => {
                "the release API failed or listed nothing usable (rate limit, 403, no compatible release)"
            },
            Self::HashMismatch => {
                "a fixed-output derivation or vendored dependency hash is out of date"
            },
            Self::Eval => {
                "Nix evaluation failed (missing attribute, assertion, undefined variable, broken/unfree)"
            },
            Self::Rewrite => {
                "the tool could not rewrite the .nix file (attribute not found or ambiguous)"
            },
            Self::FetcherStatic => {
                "the fetcher does not follow `version` (literal tag, rev or URL)"
            },
            Self::HashNotLocated => "the tool could not locate or discover a hash to replace",
            Self::NoSdist => "the PyPI release has no sdist for an sdist-based package",
            Self::OutsideRepo => "the package or entry point is defined outside the repository",
            Self::GitPr => "committing, pushing or opening the pull request failed",
            Self::Patch => "a patch or substitution no longer applies to the new source",
            Self::SourceLayout => {
                "the new source has a different layout (missing file or directory, unpack failure)"
            },
            Self::MissingDependency => {
                "a build or runtime dependency, module, library, header or tool is missing"
            },
            Self::DependencyVersion => {
                "a dependency is present in the wrong version or with an incompatible API"
            },
            Self::Configure => "the configure step failed (CMake, meson, autoconf)",
            Self::Compile => {
                "compilation failed (compiler error, Rust/Go/Python build backend error)"
            },
            Self::Link => "linking failed (undefined reference or symbol)",
            Self::Test => "the test suite failed",
            Self::ImportCheck => "the Python imports check failed",
            Self::Install => "installing or fixing up the outputs failed",
            Self::Crash => "a tool crashed (segmentation fault, abort, compiler internal error)",
            Self::Timeout => "the build timed out",
            Self::Oom => "the build ran out of memory or was killed",
            Self::DependencyFailed => "a dependency of the package failed to build, cause unknown",
            Self::Infrastructure => {
                "a problem of the tool or build host (daemon, disk, nixfmt, policy limit)"
            },
            Self::Other => "none of the above",
        }
    }

    /// Parse a stored name.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }
}

impl fmt::Display for FailureCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FailureCategory {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown failure category '{s}'"))
    }
}

/// Which layer decided the category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategorySource {
    /// The tool's own message, `error_type` or `phase`.
    Structured,
    /// A regex over the failing derivation's log (or a nix-level message).
    Rule,
    /// Only the stdenv phase the build failed in.
    Phase,
    /// Nothing matched (`other`, or `dependency_failed` from the drv alone).
    Fallback,
    /// The optional LLM fallback (`categorize-failures --llm`).
    Llm,
}

impl CategorySource {
    pub const ALL: [CategorySource; 5] = [
        Self::Structured,
        Self::Rule,
        Self::Phase,
        Self::Fallback,
        Self::Llm,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Structured => "structured",
            Self::Rule => "rule",
            Self::Phase => "phase",
            Self::Fallback => "fallback",
            Self::Llm => "llm",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }
}

/// A stored failure to classify.
#[derive(Debug, Clone, Copy, Default)]
pub struct FailureInput<'a> {
    pub log: &'a str,
    /// `UpdateError::error_type_name()`, when known.
    pub error_type: Option<&'a str>,
    /// `UpdatePhase::as_str()` of the failed workflow phase, when known.
    pub phase: Option<&'a str>,
    pub attr_path: &'a str,
    /// The package's `pname`, when known.
    pub pname: Option<&'a str>,
    /// `update_logs.drv_path`: the pre-update drv, or a synthetic key.
    pub drv_path: Option<&'a str>,
    /// Target version of the attempt: a failing drv named with it (the new
    /// source of a monorepo package, `azure-sdk-for-python-41.9.0-source`)
    /// is the package's own.
    pub new_version: Option<&'a str>,
}

/// The result of [`classify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub category: FailureCategory,
    /// The stdenv phase the failing derivation was in (`buildPhase`).
    pub phase: Option<String>,
    /// What failed: dependency, patch file, symbol, test id, URL, ….
    pub detail: Option<String>,
    /// The failing derivation (`/nix/store/…drv`).
    pub failed_drv: Option<String>,
    /// The failing derivation is not the package's own (a dependency).
    pub dependency_failed: bool,
    pub source: CategorySource,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|e| panic!("invalid regex {pattern}: {e}"))
}

macro_rules! lazy_re {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pattern));
    };
}

lazy_re!(BLOCK_START, r"(?i)\blast \d+ log lines:");
lazy_re!(BLOCK_LINE, r"^\s*>(?: |$)");
lazy_re!(
    FAILED_DRV,
    r"(?:Cannot build|builder for) '(/nix/store/[^']+\.drv)'"
);
lazy_re!(EXIT_CODE, r"failed with exit code (\d+)");
lazy_re!(SIGNAL, r"(?:due to|killed by) signal (\d+)");
lazy_re!(
    PHASE_MARKER,
    r#"^(?:Running phase: (\w+)|@nix \{ "action": "setPhase", "phase": "(\w+)" \})"#
);
lazy_re!(
    LEGACY_PHASE,
    r"^(unpacking sources|patching sources|configuring|building|running tests|installing|post-installation fixup)$"
);

/// One rule: a category and a regex whose first capture group (if any) is
/// the detail.
struct Rule {
    category: FailureCategory,
    re: Regex,
}

fn rules(table: &[(FailureCategory, &str)]) -> Vec<Rule> {
    table
        .iter()
        .map(|(category, pattern)| Rule {
            category: *category,
            re: re(pattern),
        })
        .collect()
}

/// The tool's own messages, matched against the log's first line.
static STRUCTURED_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    use FailureCategory::*;
    rules(&[
        (OutsideRepo, r"(\S+) is outside repository"),
        (FetcherStatic, r"fetcher does not follow the version"),
        (
            FetcherStatic,
            r"Expected hash mismatch error but build succeeded|Build unexpectedly succeeded with invalid hash",
        ),
        (NoSdist, r"has no sdist"),
        (
            Rewrite,
            r"^(?:\w+ )?'([^']+)' not found|does not appear exactly once in|has no tag(?:,| or) rev|variants\.nix not found|No parseable variant|would create invalid Nix syntax|Failed to parse Nix file|Could not find .* in file",
        ),
        (
            HashNotLocated,
            r"hash could not be located|^(\S+) does not appear in|Gave up refreshing fixed-output derivation hashes",
        ),
        (
            SourceNotFound,
            r"API request failed with status: (40[4]|410)",
        ),
        (
            UpstreamApi,
            r"(?i)API request failed with status: (\d+)|rate limit|No compatible releases found|Failed to find compatible release|No releases found",
        ),
        (
            GitPr,
            r"nothing staged to commit|^git (?:commit|push|add|status) failed|Failed to (?:push branch|create branch|commit changes|stage changes|create (?:PR|pull request))|Not in a git repository",
        ),
        (
            Infrastructure,
            r"Rebuild count \d+ exceeds threshold|nixfmt formatting failed|Failed to run nixfmt|Failed to execute nix",
        ),
    ])
});

// Request-level network errors of the tool itself (no build involved).
lazy_re!(
    TOOL_NETWORK,
    r"(?i)error sending request|connection refused|dns error|could not resolve host|operation timed out|connection reset|connection closed"
);

// Messages whose remaining text is a nix log: when that log shows nothing
// more specific, the hash could not be discovered.
lazy_re!(
    HASH_WRAPPER,
    r"^Could not (?:extract correct \S+ from build error|discover the hash)"
);

lazy_re!(
    FOD_HASH_MISMATCH,
    r"hash mismatch in fixed-output derivation '([^']+)'"
);
lazy_re!(NO_MIRROR, r"cannot download (\S+) from any mirror");
lazy_re!(
    UNABLE_TO_DOWNLOAD,
    r"(?m)^error: unable to download '([^']+)': HTTP error (\d+)"
);
lazy_re!(
    HTTP_GONE,
    r"returned error: (?:404|410)\b|HTTP error (?:404|410)\b"
);
lazy_re!(
    NIX_TIMEOUT,
    r"timed out after \d+ seconds|building of '[^']+' timed out|silent for \d+ seconds"
);
lazy_re!(
    NIX_INFRA,
    r"No space left on device|Nix daemon disconnected unexpectedly|cannot connect to socket at|failed to start SSH connection|Failed to find a machine for remote build|cannot connect to daemon|error: unexpected end-of-file"
);
lazy_re!(
    NIX_EVAL,
    r"(?m)^\s*error: ((?:undefined variable|attribute '[^']+' missing|infinite recursion|assertion .* failed|attribute '[^']+' in selection path '[^']+' not found|syntax error|evaluation aborted|.*is marked as broken|.*has an unfree license|.*is not available on the requested hostPlatform|.*called with unexpected argument|.*called without required argument|.*value is \w+ while a \w+ was expected|cannot coerce).*)"
);
lazy_re!(
    EVAL_TRACE,
    r"(?m)^\s*… while evaluating|while evaluating the attribute"
);

/// Download problems in a fetcher's log (only when the block has no stdenv
/// phase marker: a build that tries the network is a packaging problem).
static FETCH_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    use FailureCategory::*;
    rules(&[
        (
            SourceNotFound,
            r"curl: \(22\) The requested URL returned error: (?:404|410)",
        ),
        (
            SourceNotFound,
            r"fatal: (?:remote error: )?repository '([^']+)' not found|fatal: couldn't find remote ref (\S+)|error: pathspec '([^']+)' did not match",
        ),
        (
            Network,
            r"curl: \((?:6|7|18|28|35|52|56)\)|curl: \(22\) The requested URL returned error: (?:5\d\d|403|429)|Could not resolve host: (\S+)|Temporary failure in name resolution|Connection (?:refused|reset by peer|timed out)|cannot download (\S+) from any mirror",
        ),
    ])
});

/// Rules over the failing derivation's block, most specific first.
static BLOCK_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    use FailureCategory::*;
    rules(&[
        (
            HashMismatch,
            r"hash mismatch in fixed-output derivation '([^']+)'|ERROR: (\w+Hash)(?: or \w+)? is out of date|(?i)(cargoHash|vendorHash|npmDepsHash) is out of date",
        ),
        (Timeout, r"timed out after \d+ seconds"),
        (
            Oom,
            r"(?i)out of memory|Cannot allocate memory|virtual memory exhausted|std::bad_alloc|(?m)^Killed$|Killed signal terminated program (\S+)",
        ),
        (
            Crash,
            r"(?:\b(\S+) interrupted by )?SIGSEGV|Segmentation fault|core dumped|SIGABRT|SIGILL|Illegal instruction|Bus error|stack overflow|internal compiler error",
        ),
        (
            Patch,
            r"Hunk #\d+ FAILED|can't find file to patch|Reversed \(or previously applied\) patch detected|substituteStream\(\)[^:\n]*: ERROR: pattern .* doesn't match anything in file '([^']+)'|error: patch failed: (\S+)|patch does not apply|patch: \*\*\*\* ",
        ),
        (
            SourceLayout,
            r"substitute(?:Stream)?\(\)[^:\n]*: ERROR: file '([^']+)' does not exist|No such file or directory: '((?:[^']*/)?(?:setup\.py|pyproject\.toml|setup\.cfg|CMakeLists\.txt|meson\.build|Makefile|configure|Cargo\.toml|go\.mod|package\.json))'|do not know how to unpack source archive (\S+)|unpacker appears to have produced no directories|unpacker produced multiple directories|\bcd: ([^:\s]+): No such file or directory|cannot stat '([^']+)': No such file or directory|neither 'setup\.py' nor 'pyproject\.toml' found",
        ),
        (
            DependencyVersion,
            r"- (\S+ not satisfied by version \S+)|Could NOT find (\w+): Found unsuitable version|ImportError: cannot import name '([^']+)'|Found duplicated packages in closure for dependency '([^']+)'|Dependency \S+ found: NO found (\S+ but need: \S+ \S+)|requires? (\S+) (?:version )?[<>=]=? ?[\d.]+,? but (?:version )?[\d.]+ is",
        ),
        (
            MissingDependency,
            r"(?m)^\s*- (\S+) not installed|Backend '([^']+)' is not available|ModuleNotFoundError: No module named '([^']+)'|Could NOT find (\w+)|No package '([^']+)' found|Dependency \x22?([\w.+-]+)\x22? not found|Could not find a package configuration file provided by \x22([^\x22]+)\x22|fatal error: ([\w/.+-]+): No such file or directory|cannot find -l(\S+)|/bin/sh: (?:\d+: |line \d+: )?([^:\s]+): (?:command )?not found|(?m)^(?:\S+: line \d+: )?([\w.+-]+): command not found|Could not find a version that satisfies the requirement (\S+)|The system library `([^`]+)` required by crate|no required module provides package (\S+)|Program '([^']+)' not found or not executable|Command '([^']+)' not found|Package (\S+) was not found in the pkg-config search path|could not find system library '([^']+)'",
        ),
        (
            Link,
            r"undefined reference to [`']([^'`]+)'|undefined symbol: (\S+)|multiple definition of [`']([^'`]+)'|ld returned \d+ exit status|linker command failed|error: linking with `([^`]+)`",
        ),
        (
            Configure,
            r"CMake Error at ([^\s:]+:\d+)|CMake Error: (.+)|meson\.build:\d+:\d+: ERROR: (.+)|configure: error: (.+)|ERROR: Problem encountered: (.+)|autoreconf: error",
        ),
        (
            Test,
            r"(?m)^FAILED (\S+::\S+)|(?m)^ERROR (\S+::\S+)|=+ (?:\d+ failed|FAILURES) |test result: FAILED|--- FAIL: (\S+)|\b\d+ tests? failed|Errors while running CTest|(?m)^FAIL: (\S+)|make(?:\[\d+\])?: \*\*\* \[[^\]]*\b(?:check|test)\b|error: test failed",
        ),
        (
            ImportCheck,
            r"Check whether the following modules can be imported: (.+)",
        ),
        (
            Install,
            r"ERROR: noBrokenSymlinks: (.+)|install: cannot (?:stat|create) '([^']+)'|ERROR: (\S+\.whl) is not a supported wheel",
        ),
        (
            Compile,
            r"error\[(E\d{4})\]|could not compile `([^`]+)`|(?m)^[^\s:]+:\d+:\d+: (?:fatal )?error: (.+)|error (TS\d+)|SyntaxError: (.+)|\.go:\d+:\d+: (.+)|ninja: build stopped|Backend subprocess exited when trying to invoke build_wheel|error: command '([^']+)' failed|make(?:\[\d+\])?: \*\*\* |cannot find symbol",
        ),
    ])
});

// Progress noise the LLM window drops (curl meters, ninja counters).
lazy_re!(
    PROGRESS,
    r"^\s*(?:% Total|Dload|\d+\s+\d+\s+\d+\s+\d+|\[\d+/\d+\]|Compiling \S+ v\d|Downloaded \S+ v\d)"
);
lazy_re!(
    ERRORISH,
    r"(?i)\b(?:error|failed|fatal|exception|traceback|not found|cannot|undefined|unmet)\b"
);

/// A warning line (nix's `warning:` and curl's `Warning:`), with or
/// without the block's `> ` prefix.
fn is_warning(line: &str) -> bool {
    let line = line.trim_start();
    let line = line.strip_prefix('>').map_or(line, str::trim_start);
    line.get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("warning:"))
}

/// `log` without its warning lines.
pub fn strip_warnings(log: &str) -> String {
    log.lines()
        .filter(|l| !is_warning(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether `log` shows a failed derivation build (`Cannot build '…'` or
/// the older `builder for '…' failed`).
pub fn is_build_failure(log: &str) -> bool {
    FAILED_DRV.is_match(log)
}

/// The parts of a nix-build log [`classify`] reads.
#[derive(Debug, Default)]
struct NixLog {
    /// The log without warning lines.
    text: String,
    /// The first failing derivation's tail, `> ` stripped, warnings dropped.
    block: Option<Vec<String>>,
    failed_drv: Option<String>,
    exit_code: Option<i32>,
    signal: Option<i32>,
}

impl NixLog {
    fn parse(log: &str) -> Self {
        let lines: Vec<&str> = log.lines().filter(|l| !is_warning(l)).collect();
        let text = lines.join("\n");
        let mut parsed = NixLog {
            text,
            ..Self::default()
        };
        let Some(start) = lines.iter().position(|l| BLOCK_START.is_match(l)) else {
            // No tail block: take the first failed drv and its reason.
            if let Some(i) = lines.iter().position(|l| FAILED_DRV.is_match(l)) {
                parsed.read_header(&lines[i..lines.len().min(i + 4)]);
            }
            return parsed;
        };
        let header_start = (0..=start)
            .rev()
            .take(12)
            .find(|&i| FAILED_DRV.is_match(lines[i]))
            .unwrap_or(start);
        parsed.read_header(&lines[header_start..=start]);
        let block = lines[start + 1..]
            .iter()
            .take_while(|l| BLOCK_LINE.is_match(l))
            .map(|l| {
                let l = l.trim_start();
                let l = l.strip_prefix('>').unwrap_or(l);
                l.strip_prefix(' ').unwrap_or(l).to_owned()
            })
            .collect();
        parsed.block = Some(block);
        parsed
    }

    fn read_header(&mut self, lines: &[&str]) {
        for line in lines {
            if self.failed_drv.is_none() {
                self.failed_drv = FAILED_DRV.captures(line).map(|c| c[1].to_owned());
            }
            if let Some(c) = EXIT_CODE.captures(line) {
                self.exit_code = c[1].parse().ok();
            }
            if let Some(c) = SIGNAL.captures(line) {
                self.signal = c[1].parse().ok();
            }
        }
    }

    fn block_text(&self) -> Option<String> {
        self.block.as_ref().map(|b| b.join("\n"))
    }

    /// The last stdenv phase marker in the block.
    fn phase(&self) -> Option<String> {
        self.block.as_ref()?.iter().rev().find_map(|l| {
            if let Some(c) = PHASE_MARKER.captures(l.trim_end()) {
                return c.get(1).or_else(|| c.get(2)).map(|m| m.as_str().to_owned());
            }
            LEGACY_PHASE.captures(l.trim_end()).map(|c| {
                match &c[1] {
                    "unpacking sources" => "unpackPhase",
                    "patching sources" => "patchPhase",
                    "configuring" => "configurePhase",
                    "building" => "buildPhase",
                    "running tests" => "checkPhase",
                    "installing" => "installPhase",
                    _ => "fixupPhase",
                }
                .to_owned()
            })
        })
    }
}

/// `/nix/store/<hash>-name.drv` → `name`.
fn drv_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    let base = base.strip_suffix(".drv").unwrap_or(base);
    match base.split_once('-') {
        Some((hash, rest)) if hash.len() == 32 => rest,
        _ => base,
    }
}

/// Lowercase, `_` → `-` (PEP 503-ish), for comparing package names.
fn normalize(name: &str) -> String {
    name.to_ascii_lowercase().replace(['_', '.'], "-")
}

/// Names the package's own derivations carry: its pname, the name of its
/// pre-update drv without the version and the last attr path segment.
fn own_names(input: &FailureInput<'_>) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(pname) = input.pname.filter(|p| !p.is_empty()) {
        names.push(normalize(pname));
    }
    if let Some(drv) = input.drv_path.filter(|d| d.starts_with("/nix/store/")) {
        let name = drv_name(drv);
        // Drop the version: from the first `-<digit>`.
        let cut = name
            .match_indices('-')
            .find(|(i, _)| {
                name[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
            })
            .map_or(name.len(), |(i, _)| i);
        let mut name = &name[..cut];
        // `python3.14-foo` → `foo`
        if let Some(rest) = name.strip_prefix("python") {
            if let Some((_, rest)) = rest.split_once('-') {
                name = rest;
            }
        }
        names.push(normalize(name));
    }
    let last = crate::groups::split_attr_path(input.attr_path)
        .last()
        .map(|s| s.trim_matches('"').to_owned())
        .unwrap_or_default();
    names.push(normalize(&last));
    names.retain(|n| n.len() >= 2);
    names.dedup();
    names
}

/// Whether the failing drv `failed` belongs to the package (its own drv,
/// or a source/vendor FOD named after it).
fn is_own_drv(failed: &str, names: &[String], new_version: Option<&str>) -> bool {
    let name = drv_name(failed);
    let with_version = new_version
        .filter(|v| !v.is_empty())
        .is_some_and(|version| {
            let needle = format!("-{version}");
            name.match_indices(&needle).any(|(i, m)| {
                name[i + m.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c == '-' || c == '.')
            })
        });
    // fetchFromGitHub & co. name their FOD `source` by default.
    let generic_source = name == "source";
    let failed = normalize(name);
    with_version
        || generic_source
        || names.iter().any(|name| {
            failed.match_indices(name.as_str()).any(|(i, m)| {
                let before = failed[..i].chars().next_back();
                let after = failed[i + m.len()..].chars().next();
                before.is_none_or(|c| c == '-') && after.is_none_or(|c| c == '-')
            })
        })
}

/// The first capture group that matched, cleaned up.
fn first_group(caps: &regex::Captures<'_>) -> Option<String> {
    caps.iter()
        .skip(1)
        .flatten()
        .next()
        .map(|m| clean_detail(m.as_str()))
}

fn clean_detail(s: &str) -> String {
    let s = s.trim().trim_end_matches(['.', ',', ':', ';']).trim();
    // A store item (not a file inside one) → its name.
    let s = if s
        .strip_prefix("/nix/store/")
        .is_some_and(|rest| !rest.contains('/'))
    {
        drv_name(s)
    } else {
        s
    };
    crate::text::head(s, 200).to_owned()
}

/// The patch a `patch`-category failure is about: the last `applying patch`
/// line before the failure.
fn patch_file(block: &str, failure_at: usize) -> Option<String> {
    lazy_re!(APPLYING, r"applying patch (\S+)");
    APPLYING
        .captures_iter(&block[..failure_at])
        .last()
        .map(|c| clean_detail(drv_name(&c[1])))
}

/// `ERROR Unmet dependencies` (pypa build): the first requirement, and
/// whether it is missing (`found: not installed`) or the wrong version.
fn unmet_dependencies(block: &str) -> Option<(FailureCategory, Option<String>)> {
    let idx = block.find("ERROR Unmet dependencies")?;
    let rest = &block[idx..];
    let requirement = rest
        .lines()
        .skip(1)
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("wanted:") && !l.starts_with("found:"))
        .map(clean_detail);
    let found = rest
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("found:"))
        .map(str::trim);
    let category = match found {
        Some("not installed") | None => FailureCategory::MissingDependency,
        Some(_) => FailureCategory::DependencyVersion,
    };
    Some((category, requirement))
}

/// A toolchain older than the source requires (`go.mod`'s `go`, Cargo's
/// `rust-version`, `cmake_minimum_required`, meson's `meson_version`, pip's
/// `requires-python`): `(tool, requirement, running version)` per message.
/// The package set has to move first, so these are `dependency_version`,
/// not `compile`/`configure`.
static TOOLCHAIN_RULES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    [
        // go: go.mod requires go >= 1.27.3 (running go 1.27.1; GOTOOLCHAIN=local)
        (
            "go",
            r"\bgo: \S+ requires go (?P<req>>= ?[\w.-]+) \(running go (?P<have>[\w.-]+)",
        ),
        // cargo: package `foo v1.0.0` cannot be built because it requires
        // rustc 1.90 or newer, while the currently active rustc version is 1.88.0
        (
            "rustc",
            r"requires rustc (?P<req>[\w.-]+) or newer, while the currently active rustc version is (?P<have>[\w.-]+)",
        ),
        // cargo: rustc 1.88.0 is not supported by the following package:
        //   foo@1.0.0 requires rustc 1.90
        (
            "rustc",
            r"rustc (?P<have>[\w.-]+) is not supported by the following packages?:\s+\S+ requires rustc (?P<req>[\w.-]+)",
        ),
        // CMake 3.30 or higher is required.  You are running version 3.29.6
        (
            "cmake",
            r"CMake (?P<req>[\d.]+) or higher is required\.\s+You are running version (?P<have>[\w.-]+)",
        ),
        // meson.build:1:0: ERROR: Meson version is 1.5.1 but project requires >= 1.6.0
        (
            "meson",
            r"Meson version is (?P<have>[\w.-]+) but project requires (?P<req>[<>=!~]+ ?[\w.-]+)",
        ),
        // ERROR: Package 'foo' requires a different Python: 3.11.9 not in '>=3.12'
        (
            "python",
            r"requires a different Python: (?P<have>[\w.+-]+) not in '(?P<req>[^']+)'",
        ),
    ]
    .into_iter()
    .map(|(tool, pattern)| (tool, re(pattern)))
    .collect()
});

/// The first toolchain-too-old message in `block`, as a detail like
/// `go >= 1.27.3 (have 1.27.1)`.
fn toolchain_too_old(block: &str) -> Option<String> {
    TOOLCHAIN_RULES.iter().find_map(|(tool, re)| {
        let caps = re.captures(block)?;
        let req = caps["req"].trim();
        let req = if req.starts_with(|c: char| c.is_ascii_digit()) {
            format!(">= {req}")
        } else {
            req.to_owned()
        };
        Some(clean_detail(&format!(
            "{tool} {req} (have {})",
            caps["have"].trim_end_matches('.')
        )))
    })
}

/// Category for the stdenv phase a build failed in.
fn phase_category(phase: &str) -> Option<FailureCategory> {
    use FailureCategory::*;
    let category = match phase {
        "unpackPhase" => SourceLayout,
        "patchPhase" => Patch,
        "configurePhase" => Configure,
        "pythonImportsCheckPhase" => ImportCheck,
        "pythonRuntimeDepsCheckHook" | "pythonCatchConflictsPhase" => DependencyVersion,
        "installPhase" | "fixupPhase" | "distPhase" | "pypaInstallPhase" | "postInstall" => Install,
        p if p.contains("Check") || p.starts_with("pytest") || p.contains("test") => Test,
        p if p.starts_with("build") || p.ends_with("BuildPhase") || p.contains("Build") => Compile,
        p if p.contains("onfigure") => Configure,
        p if p.contains("nstall") => Install,
        _ => return None,
    };
    Some(category)
}

/// Category from a structured `error_type` alone.
fn error_type_category(error_type: &str) -> Option<FailureCategory> {
    match error_type {
        "GitError" => Some(FailureCategory::GitPr),
        "MetadataError" => Some(FailureCategory::Eval),
        "VersionConstraintError" => Some(FailureCategory::UpstreamApi),
        "InfrastructureError" => Some(FailureCategory::Infrastructure),
        _ => None,
    }
}

struct Ctx {
    phase: Option<String>,
    failed_drv: Option<String>,
    dependency: bool,
}

impl Ctx {
    fn done(
        &self,
        category: FailureCategory,
        detail: Option<String>,
        source: CategorySource,
    ) -> Classification {
        Classification {
            category,
            phase: self.phase.clone(),
            detail: detail.filter(|d| !d.is_empty()),
            failed_drv: self.failed_drv.clone(),
            dependency_failed: self.dependency,
            source,
        }
    }
}

/// Classify one stored failure. Pure; see the module docs for the layers.
pub fn classify(input: &FailureInput<'_>) -> Classification {
    use FailureCategory::*;
    let nix = NixLog::parse(input.log);
    let dependency = nix
        .failed_drv
        .as_deref()
        .is_some_and(|drv| !is_own_drv(drv, &own_names(input), input.new_version));
    let ctx = Ctx {
        phase: nix.phase(),
        failed_drv: nix.failed_drv.clone(),
        dependency,
    };
    let head = nix
        .text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let has_block = nix.block.is_some();

    // 1. Structured: the tool's own messages, error_type and phase.
    if let Some(cause) = crate::groups::parse_failure_message(head) {
        return Classification {
            dependency_failed: true,
            ..ctx.done(
                DependencyFailed,
                Some(cause.attr),
                CategorySource::Structured,
            )
        };
    }
    for rule in STRUCTURED_RULES.iter() {
        if let Some(caps) = rule.re.captures(head) {
            let detail = match rule.category {
                // The status code alone says little; keep the message.
                UpstreamApi | SourceNotFound | GitPr | Infrastructure => Some(clean_detail(head)),
                _ => first_group(&caps),
            };
            return ctx.done(rule.category, detail, CategorySource::Structured);
        }
    }
    if input.phase == Some("agent_fix") {
        return ctx.done(
            Infrastructure,
            Some("agent".to_owned()),
            CategorySource::Structured,
        );
    }
    if let Some(category) = input.error_type.and_then(error_type_category) {
        if !has_block || category == GitPr {
            return ctx.done(
                category,
                Some(clean_detail(head)),
                CategorySource::Structured,
            );
        }
    }

    // 2. Nix-level messages from the whole (warning-free) log.
    if let Some(caps) = FOD_HASH_MISMATCH.captures(&nix.text) {
        return ctx.done(
            HashMismatch,
            Some(clean_detail(&caps[1])),
            CategorySource::Rule,
        );
    }
    if let Some(caps) = NO_MIRROR.captures(&nix.text) {
        let category = if HTTP_GONE.is_match(&nix.text) {
            SourceNotFound
        } else {
            Network
        };
        return ctx.done(category, Some(clean_detail(&caps[1])), CategorySource::Rule);
    }
    // A substituter's `.narinfo` lookup failing is no build failure when a
    // derivation then got built and failed: nix falls back to building.
    if let Some(caps) = UNABLE_TO_DOWNLOAD
        .captures_iter(&nix.text)
        .find(|caps| !(has_block && caps[1].ends_with(".narinfo")))
    {
        let category = if matches!(&caps[2], "404" | "410") {
            SourceNotFound
        } else {
            Network
        };
        return ctx.done(category, Some(clean_detail(&caps[1])), CategorySource::Rule);
    }
    if NIX_TIMEOUT.is_match(&nix.text) {
        return ctx.done(Timeout, None, CategorySource::Rule);
    }
    if let Some(m) = NIX_INFRA.find(&nix.text) {
        return ctx.done(
            Infrastructure,
            Some(clean_detail(m.as_str())),
            CategorySource::Rule,
        );
    }
    if !has_block {
        if let Some(caps) = NIX_EVAL.captures(&nix.text) {
            return ctx.done(Eval, first_group(&caps), CategorySource::Rule);
        }
        if EVAL_TRACE.is_match(&nix.text) {
            return ctx.done(Eval, None, CategorySource::Rule);
        }
        if TOOL_NETWORK.is_match(head) {
            return ctx.done(
                Network,
                Some(clean_detail(head)),
                CategorySource::Structured,
            );
        }
    }

    // 3. Rules over the failing derivation's block. A text without any
    //    failed derivation is no multi-derivation build log (a single
    //    builder's output, or a tool message): the rules read all of it.
    let rule_text = match nix.block_text() {
        Some(block) => Some(block),
        None if nix.failed_drv.is_none() => Some(nix.text.clone()),
        None => None,
    };
    if let Some(text) = rule_text {
        if let Some(result) = classify_block(&text, &nix, &ctx) {
            return result;
        }
    }
    match (nix.exit_code, nix.signal) {
        (_, Some(9)) | (Some(137), _) => return ctx.done(Oom, None, CategorySource::Rule),
        (_, Some(6 | 11)) | (Some(134 | 139), _) => {
            return ctx.done(Crash, None, CategorySource::Rule);
        },
        (Some(127), _) => return ctx.done(MissingDependency, None, CategorySource::Rule),
        _ => {},
    }

    // 4. The phase the build failed in.
    if let Some(category) = ctx.phase.as_deref().and_then(phase_category) {
        return ctx.done(category, None, CategorySource::Phase);
    }

    // 5. Late structured fallbacks, then nothing.
    match input.error_type {
        Some("TestError") => return ctx.done(Test, None, CategorySource::Structured),
        Some("HashMismatchError") => {
            return ctx.done(HashMismatch, None, CategorySource::Structured);
        },
        Some("NetworkError") if !has_block && nix.failed_drv.is_none() => {
            return ctx.done(
                Network,
                Some(clean_detail(head)),
                CategorySource::Structured,
            );
        },
        _ => {},
    }
    if HASH_WRAPPER.is_match(head) && !has_block {
        return ctx.done(HashNotLocated, None, CategorySource::Structured);
    }
    if dependency {
        let detail = ctx.failed_drv.as_deref().map(clean_detail);
        return ctx.done(DependencyFailed, detail, CategorySource::Fallback);
    }
    ctx.done(Other, None, CategorySource::Fallback)
}

fn classify_block(block: &str, nix: &NixLog, ctx: &Ctx) -> Option<Classification> {
    use FailureCategory::*;
    let fetcher = nix.phase().is_none();
    if fetcher {
        for rule in FETCH_RULES.iter() {
            if let Some(caps) = rule.re.captures(block) {
                let detail = first_group(&caps).or_else(|| last_url(block));
                return Some(ctx.done(rule.category, detail, CategorySource::Rule));
            }
        }
    }
    if let Some((category, detail)) = unmet_dependencies(block) {
        return Some(ctx.done(category, detail, CategorySource::Rule));
    }
    if let Some(detail) = toolchain_too_old(block) {
        return Some(ctx.done(DependencyVersion, Some(detail), CategorySource::Rule));
    }
    for rule in BLOCK_RULES.iter() {
        let Some(caps) = rule.re.captures(block) else {
            continue;
        };
        let detail = match rule.category {
            Patch => first_group(&caps).or_else(|| {
                let at = caps.get(0).map_or(block.len(), |m| m.start());
                patch_file(block, at)
            }),
            _ => first_group(&caps),
        };
        return Some(ctx.done(rule.category, detail, CategorySource::Rule));
    }
    None
}

/// The last URL a fetcher tried.
fn last_url(block: &str) -> Option<String> {
    lazy_re!(TRYING, r"trying (https?://\S+)");
    TRYING
        .captures_iter(block)
        .last()
        .map(|c| clean_detail(&c[1]))
}

/// Map a classification onto the coarse cause `UpdateError::BuildError`
/// carries (used by the autofix prompts).
pub fn build_failure_cause(
    classification: &Classification,
) -> Option<crate::commands::update::errors::BuildFailureCause> {
    use crate::commands::update::errors::BuildFailureCause as Cause;
    let detail = classification.detail.clone().unwrap_or_default();
    Some(match classification.category {
        FailureCategory::Patch => Cause::ObsoletePatch { patch_file: detail },
        FailureCategory::Link => Cause::LinkError {
            missing_symbol: detail,
        },
        FailureCategory::MissingDependency => Cause::MissingDependency { package: detail },
        FailureCategory::DependencyVersion => Cause::IncompatibleVersion {
            component: detail,
            issue: String::new(),
        },
        FailureCategory::Compile => Cause::CompilerError { error_type: detail },
        FailureCategory::Test => Cause::TestFailure { test: detail },
        _ => return None,
    })
}

// ── Optional LLM fallback ──────────────────────────────────────────────────

/// Maximum number of lines [`llm_window`] returns.
pub const LLM_WINDOW_LINES: usize = 150;

/// Whether a classification is weak enough to ask the LLM about.
pub fn wants_llm(classification: &Classification) -> bool {
    classification.category == FailureCategory::Other
        || classification.source == CategorySource::Phase
}

/// The part of a log the LLM sees: the failing block (`> ` stripped) or,
/// without one, the log, both without warnings and progress lines. When
/// longer than [`LLM_WINDOW_LINES`]: the last phase line, ±10 lines around
/// the first error-like line, and the tail.
pub fn llm_window(log: &str) -> String {
    let nix = NixLog::parse(log);
    let lines: Vec<String> = match nix.block {
        Some(block) if !block.iter().all(|l| l.trim().is_empty()) => block,
        _ => nix.text.lines().map(str::to_owned).collect(),
    };
    let lines: Vec<&str> = lines
        .iter()
        .map(|l| l.trim_end())
        .filter(|l| !l.is_empty() && !PROGRESS.is_match(l))
        .collect();
    if lines.len() <= LLM_WINDOW_LINES {
        return lines.join("\n");
    }
    let mut keep = vec![false; lines.len()];
    if let Some(i) = lines.iter().rposition(|l| PHASE_MARKER.is_match(l)) {
        keep[i] = true;
    }
    if let Some(i) = lines.iter().position(|l| ERRORISH.is_match(l)) {
        for k in keep
            .iter_mut()
            .take((i + 11).min(lines.len()))
            .skip(i.saturating_sub(10))
        {
            *k = true;
        }
    }
    let mut budget = LLM_WINDOW_LINES.saturating_sub(keep.iter().filter(|k| **k).count());
    for k in keep.iter_mut().rev() {
        if budget == 0 {
            break;
        }
        if !*k {
            *k = true;
            budget -= 1;
        }
    }
    let mut out = Vec::new();
    let mut gap = false;
    for (line, kept) in lines.iter().zip(&keep) {
        if *kept {
            if gap {
                out.push("…");
            }
            out.push(line);
            gap = false;
        } else {
            gap = true;
        }
    }
    out.join("\n")
}

/// The chat messages asking the LLM to categorize `window`.
pub fn llm_messages(attr_path: &str, window: &str) -> Vec<ChatMessage> {
    let mut system = String::from(
        "You categorize failed Nix package update builds. Pick exactly one category:\n",
    );
    for category in FailureCategory::ALL {
        system.push_str(&format!(
            "- {}: {}\n",
            category.as_str(),
            category.description()
        ));
    }
    system.push_str(
        "\nAnswer with one JSON object and nothing else: \
         {\"category\": \"<category>\", \"evidence\": \"<one line copied verbatim from the log>\"}. \
         The evidence must be an exact substring of the log that shows the cause.",
    );
    vec![
        ChatMessage::system(system),
        ChatMessage::user(format!("Package: {attr_path}\nLog:\n{window}")),
    ]
}

/// Validate an LLM answer: a JSON object whose `category` is in the enum
/// and whose `evidence` is a verbatim substring of `window`. Anything else
/// is rejected (the deterministic result is kept). The answer's last JSON
/// object with a `category` counts, so prose or a reasoning model's
/// `<think>` text with braces around it doesn't hide it.
pub fn validate_llm_answer(answer: &str, window: &str) -> Option<(FailureCategory, String)> {
    let value = answer
        .match_indices('{')
        .rev()
        .filter_map(|(start, _)| {
            serde_json::Deserializer::from_str(&answer[start..])
                .into_iter::<serde_json::Value>()
                .next()?
                .ok()
        })
        .find(|value| value.get("category").is_some())?;
    let category = FailureCategory::parse(value.get("category")?.as_str()?.trim())?;
    let evidence = value.get("evidence")?.as_str()?.trim();
    (evidence.len() >= 4 && window.contains(evidence))
        .then(|| (category, crate::text::head(evidence, 200).to_owned()))
}

#[cfg(test)]
mod tests;
