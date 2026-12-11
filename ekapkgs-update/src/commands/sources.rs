//! `sources`: list upstream sources watch found unhealthy (moved, not found,
//! failing), and with `--fix` point packages of moved GitHub repositories at
//! their new location.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;

use crate::commands::run::preservation::{repo_from_label, repo_label};
use crate::config::RepoConfig;
use crate::database::{Database, ProblemSource, SourceHealth, SourcePackage};
use crate::rewrite::{GithubRepo, relocate_github_repo};

/// Options of the `sources` command.
pub struct SourcesOptions {
    pub database: String,
    /// `--repo` label (`default` = the `''` repo).
    pub repo: Option<String>,
    /// `moved`, `not_found` or `error`.
    pub health: Option<String>,
    pub fix: bool,
    pub commit: bool,
    /// `--file`: entry point of the `''` repo (its checkout is the git
    /// repository containing it).
    pub file: String,
    /// `[[repos]]` of the config file.
    pub repos: Vec<RepoConfig>,
}

/// Parse a `--health` value.
fn parse_health(value: &str) -> Result<SourceHealth> {
    match value {
        "moved" => Ok(SourceHealth::Moved),
        "not_found" | "not-found" => Ok(SourceHealth::NotFound),
        "error" => Ok(SourceHealth::Error),
        other => anyhow::bail!("unknown health '{other}' (expected moved, not_found or error)"),
    }
}

pub async fn sources(options: SourcesOptions) -> Result<()> {
    let health = options.health.as_deref().map(parse_health).transpose()?;
    if options.fix && health.is_some_and(|h| h != SourceHealth::Moved) {
        anyhow::bail!("--fix only applies to moved sources");
    }
    if options.commit && !options.fix {
        anyhow::bail!("--commit requires --fix");
    }
    let expanded = shellexpand::tilde(&options.database).to_string();
    let db = Database::new(&expanded).await?;
    let repo = options.repo.as_deref().map(repo_from_label);
    let health = if options.fix {
        Some(SourceHealth::Moved)
    } else {
        health
    };
    let sources = db.problem_sources(repo, health).await?;

    if sources.is_empty() {
        println!("No problem sources.");
        return Ok(());
    }
    if options.fix {
        fix_moved(&sources, &options).await
    } else {
        print_sources(&sources);
        Ok(())
    }
}

fn print_sources(sources: &[ProblemSource]) {
    println!("Problem sources ({}):", sources.len());
    for s in sources {
        let instance = if s.instance.is_empty() {
            String::new()
        } else {
            format!(" ({})", s.instance)
        };
        let moved = s
            .moved_to
            .as_deref()
            .map(|m| format!(" → {m}"))
            .unwrap_or_default();
        println!(
            "\n{} {}{instance}: {}{moved}",
            s.upstream_type,
            s.upstream_key,
            s.health.as_str()
        );
        if s.consecutive_failures > 0 {
            println!("  consecutive failures: {}", s.consecutive_failures);
        }
        if let Some(polled) = s.last_polled_at {
            println!("  last polled: {}", polled.format("%Y-%m-%d %H:%M UTC"));
        }
        if let Some(error) = &s.last_error {
            println!("  last error: {}", crate::text::head(error.trim(), 300));
        }
        for p in &s.packages {
            let file = p.file().unwrap_or("(file unknown until the next index)");
            println!("  - {}:{}  {file}", repo_label(&p.repo_name), p.attr_path);
        }
    }
    let moved = sources
        .iter()
        .filter(|s| s.health == SourceHealth::Moved && s.upstream_type == "github")
        .count();
    if moved > 0 {
        println!("\n{moved} moved GitHub source(s): run with --fix to rewrite their packages.");
    }
}

/// A watched repository's checkout and evaluation entry point.
struct Checkout {
    dir: PathBuf,
    entry: PathBuf,
}

/// Where the packages of `repo_name` live.
async fn checkout_for(repo_name: &str, options: &SourcesOptions) -> Result<Checkout> {
    if repo_name.is_empty() {
        let file = PathBuf::from(shellexpand::tilde(&options.file).as_ref());
        let file =
            std::path::absolute(&file).with_context(|| format!("resolve {}", file.display()))?;
        let parent = file.parent().unwrap_or(Path::new("/"));
        let dir = git_toplevel(parent).await?;
        return Ok(Checkout { dir, entry: file });
    }
    let config = options
        .repos
        .iter()
        .find(|r| r.name == repo_name)
        .with_context(|| format!("repository '{repo_name}' is not in the config's [[repos]]"))?;
    let path = config
        .path
        .as_deref()
        .with_context(|| format!("repos.{repo_name}: 'path' is not set"))?;
    let dir = PathBuf::from(shellexpand::tilde(path).as_ref());
    let entry = dir.join(
        config
            .eval_entrypoint
            .as_ref()
            .unwrap_or(&config.entrypoint),
    );
    Ok(Checkout { dir, entry })
}

async fn git_toplevel(dir: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .await
        .context("run git rev-parse")?;
    if !output.status.success() {
        anyhow::bail!(
            "{} is not in a git repository: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

/// The package file of `package` inside `checkout`: the indexed position
/// when it lies in the checkout, else `meta.position` evaluated now.
async fn package_file(package: &SourcePackage, checkout: &Checkout) -> Result<PathBuf> {
    let dir = std::fs::canonicalize(&checkout.dir)
        .with_context(|| format!("checkout {} not found", checkout.dir.display()))?;
    if let Some(file) = package.file() {
        if let Ok(file) = std::fs::canonicalize(file) {
            if file.starts_with(&dir) {
                return Ok(file);
            }
        }
    }
    let entry = checkout.entry.to_string_lossy();
    let expr = format!(
        "let pkgs = import {} {{ }}; in pkgs.{}.meta.position",
        crate::nix::normalize_entry_point(&entry),
        package.attr_path
    );
    let position = crate::nix::eval_nix_expr(&expr)
        .await
        .with_context(|| format!("evaluate meta.position of {}", package.attr_path))?;
    let file = position
        .rsplit_once(':')
        .map_or(position.as_str(), |(f, _)| f);
    let file = std::fs::canonicalize(file).with_context(|| format!("package file {file}"))?;
    if !file.starts_with(&dir) {
        anyhow::bail!(
            "{} is defined outside the checkout ({})",
            package.attr_path,
            file.display()
        );
    }
    Ok(file)
}

/// Outcome of fixing one package file.
enum FixOutcome {
    Rewritten { changes: String, committed: bool },
    Refused(String),
}

async fn fix_moved(sources: &[ProblemSource], options: &SourcesOptions) -> Result<()> {
    let mut checkouts: BTreeMap<String, Option<Checkout>> = BTreeMap::new();
    let (mut rewritten, mut refused) = (0usize, 0usize);

    for source in sources {
        let target = source.moved_to.as_deref();
        let parsed = (
            GithubRepo::parse(&source.upstream_key),
            target.and_then(GithubRepo::parse),
        );
        let (Some(old), Some(new)) = parsed else {
            println!(
                "{} {}: skipped (not a GitHub repository with a known new location)",
                source.upstream_type, source.upstream_key
            );
            continue;
        };
        if source.upstream_type != "github" {
            println!(
                "{} {}: skipped (only GitHub sources can be fixed)",
                source.upstream_type, source.upstream_key
            );
            continue;
        }
        println!("{old} → {new}");
        if source.packages.is_empty() {
            println!("  no indexed packages");
        }

        // Several attributes (aliases, variants) may share one file.
        let mut done: Vec<PathBuf> = Vec::new();
        for package in &source.packages {
            let label = format!("{}:{}", repo_label(&package.repo_name), package.attr_path);
            if !checkouts.contains_key(&package.repo_name) {
                let checkout = match checkout_for(&package.repo_name, options).await {
                    Ok(c) => Some(c),
                    Err(e) => {
                        println!("  {label}: skipped: {e:#}");
                        None
                    },
                };
                checkouts.insert(package.repo_name.clone(), checkout);
            }
            let Some(checkout) = checkouts[&package.repo_name].as_ref() else {
                refused += 1;
                continue;
            };
            let file = match package_file(package, checkout).await {
                Ok(f) => f,
                Err(e) => {
                    println!("  {label}: refused: {e:#}");
                    refused += 1;
                    continue;
                },
            };
            if done.contains(&file) {
                println!("  {label}: {} (already rewritten)", file.display());
                continue;
            }
            match fix_file(
                &file,
                checkout,
                &package.attr_path,
                old,
                new,
                options.commit,
            )
            .await
            {
                Ok(FixOutcome::Rewritten { changes, committed }) => {
                    let note = if committed { ", committed" } else { "" };
                    println!("  {label}: {} ({changes}{note})", file.display());
                    rewritten += 1;
                    done.push(file);
                },
                Ok(FixOutcome::Refused(reason)) => {
                    println!("  {label}: refused: {} ({reason})", file.display());
                    refused += 1;
                },
                Err(e) => {
                    println!("  {label}: failed: {e:#}");
                    refused += 1;
                },
            }
        }
    }

    println!("\nRewrote {rewritten} package file(s), {refused} refused or skipped.");
    if rewritten > 0 {
        if !options.commit {
            println!("Changes are left uncommitted in the working tree (use --commit to commit).");
        }
        println!(
            "Hashes were not refreshed: GitHub usually serves the same archive under the new \
             name, but build the packages to check. Watch marks the sources ok once the \
             re-indexed packages poll the new location."
        );
    }
    Ok(())
}

async fn fix_file(
    file: &Path,
    checkout: &Checkout,
    attr_path: &str,
    old: GithubRepo<'_>,
    new: GithubRepo<'_>,
    commit: bool,
) -> Result<FixOutcome> {
    if commit && is_dirty(&checkout.dir, file).await? {
        return Ok(FixOutcome::Refused(
            "the file has uncommitted changes; not committing over them".to_owned(),
        ));
    }
    let content = tokio::fs::read_to_string(file)
        .await
        .with_context(|| format!("read {}", file.display()))?;
    let relocation = match relocate_github_repo(&content, old, new) {
        Ok(r) => r,
        Err(e) => return Ok(FixOutcome::Refused(e.to_string())),
    };
    tokio::fs::write(file, &relocation.content)
        .await
        .with_context(|| format!("write {}", file.display()))?;
    let changes = relocation
        .changes
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    if commit {
        let message = format!("{attr_path}: update source to {new}");
        git(&checkout.dir, &["add", "--"], file).await?;
        git(&checkout.dir, &["commit", "-q", "-m", &message, "--"], file).await?;
    }
    Ok(FixOutcome::Rewritten {
        changes,
        committed: commit,
    })
}

async fn is_dirty(dir: &Path, file: &Path) -> Result<bool> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--"])
        .arg(file)
        .output()
        .await
        .context("run git status")?;
    if !output.status.success() {
        anyhow::bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(!output.stdout.is_empty())
}

async fn git(dir: &Path, args: &[&str], file: &Path) -> Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .arg(file)
        .output()
        .await
        .with_context(|| format!("run git {}", args[0]))?;
    if !output.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_health() {
        let cases = [
            ("moved", Some(SourceHealth::Moved)),
            ("not_found", Some(SourceHealth::NotFound)),
            ("not-found", Some(SourceHealth::NotFound)),
            ("error", Some(SourceHealth::Error)),
            ("ok", None),
        ];
        for (value, expected) in cases {
            assert_eq!(parse_health(value).ok(), expected, "{value}");
        }
    }
}
