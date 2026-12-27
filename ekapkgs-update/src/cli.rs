//! Command-line interface definitions
//!
//! This module contains all clap-related structs and command execution logic.

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{ColorChoice, Parser, Subcommand, ValueEnum};

use crate::commands;
use crate::commands::pr_enhancements::SecurityThreshold;
use crate::config::ConfigFile;
use crate::paths::DEFAULT_DATABASE_PATH;
use crate::vcs_sources::SemverStrategy;

pub const CLI_STYLES: Styles = Styles::styled()
    .header(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .usage(AnsiColor::Green.on_default().effects(Effects::BOLD))
    .literal(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .placeholder(AnsiColor::Cyan.on_default())
    .error(AnsiColor::Red.on_default().effects(Effects::BOLD))
    .valid(AnsiColor::Cyan.on_default().effects(Effects::BOLD))
    .invalid(AnsiColor::Yellow.on_default().effects(Effects::BOLD));

/// When to emit ANSI color in help/usage output.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Default)]
#[value(rename_all = "lower")]
pub enum ColorWhen {
    /// Color when stdout/stderr is a terminal.
    #[default]
    Auto,
    /// Always emit color, even when not a terminal.
    Always,
    /// Never emit color.
    Never,
}

/// Strategy for committing updates in run mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Default, serde::Serialize)]
#[value(rename_all = "lower")]
pub enum CommitStrategy {
    /// Use isolated git worktrees for each update (supports concurrency and PRs).
    #[default]
    Worktrees,
    /// Commit each successful update directly to the current branch
    /// (single-threaded, no PRs).
    Branch,
}

impl From<ColorWhen> for ColorChoice {
    fn from(value: ColorWhen) -> Self {
        match value {
            ColorWhen::Auto => Self::Auto,
            ColorWhen::Always => Self::Always,
            ColorWhen::Never => Self::Never,
        }
    }
}

#[derive(Parser)]
#[command(name = "ekapkgs-update")]
#[command(about = "Update ekapkgs packages", long_about = None)]
#[command(styles = CLI_STYLES)]
pub struct Args {
    /// Coloring
    #[arg(
        long = "color",
        value_name = "WHEN",
        global = true,
        default_value = "auto",
        value_enum
    )]
    pub color: ColorWhen,

    /// Path to TOML config file. Defaults to ~/.config/ekapkgs-update/config.toml
    /// or the EKAPKGS_CONFIG_FILE env var.
    #[arg(long, global = true, value_name = "PATH")]
    pub config_file: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

/// Arguments of `flake-update` (own struct: clap builds each `Args` struct in
/// its own function, keeping `Commands`' builder frame small enough for the
/// 2 MiB test threads).
#[derive(clap::Args)]
pub struct FlakeUpdateArgs {
    /// Inputs to update (default: all inputs)
    pub inputs: Vec<String>,
    /// A `[[repos]]` entry of the config file: its checkout (cloned when
    /// missing), upstream and fork remote
    #[arg(long, conflicts_with_all = ["path", "upstream"])]
    pub repo: Option<String>,
    /// Checkout of the repository (without --repo; default: the current
    /// directory). Cloned from --upstream when it is a GitHub repository
    /// and the directory has no checkout.
    #[arg(long)]
    pub path: Option<std::path::PathBuf>,
    /// Where the PR goes (without --repo): a GitHub repository
    /// (`owner/repo` or URL), or a git remote of the checkout. Default:
    /// the current branch's upstream remote.
    #[arg(long)]
    pub upstream: Option<String>,
    /// Remote the branch is pushed to (without --repo)
    #[arg(long, default_value = "origin")]
    pub fork: String,
    /// PR base branch (default: the upstream's default branch)
    #[arg(long)]
    pub base: Option<String>,
    /// Directory of flake.nix, relative to the repository root
    #[arg(long, default_value = ".")]
    pub flake_dir: String,
    /// Build this installable (e.g. `.#checks.x86_64-linux.default`)
    /// with the updated inputs before proposing; repeatable. A failure
    /// proposes nothing.
    #[arg(long = "build", value_name = "INSTALLABLE")]
    pub build: Vec<String>,
    /// Run `nix flake check` with the updated inputs before proposing
    #[arg(long)]
    pub flake_check: bool,
    /// Add this label to the PR; repeatable
    #[arg(long = "label", value_name = "LABEL")]
    pub labels: Vec<String>,
    /// Show the update and the PR it would propose; push nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Nix builders for --build/--flake-check (passed as --builders)
    #[arg(long)]
    pub builders: Option<String>,
    /// Max local nix build jobs for --build/--flake-check
    #[arg(long)]
    pub max_jobs: Option<usize>,
    /// Give up on a nix command after this many minutes (0 = no limit;
    /// default: `[nix] build_timeout_minutes`, else 360)
    #[arg(long)]
    pub build_timeout: Option<u64>,
}

/// Command dispatch and execution logic.
///
/// ## Command Flow
///
/// Each subcommand follows this pattern:
///
/// | Subcommand         | Config Type      | Execution Path                       |
/// |--------------------|------------------|--------------------------------------|
/// | `Run`              | `RunConfig`      | `commands::run::execute`             |
/// | `Update`           | `UpdateConfig` + `VersionConfig` | `commands::update::execute` (or `update_flake::update_flake_package` if `--flake`) |
/// | `PruneMaintainers` | (direct args)    | `commands::prune_maintainers::execute` |
/// | `Log`              | (direct args)    | `commands::log::execute`             |
/// | `Migrate`          | (direct args)    | `commands::migrate::execute`         |
/// | `Review`           | `ReviewConfig`   | `commands::review::execute`          |
///
/// The `execute()` method acts as a thin dispatcher: it extracts flags from the
/// clap-parsed enum, builds the appropriate config struct (when applicable), and
/// calls the downstream execute function. This keeps `cli.rs` focused on argument
/// parsing while delegating business logic to the `commands` module.
#[derive(Subcommand)]
pub enum Commands {
    /// Run the update process
    Run {
        /// Nix file to evaluate
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// iets eval-jobs `--select` function applied to the file before
        /// traversal, e.g. 'x: x.buildable' for an entry point that returns
        /// `{ buildable = ...; }`. Requires --eval-file.
        #[arg(long, value_name = "EXPR")]
        select: Option<String>,
        /// Nix file that attribute paths are evaluated, located and built
        /// against (e.g. the repository's default.nix). Defaults to --file.
        #[arg(long, value_name = "FILE")]
        eval_file: Option<String>,
        /// Only check and update this attribute path (repeatable), e.g.
        /// `python3Packages.foo` or `'"389-ds-base"'`, instead of the whole
        /// package set. Named packages ignore their check and failure
        /// backoff; a member of an update group brings its group along.
        #[arg(short = 'A', long = "attr", value_name = "ATTR_PATH")]
        attr: Vec<String>,
        /// Attribute paths to limit the run to (same as --attr)
        #[arg(value_name = "ATTR_PATH")]
        attrs: Vec<String>,
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Upstream git remote. Inferred if left unset. E.g. nixpkgs
        #[arg(long)]
        upstream: Option<String>,
        /// Remote repository to push branches. E.g. my-fork
        #[arg(long, default_value = "origin")]
        fork: String,
        /// GitHub login whose open PRs count as ours: before opening a PR,
        /// the repository's open PRs by this author are scanned for one
        /// already updating the package. Defaults to `[github] pr_author`,
        /// then the GitHub App's `<slug>[bot]`, then the token's user.
        #[arg(long, value_name = "LOGIN")]
        pr_author: Option<String>,
        /// Run passthru.tests if available before considering update successful
        #[arg(long)]
        run_passthru_tests: bool,
        /// Check for updates without rewriting, building, committing, or creating PRs
        #[arg(long)]
        dry_run: bool,
        /// Maximum number of concurrent package updates (default: CPU cores / 4).
        /// Branch commit strategy always runs one update at a time.
        #[arg(long)]
        concurrent_updates: Option<usize>,
        /// Skip packages with 'unstable' in their version
        #[arg(long)]
        skip_unstable: bool,
        /// Analyze and report rebuild counts for each update
        #[arg(long)]
        analyze_rebuilds: bool,
        /// Skip updates that would cause more than N rebuilds
        #[arg(long)]
        max_rebuilds: Option<usize>,
        /// Skip CVE vulnerability checking (PR body section and the package scan)
        #[arg(long)]
        skip_cve: bool,
        /// Skip Repology cross-distribution version checking
        #[arg(long)]
        skip_repology: bool,
        /// Skip directory diff comparison in PR body
        #[arg(long)]
        skip_directory_diff: bool,
        /// Skip pushing build outputs to Cachix
        #[arg(long)]
        skip_cachix: bool,
        /// Cachix cache name to push successful builds to. Falls back to the
        /// `CACHIX_CACHE_NAME` environment variable. Requires
        /// `CACHIX_AUTH_TOKEN` to be set.
        #[arg(long, value_name = "NAME")]
        cachix_cache: Option<String>,
        /// Interactive mode: prompt before submitting PRs (worktree mode) or making commits
        /// (branch mode) with summary and commit info. Forces single-threaded execution.
        #[arg(long)]
        interactive: bool,
        /// Preserve failed worktrees and artifacts for later inspection
        #[arg(long)]
        preserve_failures: bool,
        /// Nix builders to use for builds (passed as --builders to nix-build).
        /// E.g., 'external' to offload builds to remote builders.
        #[arg(long)]
        builders: Option<String>,
        /// Maximum number of local nix build jobs (passed as --max-jobs to nix-build).
        /// Set to 0 to force all builds to run on remote builders.
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Give up on a nix command of an update (build, URL prefetch,
        /// evaluation) after this many minutes (0 = no limit; default: `[nix]
        /// build_timeout_minutes`, else 360). A hung command
        /// would otherwise hold its update, and a watch cycle, forever.
        #[arg(long)]
        build_timeout: Option<u64>,
        /// Strategy for committing updates: 'worktrees' (default) uses isolated worktrees
        /// and optionally creates PRs; 'branch' commits each update directly to the current
        /// branch with concurrent builds.
        #[arg(long, default_value = "worktrees")]
        commit_strategy: CommitStrategy,
        /// Run package audits after each successful build and include findings in PR body
        #[arg(long)]
        audit: bool,
        /// Disable security checks during audit (setuid/setgid, credentials, suspicious URLs,
        /// etc.)
        #[arg(long)]
        no_security: bool,
        /// GitHub label added to PRs whose new version fixes known vulnerabilities
        /// (from the CVE scan); empty adds none
        #[arg(long, value_name = "LABEL", default_value = "security")]
        security_label: String,
        /// Retry failed updates that fix a vulnerability at least this severe after a day
        /// instead of the 2/4/6-day failure backoff: critical, high, medium, low, unknown
        /// (any) or off
        #[arg(long, value_name = "SEVERITY", default_value = "high")]
        security_min_severity: SecurityThreshold,
        /// On build/test failure in worktree mode, invoke Claude Code CLI to attempt
        /// an automated fix before giving up. Requires `claude` on PATH.
        #[arg(long)]
        claude_fix: bool,
        /// Maximum number of Claude Code agent turns per fix attempt
        #[arg(long, default_value = "10")]
        claude_fix_max_turns: u32,
        /// Timeout in seconds for each Claude Code fix attempt
        #[arg(long, default_value = "300")]
        claude_fix_timeout: u64,
    },
    /// Update a package in a Nix file
    Update {
        /// Nix file to update
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// Attribute path of the package to update
        attr_path: String,
        /// Version selection strategy: latest, major, minor, or patch
        #[arg(long, default_value_t = SemverStrategy::Latest)]
        semver: SemverStrategy,
        /// Ignore update script and use generic update method
        #[arg(long, default_value = "false")]
        ignore_update_script: bool,
        /// Force update even if package has passthru.ekapkgs-update.skip = true
        #[arg(long)]
        force: bool,
        /// Create a git commit after successful update
        #[arg(long)]
        commit: bool,
        /// Create a pull request after successful update (implies --commit)
        #[arg(long)]
        create_pr: bool,
        /// Upstream git remote. Inferred if left unset. E.g. nixpkgs.
        /// Only used with --create-pr.
        #[arg(long)]
        upstream: Option<String>,
        /// Remote repository to push branches. E.g. my-fork
        /// Only used with --create-pr.
        #[arg(long, default_value = "origin")]
        fork: String,
        /// GitHub login whose open PRs count as ours: before opening a PR,
        /// the repository's open PRs by this author are scanned for one
        /// already updating the package. Defaults to `[github] pr_author`,
        /// then the GitHub App's `<slug>[bot]`, then the token's user.
        #[arg(long, value_name = "LOGIN")]
        pr_author: Option<String>,
        /// Run passthru.tests if available before considering update successful
        #[arg(long)]
        run_passthru_tests: bool,
        /// For mkManyVariants packages: update only this specific variant (e.g., v1_2, v0_20)
        #[arg(long)]
        variant: Option<String>,
        /// For mkManyVariants packages: explicitly update all variants (this is the default)
        #[arg(long)]
        all_variants: bool,
        /// Enable flake mode: update a package exposed by a flake
        #[arg(long)]
        flake: bool,
        /// Flake output prefix (e.g., 'packages.x86_64-linux'). Auto-detected if not specified.
        #[arg(long)]
        flake_output: Option<String>,
        /// Only update source hash, skip dependency hashes (npmDeps, nugetDeps, composerDeps,
        /// etc.)
        #[arg(long)]
        src_only: bool,
        /// Explicit version to update to (overrides --semver). Can be a specific version like
        /// "2.5.1" or a tag name.
        #[arg(long)]
        version: Option<String>,
        /// Custom regex to extract version from tags (e.g., 'jq-(.*)' to extract version from
        /// 'jq-1.6' tags)
        #[arg(long)]
        version_regex: Option<String>,
        /// Format updated files using nixfmt
        #[arg(long)]
        format: bool,
        /// Override the filename to update (useful when meta.position points to the wrong file)
        #[arg(long)]
        override_filename: Option<String>,
        /// Skip directory diff comparison in PR body
        #[arg(long)]
        skip_directory_diff: bool,
        /// Nix builders to use for builds (passed as --builders to nix-build).
        /// E.g., 'external' to offload builds to remote builders.
        #[arg(long)]
        builders: Option<String>,
        /// Maximum number of local nix build jobs (passed as --max-jobs to nix-build).
        /// Set to 0 to force all builds to run on remote builders.
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Give up on a nix command of an update (build, URL prefetch,
        /// evaluation) after this many minutes (0 = no limit; default: `[nix]
        /// build_timeout_minutes`, else 360). A hung command
        /// would otherwise hold its update, and a watch cycle, forever.
        #[arg(long)]
        build_timeout: Option<u64>,
    },
    /// Prune maintainers from all .nix files in a directory
    PruneMaintainers {
        /// Directory to process
        directory: String,
        /// Check mode: fail if any changes would be made
        #[arg(long, default_value = "false")]
        check: bool,
    },
    /// Show update failure logs for a package
    Log {
        /// Drv path (`/nix/store/…` or `hash-name.drv`) or attr path (e.g.,
        /// python.pkgs.setuptools); anything else is looked up as an attr
        /// path first, then as a log key (`<repo>:<attr>@<version>`)
        identifier: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
    },
    /// Show update groups (`passthru.ekapkgs-update.parent`)
    ///
    /// Without a target, one line per group: members, pending members, the
    /// open group PR and the last group failure. With a root or any member,
    /// the group's tree and each member's state.
    Groups {
        /// A group root or member (attr path); omit to list every group
        target: Option<String>,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = commands::groups::GroupsFormat::Text)]
        format: commands::groups::GroupsFormat,
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
    },
    /// Inspect detailed failure information for a package
    Inspect {
        /// Package attribute path to inspect
        identifier: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
    },
    /// Query update failures with filtering
    Query {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Filter by error type
        #[arg(long)]
        error_type: Option<String>,
        /// Filter by phase
        #[arg(long)]
        phase: Option<String>,
        /// Filter by status (success, failed, running, skipped)
        #[arg(long)]
        status: Option<String>,
        /// Filter by package name pattern (SQL LIKE pattern)
        #[arg(long)]
        package: Option<String>,
        /// Filter to entries from the last N days
        #[arg(long)]
        since_days: Option<u32>,
        /// Limit number of results
        #[arg(long)]
        limit: Option<usize>,
        /// Group results by error type
        #[arg(long)]
        group_by_error: bool,
    },
    /// Generate a categorized markdown report of packages that are still
    /// failing (newest failure per package)
    Report {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Filter by package name pattern (SQL LIKE pattern)
        #[arg(long)]
        package: Option<String>,
        /// Filter to failures from the last N days
        #[arg(long)]
        since_days: Option<u32>,
        /// Output file (writes to stdout if not specified)
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
    /// Show status of current/recent update runs
    Status {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
    },
    /// Clear the failure backoff of failed updates so they are attempted again
    ///
    /// For failures that were not the package's fault (e.g. a broken nix
    /// daemon). Resets `next_attempt` and `failure_count`; the next `run` or
    /// `watch` poll retries them. With `--skipped` / `--include-skipped`,
    /// also releases updates that built but were not proposed (held back for
    /// 2 days). Filters combine with AND.
    ResetFailures {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Only these attr paths (repeatable)
        #[arg(long = "attr")]
        attr_paths: Vec<String>,
        /// Only failures from these sessions (repeatable)
        #[arg(long = "session")]
        sessions: Vec<String>,
        /// Only failures at or after this time (30m, 6h, 2d, YYYY-MM-DD, RFC 3339)
        #[arg(long)]
        since: Option<String>,
        /// Only failures at or before this time (same formats as --since)
        #[arg(long)]
        until: Option<String>,
        /// Only failures whose error summary or log contains this text
        /// (case-insensitive); for skipped updates, the reason they were not
        /// proposed
        #[arg(long)]
        error_match: Option<String>,
        /// Release skipped updates (built but not proposed: PR declined in
        /// --interactive, no PR configuration) instead of failed ones
        #[arg(long, conflicts_with = "include_skipped")]
        skipped: bool,
        /// Release skipped updates as well as failed ones
        #[arg(long)]
        include_skipped: bool,
        /// Reset every matching update (failed, or skipped with --skipped /
        /// --include-skipped) when no filter is given
        #[arg(long)]
        all: bool,
        /// List the matching updates without changing anything
        #[arg(long)]
        dry_run: bool,
    },
    /// Categorize recorded failures (patch, missing_dependency, …)
    ///
    /// Classifies `update_logs` rows that have no category or one from an
    /// older classifier (all rows with `--recompute`). With `--llm`, rows the
    /// rules leave as `other` or decide only by the build phase are sent to
    /// the configured LLM (`[llm]`); its answer is kept only when the
    /// category is valid and its evidence is quoted verbatim from the log.
    CategorizeFailures {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Reclassify every row, not only unclassified or outdated ones
        #[arg(long)]
        recompute: bool,
        /// Ask the LLM about rows the rules leave as `other` or phase-only
        #[arg(long)]
        llm: bool,
        /// Print the categories without storing them
        #[arg(long)]
        dry_run: bool,
        /// Print the number of rows per category and source
        #[arg(long)]
        stats: bool,
    },
    /// Delete update history older than a cutoff
    ///
    /// Prunes sessions, phases, failure logs, autofix attempts and watch
    /// cycles, and preserved failures (`failed/<session>/...`, removing their
    /// git worktrees from the source repository). Kept regardless of age:
    /// running sessions, the last attempt of every package, the newest
    /// failure of packages still failing, open autofix items and autofix
    /// items with a successful attempt (RAG examples).
    Gc {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Delete history older than this many days
        #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(u32).range(1..))]
        older_than: u32,
        /// Only history of this repository (a `[[repos]]` name, or `default`
        /// for `run` / single-repo watch). Sessions go once no repo's rows
        /// reference them.
        #[arg(long)]
        repo: Option<String>,
        /// Print what would be deleted without deleting anything
        #[arg(long)]
        dry_run: bool,
        /// Reclaim the freed space afterwards (`VACUUM`, or `PRAGMA
        /// incremental_vacuum` for incremental auto-vacuum databases)
        #[arg(long)]
        vacuum: bool,
    },
    /// Scan tracked packages for known vulnerabilities (OSV.dev) and list
    /// those with high or critical CVEs
    CveScan {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only packages of this watched repository ("default" = the `run`
        /// / single-repo packages)
        #[arg(long)]
        repo: Option<String>,
        /// Rescan packages scanned more than this many hours ago
        #[arg(long, default_value = "24")]
        max_age_hours: u32,
        /// Rescan every selected package, however recently it was scanned
        #[arg(long)]
        force: bool,
        /// Only these attribute paths
        attr_paths: Vec<String>,
    },
    /// List upstream sources watch found unhealthy (moved, not found,
    /// failing) and the packages using them; `--fix` points packages of
    /// moved GitHub repositories at the new location
    Sources {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only packages of this repository (a `[[repos]]` name, or
        /// `default` for `run` / single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Only sources with this health: moved, not_found or error
        #[arg(long)]
        health: Option<String>,
        /// Rewrite the package files of moved GitHub sources (fetcher
        /// owner/repo, `github-repo`, github.com URLs) in the repository's
        /// checkout. Hashes are not refreshed.
        #[arg(long)]
        fix: bool,
        /// With --fix: commit each rewritten package
        /// (`<attr>: update source to <owner>/<repo>`)
        #[arg(long)]
        commit: bool,
        /// Entry point of the `default` repository; its checkout is the git
        /// repository containing it (`[[repos]]` use their `path`)
        #[arg(short, long, default_value = "default.nix")]
        file: String,
    },
    /// Bump flake inputs (`nix flake update`) and propose the new flake.lock
    /// as a PR on the upstream repository, on a stable branch
    /// (`update/flake/<inputs>`) whose open PR is refreshed by later runs.
    /// Meant for a schedule (NixOS: `services.ekapkgs-update.flakeUpdates`).
    /// Nothing is proposed when the inputs are current, the open PR already
    /// proposes the same lock file, or someone added commits to it.
    FlakeUpdate(FlakeUpdateArgs),
    /// Check that updates of each repository can be proposed: credentials
    /// resolve, the push remote is (a fork of) the upstream, a dry-run push
    /// to it is allowed, and the token may open PRs. Nothing is pushed.
    /// Exits non-zero when a check failed.
    Preflight(PreflightArgs),
    /// Retry a failed update from preserved worktree
    Retry {
        /// Package attribute path to retry
        attr_path: String,
        /// Repository of the failure (a `[[repos]]` name, or `default` for
        /// `run` / single-repo watch). Required when the attr failed in
        /// several repos.
        #[arg(long)]
        repo: Option<String>,
        /// Resume from a specific phase. Not implemented yet: retry only
        /// prepares a copy of the preserved worktree, and this flag errors.
        #[arg(long)]
        from_phase: Option<String>,
        /// Apply patch file to the copied worktree
        #[arg(long)]
        apply_patch: Option<std::path::PathBuf>,
        /// Override version to update to. Not implemented yet (errors).
        #[arg(long)]
        version: Option<String>,
    },
    /// Export failure context for LLM analysis
    Export {
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Package attribute path to export
        attr_path: String,
        /// Repository of the failure (a `[[repos]]` name, or `default` for
        /// `run` / single-repo watch). Required when the attr failed in
        /// several repos.
        #[arg(long)]
        repo: Option<String>,
        /// Export format: json or markdown
        #[arg(long, default_value = "json")]
        format: String,
        /// Output file (writes to stdout if not specified)
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
    /// Apply LLM-generated fix to preserved worktree
    Apply {
        /// Package attribute path to apply fix to
        attr_path: String,
        /// Repository of the failure (a `[[repos]]` name, or `default` for
        /// `run` / single-repo watch). Required when the attr failed in
        /// several repos.
        #[arg(long)]
        repo: Option<String>,
        /// Patch file to apply
        #[arg(long)]
        patch: Option<std::path::PathBuf>,
        /// JSON file with structured changes
        #[arg(long)]
        changes_json: Option<std::path::PathBuf>,
        /// Validate changes by building
        #[arg(long)]
        validate: bool,
        /// Resume the update workflow after applying the fix. Not
        /// implemented yet (errors).
        #[arg(long)]
        resume: bool,
        /// Nix builders for --validate (passed as --builders to nix-build)
        #[arg(long)]
        builders: Option<String>,
        /// Max local nix build jobs for --validate (passed as --max-jobs to
        /// nix-build)
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Give up on --validate's nix commands after this many minutes (0 =
        /// no limit; default: `[nix] build_timeout_minutes`, else 360)
        #[arg(long)]
        build_timeout: Option<u64>,
    },
    /// Migrate a package from nixpkgs to ekapkgs paradigms
    Migrate {
        /// Nix file to evaluate (for attr paths)
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// Attribute path or file path to migrate
        target: String,
    },
    /// Manage preserved failure worktrees
    Worktrees {
        #[command(subcommand)]
        command: WorktreesCommand,
    },
    /// Automatically fix failed updates using LLM assistance
    Autofix {
        #[command(subcommand)]
        command: AutofixCommand,
    },
    /// Audit a built Nix package for correctness issues
    Audit {
        /// Target to audit: .drv path, store path, or attr path
        target: String,
        /// Nix file to evaluate (used when target is an attr path)
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// Output format: human, json, or markdown
        #[arg(long, default_value = "human")]
        format: String,
        /// Minimum severity to report: info, warning, or error
        #[arg(long, default_value = "info")]
        min_severity: String,
        /// Skip metadata checks (meta.description, meta.license, etc.)
        #[arg(long)]
        skip_metadata: bool,
        /// Skip binary/ELF checks (RPATH, shared libs)
        #[arg(long)]
        skip_binary_checks: bool,
        /// Disable security checks (setuid/setgid, credentials, suspicious URLs, etc.)
        #[arg(long)]
        no_security: bool,
        /// Nix builders to use for builds (passed as --builders to nix-build)
        #[arg(long)]
        builders: Option<String>,
        /// Maximum number of local nix build jobs (passed as --max-jobs to nix-build)
        #[arg(long)]
        max_jobs: Option<usize>,
    },
    /// Review a pull request: checkout, merge base, build changed packages,
    /// optionally run tests and a best-practices agent, then merge if all pass.
    Review {
        /// PR number to review
        pr_number: u64,
        /// Repository in 'owner/repo' or 'github.com/owner/repo' format.
        /// Assumes github.com when given 'owner/repo'.
        #[arg(long)]
        repo: String,
        /// Nix file to evaluate
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// Also build passthru.tests for each package (if they exist)
        #[arg(long)]
        tests: bool,
        /// Run a best-practices agent review on the changed Nix files
        #[arg(long)]
        best_practices: bool,
        /// Agent CLI command to use for best-practices review (must accept --print,
        /// --max-turns and --allowedTools, like Claude Code). It runs with read-only
        /// tools and without our credentials in its environment
        #[arg(long, default_value = "claude")]
        best_practices_agent: String,
        /// Maximum agent turns for best-practices review
        #[arg(long, default_value = "10")]
        best_practices_max_turns: u32,
        /// Timeout in seconds for the best-practices agent
        #[arg(long, default_value = "300")]
        best_practices_timeout: u64,
        /// Merge method: merge, squash, or rebase
        #[arg(long, default_value = "merge")]
        merge_method: String,
        /// Skip merging the PR even if all checks pass
        #[arg(long)]
        no_merge: bool,
        /// Review (and merge) even when the PR changes files that belong to no
        /// package that is built (CI workflows, the top-level package set, lib)
        #[arg(long)]
        allow_unmapped_files: bool,
        /// Drop into an interactive shell with built packages available on PATH;
        /// exiting it non-zero aborts the review (nothing posted, not merged)
        #[arg(short, long)]
        interactive: bool,
        /// Nix builders to use for builds (passed as --builders to nix-build)
        #[arg(long)]
        builders: Option<String>,
        /// Maximum number of local nix build jobs (passed as --max-jobs to nix-build)
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Give up on a package's (or its passthru.tests') build after this
        /// many minutes and post no review (0 = no limit). Guards against
        /// hung remote builders.
        #[arg(long, default_value = "360")]
        build_timeout: u64,
        /// Also build the direct referrers: every package that lists one of
        /// the PR's packages among its direct build inputs (`inputDrvs`).
        /// A referrer that fails only blocks the review when it builds on the
        /// base branch
        #[arg(long)]
        direct_referrers: bool,
        /// Entry point enumerating every package, evaluated with `iets
        /// eval-jobs` to find direct referrers (default: --file), e.g.
        /// `ci/packages.nix`
        #[arg(long, requires = "direct_referrers")]
        referrers_file: Option<String>,
        /// `iets eval-jobs --select` function for --referrers-file, e.g.
        /// `x: x.buildable`
        #[arg(long, requires = "direct_referrers")]
        referrers_select: Option<String>,
        /// Number of direct referrer builds run at once
        #[arg(long, default_value = "4", requires = "direct_referrers")]
        referrer_jobs: usize,
    },
    /// Lint a Nix package expression for whitespace formatting compliance.
    ///
    /// Checks that header attributes (pname, version, format, extensions,
    /// pyproject, disabled) are grouped at the top without blank lines, that
    /// all other attributes are separated by blank lines, and that meta is
    /// last. Exits 1 on violations or on files that cannot be read or parsed.
    Lint {
        /// Nix file or directory to lint (directories are searched recursively for .nix files)
        path: String,
        /// Fix formatting issues in-place (default: check only)
        #[arg(long)]
        fix: bool,
        /// Descend into hidden directories (names starting with '.')
        #[arg(long)]
        no_ignore: bool,
    },
    /// Watch upstream sources for new releases and update packages reactively.
    ///
    /// Builds a reverse index mapping upstream sources to attr_paths, then
    /// polls RSS/Atom feeds and APIs at a configurable interval.  When a new
    /// release is detected, it runs the same update pipeline as the `run`
    /// command but only for affected packages.
    Watch {
        /// Nix file to evaluate
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// iets eval-jobs `--select` function applied to the file before
        /// traversal, e.g. 'x: x.buildable' for an entry point that returns
        /// `{ buildable = ...; }`. Requires --eval-file.
        #[arg(long, value_name = "EXPR")]
        select: Option<String>,
        /// Nix file that attribute paths are evaluated, located and built
        /// against (e.g. the repository's default.nix). Defaults to --file.
        #[arg(long, value_name = "FILE")]
        eval_file: Option<String>,
        /// Path to SQLite database for tracking updates
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Poll interval in minutes (how often to check feeds). Every poll
        /// requests one feed per source, so keep it in the tens of minutes.
        #[arg(long, default_value = "60")]
        poll_interval: u64,
        /// Index refresh interval in hours (how often to rebuild the full index)
        #[arg(long, default_value = "24")]
        index_refresh_hours: u64,
        /// How often, in minutes, to check whether a repo's upstream branch
        /// moved (e.g. a PR was merged) and re-index it. 0 disables.
        #[arg(long, default_value = "5", value_name = "MINUTES")]
        head_check_interval: u64,
        /// How often, in minutes, to ask GitHub about the PRs still recorded
        /// as open: a PR closed without merging has its proposal withdrawn
        /// (as the webhook does), a merged one triggers the head check.
        /// Catches closures without `--webhook-listen` or after a missed
        /// delivery. 0 disables.
        #[arg(long, default_value = "60", value_name = "MINUTES")]
        pr_check_interval: u64,
        /// Serve the GitHub webhook endpoint (`POST /github/webhook`) on this
        /// address, e.g. 127.0.0.1:3041 behind a TLS-terminating proxy.
        /// Needs `github_app.webhook_secret_file` in the config file.
        #[arg(long, value_name = "ADDR")]
        webhook_listen: Option<std::net::SocketAddr>,
        /// Delete history older than this many days once a day, like `gc
        /// --older-than` (0 = keep everything)
        #[arg(long, default_value = "0", value_name = "DAYS")]
        retention_days: u32,
        /// Upstream git remote. Inferred if left unset.
        #[arg(long)]
        upstream: Option<String>,
        /// Remote repository to push branches
        #[arg(long, default_value = "origin")]
        fork: String,
        /// GitHub login whose open PRs count as ours: before opening a PR,
        /// the repository's open PRs by this author are scanned for one
        /// already updating the package. Defaults to `[github] pr_author`,
        /// then the GitHub App's `<slug>[bot]`, then the token's user.
        #[arg(long, value_name = "LOGIN")]
        pr_author: Option<String>,
        /// Run passthru.tests if available
        #[arg(long)]
        run_passthru_tests: bool,
        /// Check for updates without performing them
        #[arg(long)]
        dry_run: bool,
        /// Maximum number of concurrent package updates.
        /// Branch commit strategy always runs one update at a time.
        #[arg(long)]
        concurrent_updates: Option<usize>,
        /// Strategy for committing updates
        #[arg(long, default_value = "worktrees")]
        commit_strategy: CommitStrategy,
        /// Preserve failed worktrees and artifacts for later inspection
        #[arg(long)]
        preserve_failures: bool,
        /// Nix builders (passed as --builders to nix-build)
        #[arg(long)]
        builders: Option<String>,
        /// Max local nix build jobs (passed as --max-jobs to nix-build)
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Give up on a nix command of an update (build, URL prefetch,
        /// evaluation) after this many minutes (0 = no limit; default: `[nix]
        /// build_timeout_minutes`, else 360). A hung command
        /// would otherwise hold its update, and a watch cycle, forever.
        #[arg(long)]
        build_timeout: Option<u64>,
        /// On build/test failure, invoke Claude Code CLI to attempt a fix
        #[arg(long)]
        claude_fix: bool,
        /// Maximum Claude Code agent turns per fix attempt
        #[arg(long, default_value = "10")]
        claude_fix_max_turns: u32,
        /// Timeout in seconds for each Claude Code fix attempt
        #[arg(long, default_value = "300")]
        claude_fix_timeout: u64,
        /// Skip CVE vulnerability checking (the package scan after poll
        /// cycles and the PR body section)
        #[arg(long)]
        skip_cve: bool,
        /// Skip Repology cross-distribution version checking
        #[arg(long)]
        skip_repology: bool,
        /// Analyze and report rebuild counts for each update
        #[arg(long)]
        analyze_rebuilds: bool,
        /// Skip updates that would cause more than N rebuilds
        #[arg(long)]
        max_rebuilds: Option<usize>,
        /// Skip pushing build outputs to Cachix
        #[arg(long)]
        skip_cachix: bool,
        /// Cachix cache name to push successful builds to. Falls back to the
        /// `CACHIX_CACHE_NAME` environment variable. Requires
        /// `CACHIX_AUTH_TOKEN` to be set.
        #[arg(long, value_name = "NAME")]
        cachix_cache: Option<String>,
        /// Run package audits after each successful build and include findings in PR body
        #[arg(long)]
        audit: bool,
        /// Disable security checks during audit
        #[arg(long)]
        no_security: bool,
        /// GitHub label added to PRs whose new version fixes known vulnerabilities
        /// (from the CVE scan); empty adds none
        #[arg(long, value_name = "LABEL", default_value = "security")]
        security_label: String,
        /// Retry failed updates that fix a vulnerability at least this severe after a day
        /// instead of the 2/4/6-day failure backoff: critical, high, medium, low, unknown
        /// (any) or off
        #[arg(long, value_name = "SEVERITY", default_value = "high")]
        security_min_severity: SecurityThreshold,
    },
}

/// Autofix subcommands
#[derive(Subcommand)]
pub enum AutofixCommand {
    /// Process the autofix queue (run LLM fixes serially)
    Run {
        /// Path to SQLite database
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Nix file to evaluate
        #[arg(short, long, default_value = "default.nix")]
        file: String,
        /// Maximum fix attempts per package before escalation
        #[arg(long, default_value = "3")]
        max_attempts: i64,
        /// Maximum items to process this run
        #[arg(long)]
        limit: Option<usize>,
        /// Show prompts without calling the LLM
        #[arg(long)]
        dry_run: bool,
        /// Only attempt fixes for these error types (comma-separated)
        #[arg(long)]
        error_types: Option<String>,
        /// Nix builders (passed as --builders to nix-build)
        #[arg(long)]
        builders: Option<String>,
        /// Max local nix build jobs (passed as --max-jobs to nix-build)
        #[arg(long)]
        max_jobs: Option<usize>,
        /// Give up on a validation nix-build (or eval) after this many
        /// minutes (0 = no limit; default: `[nix] build_timeout_minutes`,
        /// else 360)
        #[arg(long)]
        build_timeout: Option<u64>,
    },
    /// Show autofix queue status
    Status {
        /// Path to SQLite database
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show autofix attempt history
    History {
        /// Path to SQLite database
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Filter by package name pattern
        #[arg(long)]
        package: Option<String>,
        /// Limit number of results
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Manually enqueue preserved failures for autofix
    Enqueue {
        /// Path to SQLite database
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Only this repository (a `[[repos]]` name, or `default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
        /// Specific package to enqueue
        #[arg(long)]
        package: Option<String>,
        /// Specific session to enqueue from
        #[arg(long)]
        session: Option<String>,
        /// Maximum fix attempts per package
        #[arg(long, default_value = "3")]
        max_attempts: i64,
    },
    /// Export training dataset as JSONL for LLM fine-tuning
    ExportDataset {
        /// Path to SQLite database
        #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
        database: String,
        /// Dataset format: 'sft' (supervised fine-tuning) or 'dpo' (preference optimization)
        #[arg(long, default_value = "sft")]
        format: String,
        /// Quality filter: 'verified_success', 'build_failed', 'parse_error', or 'all'
        #[arg(long, default_value = "verified_success")]
        quality: String,
        /// Filter by error type
        #[arg(long)]
        error_type: Option<String>,
        /// Only include samples from the last N days
        #[arg(long)]
        since_days: Option<u32>,
        /// Minimum number of samples required to export
        #[arg(long)]
        min_samples: Option<usize>,
        /// Output file (writes to stdout if not specified)
        #[arg(short, long)]
        output: Option<std::path::PathBuf>,
    },
}

/// Configure extra `nix-build` arguments (`--builders`, `--max-jobs`).
///
/// CLI flags take precedence over the config file's `[nix]` section.
fn apply_nix_build_args(builders: Option<String>, max_jobs: Option<usize>, config: &ConfigFile) {
    let builders = builders.or_else(|| config.nix.builders.clone());
    let max_jobs = max_jobs.or(config.nix.max_jobs);

    let mut extra_args = Vec::new();
    if let Some(builders) = builders {
        extra_args.push("--builders".to_owned());
        extra_args.push(builders);
    }
    if let Some(max_jobs) = max_jobs {
        extra_args.push("--max-jobs".to_owned());
        extra_args.push(max_jobs.to_string());
    }
    extra_args.extend(log_lines_args(
        config.nix.log_lines,
        std::env::var("NIX_CONFIG").ok().as_deref(),
    ));
    if !extra_args.is_empty() {
        commands::update::set_extra_nix_build_args(extra_args);
    }
}

/// Minutes an update's nix-build may take when not configured (as `review`).
const DEFAULT_BUILD_TIMEOUT_MINUTES: u64 = 360;

/// Set the timeout of nix builds, prefetches and update evaluations: `--build-timeout`, else `[nix]
/// build_timeout_minutes`, else [`DEFAULT_BUILD_TIMEOUT_MINUTES`].
fn apply_build_timeout(flag: Option<u64>, config: &ConfigFile) {
    crate::nix::command::set_nix_timeout(build_timeout(flag, config.nix.build_timeout_minutes));
}

/// `0` minutes means no limit.
fn build_timeout(flag: Option<u64>, configured: Option<u64>) -> Option<std::time::Duration> {
    let minutes = flag.or(configured).unwrap_or(DEFAULT_BUILD_TIMEOUT_MINUTES);
    (minutes > 0).then(|| std::time::Duration::from_secs(minutes * 60))
}

/// Lines of a failed build's log nix prints when not configured: enough for
/// the failure classifier (and the stored logs) to see the error.
const DEFAULT_LOG_LINES: u32 = 150;

/// `--option log-lines <n>`: `[nix] log_lines`, else [`DEFAULT_LOG_LINES`]
/// unless `NIX_CONFIG` already sets it; `0` passes nothing.
fn log_lines_args(configured: Option<u32>, nix_config: Option<&str>) -> Vec<String> {
    let lines = match configured {
        Some(0) => return Vec::new(),
        Some(n) => n,
        None if nix_config.is_some_and(|c| c.contains("log-lines")) => return Vec::new(),
        None => DEFAULT_LOG_LINES,
    };
    vec![
        "--option".to_owned(),
        "log-lines".to_owned(),
        lines.to_string(),
    ]
}

/// Use config-file values as defaults for CLI arguments.
///
/// Rewrites the defaults of every (sub)command argument so the precedence is
/// CLI flag > config file > built-in default:
///
/// - `database`: config `database` replaces the built-in
///   `~/.cache/ekapkgs-update/updates.db`;
/// - `file`: config `file` replaces the built-in `default.nix`;
/// - `select` / `eval_file`: config `select` / `eval_file`;
/// - `pr_author` (`run` / `update` / `watch`): `[github] pr_author`;
/// - `max_attempts` (`autofix run` / `autofix enqueue`): `[autofix] max_attempts`;
/// - `poll_interval` / `index_refresh_hours` (`watch`): `[watch]
///   poll_interval_minutes` / `index_refresh_hours`.
///
/// Without this, settings such as `database` in a NixOS-generated config file
/// were silently ignored.
pub fn apply_config_defaults(cmd: clap::Command, config: &ConfigFile) -> clap::Command {
    let defaults: [(&str, Option<String>); 8] = [
        ("database", config.database.clone()),
        ("pr_author", config.github.pr_author.clone()),
        ("file", config.file.clone()),
        ("select", config.select.clone()),
        ("eval_file", config.eval_file.clone()),
        (
            "max_attempts",
            config.autofix.max_attempts.map(|n| n.to_string()),
        ),
        (
            "poll_interval",
            config.watch.poll_interval_minutes.map(|n| n.to_string()),
        ),
        (
            "index_refresh_hours",
            config.watch.index_refresh_hours.map(|n| n.to_string()),
        ),
    ];
    apply_defaults_recursive(cmd, &defaults)
}

fn apply_defaults_recursive(
    mut cmd: clap::Command,
    defaults: &[(&str, Option<String>)],
) -> clap::Command {
    for (id, value) in defaults {
        let Some(value) = value else {
            continue;
        };
        if cmd.get_arguments().any(|a| a.get_id() == *id) {
            let value = value.clone();
            cmd = cmd.mut_arg(*id, move |arg| arg.default_value(value));
        }
    }

    let names: Vec<String> = cmd
        .get_subcommands()
        .map(|sub| sub.get_name().to_owned())
        .collect();
    for name in names {
        cmd = cmd.mut_subcommand(name, |sub| apply_defaults_recursive(sub, defaults));
    }
    cmd
}

/// Worktrees subcommands
#[derive(Subcommand)]
pub enum WorktreesCommand {
    /// List all preserved failed worktrees
    List {
        /// Only list failures from this repository (`default` for `run` /
        /// single-repo watch)
        #[arg(long)]
        repo: Option<String>,
    },
    /// Show details of a specific preserved worktree
    Show {
        /// Package attribute path
        attr_path: String,
        /// Repository of the failure (a `[[repos]]` name, or `default` for
        /// `run` / single-repo watch). Required when the attr failed in
        /// several repos.
        #[arg(long)]
        repo: Option<String>,
    },
    /// Clean up old preserved worktrees
    Clean {
        /// Remove artifacts older than N days
        #[arg(long, default_value = "7")]
        older_than: u32,
    },
}

impl Commands {
    /// Execute the command.
    ///
    /// This is intentionally a thin dispatcher: each variant forwards to the
    /// appropriate `from_args` constructor (or top-level function) and then
    /// awaits `.execute()`. The argument plumbing for the more complex
    /// `Run` and `Update` arms lives in their respective `*Config::from_args`
    /// constructors.
    pub async fn execute(self, config_file: ConfigFile) -> anyhow::Result<()> {
        match self {
            Commands::Run {
                file,
                select,
                eval_file,
                attr,
                attrs,
                database,
                upstream,
                fork,
                pr_author,
                run_passthru_tests,
                dry_run,
                concurrent_updates,
                skip_unstable,
                analyze_rebuilds,
                max_rebuilds,
                skip_cve,
                skip_repology,
                skip_directory_diff,
                skip_cachix,
                cachix_cache,
                interactive,
                preserve_failures,
                builders,
                max_jobs,
                build_timeout,
                commit_strategy,
                audit,
                no_security,
                security_label,
                security_min_severity,
                claude_fix,
                claude_fix_max_turns,
                claude_fix_timeout,
            } => {
                apply_nix_build_args(builders, max_jobs, &config_file);
                apply_build_timeout(build_timeout, &config_file);
                crate::github::existing_prs::set_pr_author(pr_author);
                let mut run_config = commands::run::RunConfig::from_args(
                    file,
                    select,
                    eval_file,
                    attr.into_iter().chain(attrs).collect(),
                    database,
                    upstream,
                    fork,
                    run_passthru_tests,
                    dry_run,
                    concurrent_updates,
                    skip_unstable,
                    analyze_rebuilds,
                    max_rebuilds,
                    skip_cve,
                    skip_repology,
                    skip_directory_diff,
                    skip_cachix,
                    cachix_cache,
                    interactive,
                    preserve_failures,
                    commit_strategy,
                    audit,
                    no_security,
                    claude_fix,
                    claude_fix_max_turns,
                    claude_fix_timeout,
                );
                run_config.pr_enhancements.security_label =
                    commands::pr_enhancements::security_label(&security_label);
                run_config.pr_enhancements.security_min_severity = security_min_severity.0;
                run_config.execute().await
            },
            Commands::Update {
                file,
                attr_path,
                semver,
                ignore_update_script,
                force,
                commit,
                create_pr,
                upstream,
                fork,
                pr_author,
                run_passthru_tests,
                variant,
                all_variants,
                flake,
                flake_output,
                src_only,
                version,
                version_regex,
                format,
                override_filename,
                skip_directory_diff,
                builders,
                max_jobs,
                build_timeout,
            } => {
                apply_nix_build_args(builders, max_jobs, &config_file);
                apply_build_timeout(build_timeout, &config_file);
                crate::github::existing_prs::set_pr_author(pr_author);
                commands::update::UpdateParams::from_args(
                    file,
                    attr_path,
                    semver,
                    ignore_update_script,
                    force,
                    commit,
                    create_pr,
                    upstream,
                    fork,
                    run_passthru_tests,
                    variant,
                    all_variants,
                    flake,
                    flake_output,
                    src_only,
                    version,
                    version_regex,
                    format,
                    override_filename,
                    skip_directory_diff,
                )
                .execute()
                .await
            },
            Commands::PruneMaintainers { directory, check } => {
                commands::prune_maintainers::prune_maintainers(directory, check).await
            },
            Commands::Log {
                identifier,
                repo,
                database,
            } => commands::log::show_log(database, identifier, repo).await,
            Commands::Groups {
                target,
                repo,
                format,
                database,
            } => commands::groups::groups(database, repo, target, format).await,
            Commands::Inspect {
                identifier,
                repo,
                database,
            } => commands::inspect::inspect(database, identifier, repo).await,
            Commands::Query {
                database,
                repo,
                error_type,
                phase,
                status,
                package,
                since_days,
                limit,
                group_by_error,
            } => {
                commands::query::query(
                    database,
                    repo,
                    error_type,
                    phase,
                    status,
                    package,
                    since_days,
                    limit,
                    group_by_error,
                )
                .await
            },
            Commands::Report {
                database,
                repo,
                package,
                since_days,
                output,
            } => commands::report::report(database, repo, package, since_days, output).await,
            Commands::Status { database } => commands::status::status(database).await,
            Commands::ResetFailures {
                database,
                repo,
                attr_paths,
                sessions,
                since,
                until,
                error_match,
                skipped,
                include_skipped,
                all,
                dry_run,
            } => {
                commands::reset_failures::reset_failures(
                    commands::reset_failures::ResetFailuresOptions {
                        database,
                        repo,
                        attr_paths,
                        sessions,
                        since,
                        until,
                        error_match,
                        skipped,
                        include_skipped,
                        all,
                        dry_run,
                    },
                )
                .await
            },
            Commands::CategorizeFailures {
                database,
                repo,
                recompute,
                llm,
                dry_run,
                stats,
            } => {
                commands::categorize_failures::categorize_failures(
                    commands::categorize_failures::CategorizeOptions {
                        database,
                        repo,
                        recompute,
                        llm: llm.then_some(config_file.llm),
                        dry_run,
                        stats,
                    },
                )
                .await
            },
            Commands::Gc {
                database,
                older_than,
                repo,
                dry_run,
                vacuum,
            } => {
                commands::gc::gc(commands::gc::GcOptions {
                    database,
                    older_than_days: older_than,
                    repo,
                    dry_run,
                    vacuum,
                })
                .await
            },
            Commands::CveScan {
                database,
                repo,
                max_age_hours,
                force,
                attr_paths,
            } => {
                commands::cve_scan::cve_scan(database, repo, attr_paths, max_age_hours, force).await
            },
            Commands::Sources {
                database,
                repo,
                health,
                fix,
                commit,
                file,
            } => {
                commands::sources::sources(commands::sources::SourcesOptions {
                    database,
                    repo,
                    health,
                    fix,
                    commit,
                    file,
                    repos: config_file.repos,
                })
                .await
            },
            Commands::FlakeUpdate(args) => {
                let FlakeUpdateArgs {
                    inputs,
                    repo,
                    path,
                    upstream,
                    fork,
                    base,
                    flake_dir,
                    build,
                    flake_check,
                    labels,
                    dry_run,
                    builders,
                    max_jobs,
                    build_timeout,
                } = args;
                apply_nix_build_args(builders, max_jobs, &config_file);
                apply_build_timeout(build_timeout, &config_file);
                commands::flake_update::flake_update(commands::flake_update::FlakeUpdateOptions {
                    inputs,
                    repo,
                    repos: config_file.repos,
                    path,
                    upstream,
                    fork,
                    base,
                    flake_dir,
                    build,
                    flake_check,
                    labels,
                    dry_run,
                })
                .await
            },
            Commands::Preflight(PreflightArgs {
                database,
                repo,
                file,
                upstream,
                fork,
                token_file,
                format,
                record,
            }) => {
                commands::preflight::preflight(commands::preflight::PreflightOptions {
                    database,
                    repo,
                    file,
                    upstream,
                    fork,
                    repos: config_file.repos,
                    token_file,
                    json: format == "json",
                    record,
                })
                .await
            },
            Commands::Retry {
                attr_path,
                repo,
                from_phase,
                apply_patch,
                version,
            } => commands::retry::retry(attr_path, repo, from_phase, apply_patch, version).await,
            Commands::Export {
                database,
                attr_path,
                repo,
                format,
                output,
            } => {
                let fmt: commands::export::ExportFormat = format.parse()?;
                commands::export::export(database, attr_path, repo, fmt, output).await
            },
            Commands::Apply {
                attr_path,
                repo,
                patch,
                changes_json,
                validate,
                resume,
                builders,
                max_jobs,
                build_timeout,
            } => {
                apply_nix_build_args(builders, max_jobs, &config_file);
                apply_build_timeout(build_timeout, &config_file);
                commands::apply::apply(attr_path, repo, patch, changes_json, validate, resume).await
            },
            Commands::Migrate { file, target } => commands::migrate::migrate(file, target).await,
            Commands::Worktrees { command } => match command {
                WorktreesCommand::List { repo } => commands::worktrees::list_worktrees(repo).await,
                WorktreesCommand::Show { attr_path, repo } => {
                    commands::worktrees::show_worktree(attr_path, repo).await
                },
                WorktreesCommand::Clean { older_than } => {
                    commands::worktrees::clean_worktrees(older_than).await
                },
            },
            Commands::Autofix { command } => match command {
                AutofixCommand::Run {
                    database,
                    file,
                    max_attempts,
                    limit,
                    dry_run,
                    error_types,
                    builders,
                    max_jobs,
                    build_timeout,
                } => {
                    apply_nix_build_args(builders, max_jobs, &config_file);
                    apply_build_timeout(build_timeout, &config_file);

                    let repo_entry_points = config_file
                        .repos
                        .iter()
                        .map(|r| {
                            let entry = r.eval_entrypoint.as_ref().unwrap_or(&r.entrypoint);
                            (r.name.clone(), entry.clone())
                        })
                        .collect();
                    let autofix_config = commands::autofix::config::AutofixConfig {
                        database_path: database,
                        eval_entry_point: file,
                        repo_entry_points,
                        max_attempts,
                        limit,
                        dry_run,
                        error_types: error_types
                            .map(|s| s.split(',').map(|t| t.trim().to_owned()).collect()),
                        llm: config_file.llm,
                    };
                    commands::autofix::run(autofix_config).await
                },
                AutofixCommand::Status { database, repo } => {
                    commands::autofix::status(database, repo).await
                },
                AutofixCommand::History {
                    database,
                    repo,
                    package,
                    limit,
                } => commands::autofix::history(database, repo, package, limit).await,
                AutofixCommand::Enqueue {
                    database,
                    repo,
                    package,
                    session,
                    max_attempts,
                } => {
                    commands::autofix::enqueue(database, repo, package, session, max_attempts).await
                },
                AutofixCommand::ExportDataset {
                    database,
                    format,
                    quality,
                    error_type,
                    since_days,
                    min_samples,
                    output,
                } => {
                    commands::autofix::export_dataset_cmd(
                        database,
                        format,
                        quality,
                        error_type,
                        since_days,
                        min_samples,
                        output,
                    )
                    .await
                },
            },
            Commands::Audit {
                target,
                file,
                format,
                min_severity,
                skip_metadata,
                skip_binary_checks,
                no_security,
                builders,
                max_jobs,
            } => {
                apply_nix_build_args(builders, max_jobs, &config_file);
                commands::audit::execute(
                    target,
                    file,
                    format,
                    min_severity,
                    skip_metadata,
                    skip_binary_checks,
                    no_security,
                )
                .await
            },
            Commands::Review {
                pr_number,
                repo,
                file,
                tests,
                best_practices,
                best_practices_agent,
                best_practices_max_turns,
                best_practices_timeout,
                merge_method,
                no_merge,
                allow_unmapped_files,
                interactive,
                builders,
                max_jobs,
                build_timeout,
                direct_referrers,
                referrers_file,
                referrers_select,
                referrer_jobs,
            } => {
                apply_nix_build_args(builders, max_jobs, &config_file);

                let repo_coords = commands::review::parse_repo_arg(&repo)?;
                commands::review::execute(commands::review::ReviewConfig {
                    repo: repo_coords,
                    pr_number,
                    file,
                    run_tests: tests,
                    best_practices,
                    best_practices_agent,
                    best_practices_max_turns,
                    best_practices_timeout,
                    merge_method,
                    no_merge,
                    allow_unmapped_files,
                    interactive,
                    build_timeout: commands::review::build_timeout_from_minutes(build_timeout),
                    direct_referrers,
                    referrers_file,
                    referrers_select,
                    referrer_jobs,
                })
                .await
            },
            Commands::Lint {
                path,
                fix,
                no_ignore,
            } => commands::lint::lint(path, fix, no_ignore).await,
            Commands::Watch {
                file,
                select,
                eval_file,
                database,
                poll_interval,
                index_refresh_hours,
                head_check_interval,
                pr_check_interval,
                webhook_listen,
                retention_days,
                upstream,
                fork,
                pr_author,
                run_passthru_tests,
                dry_run,
                concurrent_updates,
                commit_strategy,
                preserve_failures,
                builders,
                max_jobs,
                build_timeout,
                claude_fix,
                claude_fix_max_turns,
                claude_fix_timeout,
                skip_cve,
                skip_repology,
                analyze_rebuilds,
                max_rebuilds,
                skip_cachix,
                cachix_cache,
                audit,
                no_security,
                security_label,
                security_min_severity,
            } => {
                apply_nix_build_args(builders, max_jobs, &config_file);
                apply_build_timeout(build_timeout, &config_file);
                crate::github::existing_prs::set_pr_author(pr_author);
                let mut watch_config = commands::watch::WatchConfig::from_args(
                    file,
                    select,
                    eval_file,
                    database,
                    poll_interval,
                    index_refresh_hours,
                    head_check_interval,
                    upstream,
                    fork,
                    run_passthru_tests,
                    dry_run,
                    concurrent_updates,
                    commit_strategy,
                    preserve_failures,
                    claude_fix,
                    claude_fix_max_turns,
                    claude_fix_timeout,
                );
                watch_config.pr_enhancements = commands::pr_enhancements::PrEnhancementsConfig {
                    // Watch has never run the directory diff.
                    directory_diff: false,
                    skip_cve_check: skip_cve,
                    skip_repology,
                    analyze_rebuilds,
                    max_rebuilds,
                    skip_cachix,
                    cachix_cache: crate::cachix::resolve_cache_name(cachix_cache.as_deref()),
                    run_audit: audit,
                    skip_security: no_security,
                    security_label: commands::pr_enhancements::security_label(&security_label),
                    security_min_severity: security_min_severity.0,
                };
                watch_config.pr_check_minutes = pr_check_interval;
                watch_config.repos = config_file.repos;
                watch_config.retention_days = retention_days;
                if let Some(listen) = webhook_listen {
                    let secret = crate::github::auth::webhook_secret(&config_file.github_app)?
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "--webhook-listen needs github_app.webhook_secret_file (or \
                                 EKAPKGS_GITHUB_WEBHOOK_SECRET_FILE)"
                            )
                        })?;
                    watch_config.webhook = Some(commands::watch::WebhookListen { listen, secret });
                }
                watch_config.execute().await
            },
        }
    }
}

/// `ekapkgs-update preflight` arguments (their own struct: the `Commands`
/// parser keeps every variant's fields in one stack frame, which debug test
/// threads cannot afford for one more subcommand).
#[derive(clap::Args, Debug)]
pub struct PreflightArgs {
    /// Path to SQLite database for tracking updates
    #[arg(short, long, default_value = DEFAULT_DATABASE_PATH)]
    pub database: String,
    /// Only this repository (a `[[repos]]` name, or `default` without
    /// `[[repos]]`)
    #[arg(long)]
    pub repo: Option<String>,
    /// Entry point of the `default` repository; its checkout is the git
    /// repository containing it (`[[repos]]` use their `path`)
    #[arg(short, long, default_value = "default.nix")]
    pub file: String,
    /// Upstream git remote of the `default` repository. Inferred if left
    /// unset.
    #[arg(long)]
    pub upstream: Option<String>,
    /// Remote the `default` repository pushes update branches to
    #[arg(long, default_value = "origin")]
    pub fork: String,
    /// Check with the token in this file instead of the configured
    /// credentials (GitHub App or GITHUB_TOKEN), e.g. before installing
    /// it. Never pass a token as an argument.
    #[arg(long, value_name = "PATH")]
    pub token_file: Option<std::path::PathBuf>,
    /// Output format: text, or json (one object per repository)
    #[arg(long, default_value = "text", value_parser = ["text", "json"])]
    pub format: String,
    /// Store the results in the database, where watch (which dispatches
    /// no updates for a failed repo) and the dashboard read them. Watch
    /// re-checks failed repos before every poll cycle on its own.
    #[arg(long, conflicts_with = "token_file")]
    pub record: bool,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, FromArgMatches};

    use super::*;

    #[test]
    fn log_lines_default_unless_configured() {
        let args = |n: &str| vec!["--option".to_owned(), "log-lines".to_owned(), n.to_owned()];
        for (configured, nix_config, expected) in [
            (None, None, args("150")),
            (None, Some("experimental-features = flakes"), args("150")),
            (None, Some("log-lines = 40"), vec![]),
            (Some(300), Some("log-lines = 40"), args("300")),
            (Some(0), None, vec![]),
        ] {
            assert_eq!(
                log_lines_args(configured, nix_config),
                expected,
                "{configured:?} {nix_config:?}"
            );
        }
    }

    #[test]
    fn build_timeout_flag_then_config_then_default() {
        let minutes = |m: u64| Some(std::time::Duration::from_secs(m * 60));
        for (flag, configured, expected) in [
            (None, None, minutes(360)),
            (None, Some(90), minutes(90)),
            (Some(30), Some(90), minutes(30)),
            (Some(0), Some(90), None),
            (None, Some(0), None),
        ] {
            assert_eq!(
                build_timeout(flag, configured),
                expected,
                "{flag:?} {configured:?}"
            );
        }
    }

    /// Parse `argv` with `config`'s defaults. On a thread with an 8 MiB stack
    /// (the main thread's size, where the binary parses): clap's derived
    /// builder and parser for `Commands` take more than the 2 MiB of a test
    /// thread in debug builds, and every new subcommand adds to them.
    fn parse(config: &ConfigFile, argv: &[&str]) -> Args {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(8 << 20)
                .spawn_scoped(scope, || {
                    let cmd = apply_config_defaults(Args::command(), config);
                    let matches = cmd
                        .try_get_matches_from(argv)
                        .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                    Args::from_arg_matches(&matches).unwrap()
                })
                .expect("spawn parser thread")
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e))
        })
    }

    fn config() -> ConfigFile {
        ConfigFile {
            database: Some("/var/lib/ekapkgs-update/updates.db".to_owned()),
            file: Some("/repos/corepkgs/ci/packages.nix".to_owned()),
            select: Some("x: x.buildable".to_owned()),
            eval_file: Some("/repos/corepkgs/default.nix".to_owned()),
            ..ConfigFile::default()
        }
    }

    #[test]
    fn config_file_values_become_defaults() {
        let args = parse(&config(), &["ekapkgs-update", "watch"]);
        let Commands::Watch {
            file,
            select,
            eval_file,
            database,
            ..
        } = args.command
        else {
            panic!("expected watch");
        };
        assert_eq!(database, "/var/lib/ekapkgs-update/updates.db");
        assert_eq!(file, "/repos/corepkgs/ci/packages.nix");
        assert_eq!(select.as_deref(), Some("x: x.buildable"));
        assert_eq!(eval_file.as_deref(), Some("/repos/corepkgs/default.nix"));
    }

    #[test]
    fn cli_flags_override_config_file() {
        let args = parse(
            &config(),
            &[
                "ekapkgs-update",
                "run",
                "--database",
                "/tmp/x.db",
                "-f",
                "other.nix",
            ],
        );
        let Commands::Run { file, database, .. } = args.command else {
            panic!("expected run");
        };
        assert_eq!(database, "/tmp/x.db");
        assert_eq!(file, "other.nix");
    }

    #[test]
    fn preflight_gets_config_database_and_file() {
        let args = parse(
            &config(),
            &["ekapkgs-update", "preflight", "--format", "json"],
        );
        let Commands::Preflight(preflight) = args.command else {
            panic!("expected preflight");
        };
        assert_eq!(preflight.database, "/var/lib/ekapkgs-update/updates.db");
        assert_eq!(preflight.format, "json");
        assert!(!preflight.record);
    }

    #[test]
    fn nested_subcommands_get_config_database() {
        let args = parse(&config(), &["ekapkgs-update", "autofix", "status"]);
        let Commands::Autofix {
            command: AutofixCommand::Status { database, .. },
        } = args.command
        else {
            panic!("expected autofix status");
        };
        assert_eq!(database, "/var/lib/ekapkgs-update/updates.db");
    }

    #[test]
    fn autofix_and_watch_settings_become_defaults() {
        let mut config = config();
        config.autofix.max_attempts = Some(7);
        config.watch.poll_interval_minutes = Some(90);
        config.watch.index_refresh_hours = Some(12);

        let args = parse(&config, &["ekapkgs-update", "watch"]);
        let Commands::Watch {
            poll_interval,
            index_refresh_hours,
            ..
        } = args.command
        else {
            panic!("expected watch");
        };
        assert_eq!((poll_interval, index_refresh_hours), (90, 12));

        let args = parse(
            &config,
            &["ekapkgs-update", "watch", "--poll-interval", "30"],
        );
        let Commands::Watch { poll_interval, .. } = args.command else {
            panic!("expected watch");
        };
        assert_eq!(poll_interval, 30);

        for (argv, expected) in [
            (&["ekapkgs-update", "autofix", "run"][..], 7),
            (&["ekapkgs-update", "autofix", "enqueue"][..], 7),
            (
                &["ekapkgs-update", "autofix", "run", "--max-attempts", "2"][..],
                2,
            ),
        ] {
            let args = parse(&config, argv);
            let Commands::Autofix {
                command:
                    AutofixCommand::Run { max_attempts, .. }
                    | AutofixCommand::Enqueue { max_attempts, .. },
            } = args.command
            else {
                panic!("expected autofix");
            };
            assert_eq!(max_attempts, expected, "{argv:?}");
        }

        let args = parse(&ConfigFile::default(), &["ekapkgs-update", "watch"]);
        let Commands::Watch {
            poll_interval,
            index_refresh_hours,
            ..
        } = args.command
        else {
            panic!("expected watch");
        };
        assert_eq!((poll_interval, index_refresh_hours), (60, 24));
    }

    #[test]
    fn builtin_defaults_without_config() {
        let args = parse(&ConfigFile::default(), &["ekapkgs-update", "watch"]);
        let Commands::Watch {
            file,
            select,
            database,
            ..
        } = args.command
        else {
            panic!("expected watch");
        };
        assert_eq!(database, DEFAULT_DATABASE_PATH);
        assert_eq!(file, "default.nix");
        assert_eq!(select, None);
    }
}
