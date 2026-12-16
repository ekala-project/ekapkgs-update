//! Apply command for LLM-generated fixes

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use tokio::fs;
use tokio::process::Command;
use tracing::{info, warn};

use crate::commands::run::preservation::{find_preserved, list_preserved_failures};
use crate::commands::update::get_extra_nix_build_args;
use crate::nix::command::{is_timeout, nix_output};

/// Apply LLM-generated fix to preserved worktree
pub async fn apply(
    attr_path: String,
    repo: Option<String>,
    patch: Option<PathBuf>,
    changes_json: Option<PathBuf>,
    validate: bool,
    resume: bool,
) -> anyhow::Result<()> {
    if resume {
        bail!(
            "--resume is not implemented yet; apply the fix without it, commit, then run \
             `ekapkgs-update retry {attr_path}`"
        );
    }

    info!("Applying fix for: {}", attr_path);

    // Find the most recent preserved failure
    let artifacts_list = list_preserved_failures().await?;
    let artifact = find_preserved(&artifacts_list, &attr_path, repo.as_deref())?;

    info!(
        "Found preserved failure from session {} (phase: {})",
        artifact.session_id,
        artifact.failed_phase.as_str()
    );

    // Verify worktree exists
    if !artifact.worktree_path.exists() {
        bail!(
            "Preserved worktree no longer exists at: {}",
            artifact.worktree_path.display()
        );
    }

    // Relative --patch/--changes-json paths are the user's, relative to
    // where they ran the command: resolve them before changing directory.
    let patch = patch.as_deref().map(absolute_input).transpose()?;
    let changes_json = changes_json.as_deref().map(absolute_input).transpose()?;

    // Change to the worktree directory
    std::env::set_current_dir(&artifact.worktree_path)?;

    info!("Working in: {}", artifact.worktree_path.display());

    // Apply patch if provided
    if let Some(patch_path) = patch {
        info!("Applying patch: {}", patch_path.display());
        apply_patch_file(&patch_path).await?;
        println!("✓ Patch applied successfully");
    }

    // Apply JSON-based changes if provided
    if let Some(json_path) = changes_json {
        info!("Applying changes from JSON: {}", json_path.display());
        apply_json_changes(&json_path).await?;
        println!("✓ Changes applied successfully");
    }

    // Show what changed
    info!("Checking git status...");
    let status_output = Command::new("git")
        .args(["status", "--short"])
        .output()
        .await?;

    if status_output.status.success() {
        let status_str = String::from_utf8_lossy(&status_output.stdout);
        if !status_str.trim().is_empty() {
            println!("\nModified files:");
            println!("{}", status_str);
        } else {
            println!("\nNo files were modified.");
        }
    }

    // Validate if requested
    if validate {
        println!("\nValidating changes...");

        info!("Running nix-instantiate to check syntax...");
        let instantiate_result = nix_output(
            Command::new("nix-instantiate").args(["--eval", "--strict", "-A", &attr_path]),
            "nix-instantiate",
        )
        .await;

        match instantiate_result {
            Ok(output) if output.status.success() => {
                println!("✓ Nix evaluation succeeded");
            },
            Ok(output) => {
                warn!("Nix evaluation failed");
                let stderr = String::from_utf8_lossy(&output.stderr);
                println!("✗ Validation failed:\n{}", stderr);
                bail!("Validation failed - see errors above");
            },
            Err(e) if is_timeout(&e) => bail!("Validation failed: {e:#}"),
            Err(e) => {
                warn!("Failed to run nix-instantiate: {}", e);
                println!("⚠ Could not validate (nix-instantiate not available)");
            },
        }

        // Try to build
        info!("Attempting to build package...");
        println!("\nAttempting to build {}...", attr_path);
        // The extra nix-build args (`--builders`, `--max-jobs`, `--option
        // log-lines`) and the nix timeout apply as in the update workflow.
        let build_result = nix_output(
            Command::new("nix-build")
                .args(["-A", &attr_path])
                .args(get_extra_nix_build_args()),
            "nix-build",
        )
        .await;

        match build_result {
            Ok(output) if output.status.success() => {
                println!("✓ Build succeeded");
            },
            Ok(output) => {
                warn!("Build failed");
                let stderr = String::from_utf8_lossy(&output.stderr);
                println!("✗ Build failed:\n{}", stderr);
                bail!("Build validation failed");
            },
            Err(e) if is_timeout(&e) => bail!("Build validation failed: {e:#}"),
            Err(e) => {
                warn!("Failed to run nix-build: {}", e);
                println!("⚠ Could not build (nix-build not available)");
            },
        }
    }

    println!("\n{}", "=".repeat(80));
    println!("Fix Applied Successfully");
    println!("{}", "=".repeat(80));
    println!();
    println!("Working directory: {}", artifact.worktree_path.display());
    println!("Package:           {}", attr_path);
    println!();
    println!("Next steps:");
    println!("  1. Review changes: git diff");
    println!("  2. Test manually:  nix-build -A {}", attr_path);
    println!("  3. Commit:         git add . && git commit");
    println!("  4. Continue:       ekapkgs-update retry {}", attr_path);
    println!();

    Ok(())
}

/// Apply a patch file using git apply
async fn apply_patch_file(patch_path: &Path) -> anyhow::Result<()> {
    let output = Command::new("git")
        .args(["apply", "--verbose", "--check"])
        .arg(patch_path)
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Patch dry-run failed: {}", stderr);
    }

    // Actually apply the patch
    let output = Command::new("git")
        .args(["apply", "--verbose"])
        .arg(patch_path)
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("Failed to apply patch: {}", stderr);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.is_empty() {
        info!("Patch output: {}", stdout);
    }

    Ok(())
}

/// Apply structured JSON operations to files.
///
/// This is the shared implementation used by both the `apply` CLI command and
/// the autofix pipeline. The `changes` value must follow this format:
///
/// ```json
/// {
///   "files": [
///     {
///       "path": "path/to/file.nix",
///       "operations": [
///         {"type": "replace", "old": "...", "new": "..."},
///         {"type": "insert_after", "marker": "...", "content": "..."}
///       ]
///     }
///   ]
/// }
/// ```
///
/// File paths in the JSON are resolved relative to `base_dir` and must stay
/// inside it (the changes may come from an LLM that read untrusted build
/// logs). Every file is checked and edited in memory first; nothing is
/// written unless all operations apply.
pub async fn apply_json_operations(
    changes: &serde_json::Value,
    base_dir: &Path,
) -> anyhow::Result<()> {
    let files = changes["files"]
        .as_array()
        .context("JSON must have 'files' array")?;

    let mut edited: Vec<(PathBuf, String)> = Vec::new();
    for file_change in files {
        let file_path_str = file_change["path"]
            .as_str()
            .context("Each file must have 'path'")?;
        let operations = file_change["operations"]
            .as_array()
            .context("Each file must have 'operations' array")?;

        let file_path = resolve_in_base(base_dir, file_path_str)?;
        info!("Applying changes to: {}", file_path.display());

        // A file edited by an earlier entry continues from its edited content.
        let mut content = match edited.iter().position(|(path, _)| *path == file_path) {
            Some(i) => edited.remove(i).1,
            None => fs::read_to_string(&file_path)
                .await
                .with_context(|| format!("read {}", file_path.display()))?,
        };

        for operation in operations {
            let op_type = operation["type"]
                .as_str()
                .context("Each operation must have 'type'")?;

            match op_type {
                "replace" => {
                    let old = operation["old"]
                        .as_str()
                        .context("'replace' operation needs 'old'")?;
                    let new = operation["new"]
                        .as_str()
                        .context("'replace' operation needs 'new'")?;

                    if !content.contains(old) {
                        warn!(
                            "Could not find text to replace in {}: {}",
                            file_path.display(),
                            old
                        );
                        bail!("Replace operation failed - text not found");
                    }

                    content = content.replace(old, new);
                },
                "insert_after" => {
                    let marker = operation["marker"]
                        .as_str()
                        .context("'insert_after' operation needs 'marker'")?;
                    let insert_content = operation["content"]
                        .as_str()
                        .context("'insert_after' operation needs 'content'")?;

                    if let Some(pos) = content.find(marker) {
                        let insert_pos = pos + marker.len();
                        content.insert_str(insert_pos, insert_content);
                    } else {
                        warn!(
                            "Could not find marker in {}: {}",
                            file_path.display(),
                            marker
                        );
                        bail!("Insert operation failed - marker not found");
                    }
                },
                _ => {
                    warn!("Unknown operation type: {}", op_type);
                    bail!("Unsupported operation type: {}", op_type);
                },
            }
        }

        edited.push((file_path, content));
    }

    for (file_path, content) in edited {
        fs::write(&file_path, content)
            .await
            .with_context(|| format!("write {}", file_path.display()))?;
        info!("Applied changes to: {}", file_path.display());
    }

    Ok(())
}

/// `relative` resolved under `base_dir`, refusing anything that leaves it:
/// absolute paths, `..` components, and (after resolving symlinks) existing
/// files that lie outside `base_dir`.
fn resolve_in_base(base_dir: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    use std::path::Component;
    let rel = Path::new(relative);
    if relative.is_empty()
        || !rel
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        bail!("refusing to edit '{relative}': paths must be relative and stay inside the worktree");
    }
    let path = base_dir.join(rel);
    let base = std::fs::canonicalize(base_dir)
        .with_context(|| format!("resolve {}", base_dir.display()))?;
    if let Ok(canonical) = std::fs::canonicalize(&path) {
        if !canonical.starts_with(&base) {
            bail!(
                "refusing to edit '{relative}': it resolves to {} outside the worktree",
                canonical.display()
            );
        }
    }
    Ok(path)
}

/// Apply changes from a JSON file (wrapper around [`apply_json_operations`]).
async fn apply_json_changes(json_path: &Path) -> anyhow::Result<()> {
    let content = fs::read_to_string(json_path).await?;
    let changes: serde_json::Value =
        serde_json::from_str(&content).context("Failed to parse changes JSON")?;

    let base_dir = std::env::current_dir().context("Failed to get current directory")?;
    apply_json_operations(&changes, &base_dir).await
}

/// `path` made absolute against the current directory.
fn absolute_input(path: &Path) -> anyhow::Result<PathBuf> {
    std::path::absolute(path).with_context(|| format!("resolve {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_in_base_refuses_paths_outside_the_base() {
        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(base.path().join("a.nix"), "").unwrap();
        std::fs::write(outside.path().join("secret"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("secret"), base.path().join("link"))
            .unwrap();

        assert!(resolve_in_base(base.path(), "a.nix").is_ok());
        assert!(resolve_in_base(base.path(), "./pkgs/new.nix").is_ok());
        for bad in [
            "",
            "../a.nix",
            "pkgs/../../a.nix",
            "/etc/passwd",
            &outside.path().join("secret").to_string_lossy(),
        ] {
            assert!(resolve_in_base(base.path(), bad).is_err(), "{bad}");
        }
        #[cfg(unix)]
        assert!(resolve_in_base(base.path(), "link").is_err());
    }

    #[tokio::test]
    async fn apply_json_operations_writes_nothing_when_one_file_fails() {
        let base = tempfile::tempdir().unwrap();
        std::fs::write(base.path().join("a.nix"), "version = \"1\";").unwrap();
        std::fs::write(base.path().join("b.nix"), "x").unwrap();
        let changes = serde_json::json!({ "files": [
            { "path": "a.nix", "operations": [{"type": "replace", "old": "1", "new": "2"}] },
            { "path": "b.nix", "operations": [{"type": "replace", "old": "missing", "new": "y"}] },
        ]});
        assert!(apply_json_operations(&changes, base.path()).await.is_err());
        assert_eq!(
            std::fs::read_to_string(base.path().join("a.nix")).unwrap(),
            "version = \"1\";"
        );
    }
}
