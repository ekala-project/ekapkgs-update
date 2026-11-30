use std::process::Stdio;

use tokio::process::Command;
use tracing::{debug, info};

use super::{ComponentUpdate, create_git_commit};
use crate::commands::pr_enhancements::PrEnhancementsConfig;
use crate::git::get_pr_config_from_git;
use crate::github;
use crate::package::PackageMetadata;

/// Parameters for post-update commit/PR operations
pub struct PostUpdateParams<'a> {
    pub attr_path: &'a str,
    pub metadata: &'a PackageMetadata,
    pub new_version: &'a str,
    pub commit: bool,
    pub create_pr: bool,
    pub upstream: Option<String>,
    pub fork: &'a str,
    pub tests_passed: bool,
    pub eval_entry_point: Option<&'a str>,
    pub pr_enhancements: &'a PrEnhancementsConfig,
    /// Components bumped along with the package
    pub components: &'a [ComponentUpdate],
}

impl<'a> PostUpdateParams<'a> {
    /// Execute post-update commit/PR operations
    pub async fn execute(self) -> anyhow::Result<()> {
        let PostUpdateParams {
            attr_path,
            metadata,
            new_version,
            commit,
            create_pr,
            upstream,
            fork,
            tests_passed,
            eval_entry_point,
            pr_enhancements,
            components,
        } = self;

        if create_pr {
            create_pr_for_update(
                attr_path,
                metadata,
                new_version,
                upstream,
                fork,
                tests_passed,
                eval_entry_point,
                pr_enhancements,
                components,
            )
            .await?;
        } else if commit {
            // Just create a commit without PR
            create_git_commit(
                attr_path,
                &metadata.version,
                new_version,
                tests_passed,
                components,
            )
            .await?;
        }

        Ok(())
    }
}

/// Create a pull request for the package update
pub async fn create_pr_for_update(
    attr_path: &str,
    metadata: &PackageMetadata,
    new_version: &str,
    upstream: Option<String>,
    fork: &str,
    tests_passed: bool,
    eval_entry_point: Option<&str>,
    pr_enhancements: &PrEnhancementsConfig,
    components: &[ComponentUpdate],
) -> anyhow::Result<()> {
    // Get PR configuration - use CLI override or auto-detect from git
    let pr_config = if let Some(remote_name) = upstream {
        crate::git::get_pr_config_from_remote(&remote_name).await?
    } else {
        get_pr_config_from_git().await?
    };

    let github_token = crate::github::auth::token_for(&pr_config.owner, &pr_config.repo).await?;
    let git_env = crate::git::github_git_env(None, fork).await?;

    // Our open PR proposing this version (or a newer one) from any branch
    // already covers the update; the changes stay in the working tree.
    let existing = crate::github::existing_prs::scan(
        &pr_config.owner,
        &pr_config.repo,
        attr_path,
        new_version,
        &github_token,
    )
    .await;
    if let crate::github::existing_prs::ExistingPrs::Covered(pr) = &existing {
        info!(
            "Open PR #{} ({}) already covers {} {}; not creating another",
            pr.number, pr.title, attr_path, new_version
        );
        println!("Pull request already open: {}", pr.html_url);
        return Ok(());
    }

    // The newest of our older PRs takes the new version when its branch can
    // be replaced; the rest are superseded.
    let push_repo = crate::git::remote_github_repo(std::path::Path::new("."), fork)
        .await
        .map_err(|e| debug!("could not determine the repository of remote '{fork}': {e:#}"))
        .ok();
    let reuse = crate::github::existing_prs::reusable_pr(
        &pr_config.owner,
        &pr_config.repo,
        attr_path,
        &existing,
        push_repo.as_ref(),
        &github_token,
    )
    .await;
    let superseded = crate::github::existing_prs::still_superseded(&existing, reuse.as_ref());

    info!("Creating pull request for {}", attr_path);

    // Perform directory diff if requested and eval_entry_point is available
    let diff_markdown = pr_enhancements
        .perform_inplace_directory_diff(eval_entry_point, attr_path)
        .await
        .ok()
        .flatten();

    // Create branch name
    let sanitized_attr = attr_path.replace(['.', '/'], "-");
    let branch_name = format!("update/{sanitized_attr}/{new_version}");

    // Create new branch
    debug!("Creating branch '{}'", branch_name);
    let output = Command::new("git")
        .args(["checkout", "-b", &branch_name])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to create branch '{branch_name}': {stderr}");
    }

    // Stage all changes
    debug!("Staging changes");
    let output = Command::new("git")
        .args(["add", "-A"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to stage changes: {stderr}");
    }

    // Create commit with bot signature
    let commit_message = create_commit_message(
        attr_path,
        &metadata.version,
        new_version,
        tests_passed,
        components,
    );

    debug!("Creating commit");
    let output = Command::new("git")
        .args(["commit", "-m", &commit_message])
        .envs(git_env.iter().map(|(k, v)| (k, v)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to commit changes: {stderr}");
    }

    // Push to remote
    debug!("Pushing branch to remote");
    let push_target = match &reuse {
        Some(reuse) => format!("+{branch_name}:refs/heads/{}", reuse.head_ref),
        None => format!("{branch_name}:{branch_name}"),
    };
    let output = Command::new("git")
        .args(["push", "-u", fork, &push_target])
        .envs(git_env.iter().map(|(k, v)| (k, v)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Failed to push branch '{branch_name}' to remote '{fork}': {stderr}");
    }

    info!("Pushed branch '{}' to remote", branch_name);

    // Create pull request
    let pr_title = crate::git::update_title(attr_path, &metadata.version, new_version);
    let pr_body = create_pr_body(
        attr_path,
        metadata,
        new_version,
        components,
        diff_markdown.as_deref(),
        &superseded,
    );

    if let Some(reuse) = reuse {
        let pr = github::update_pull_request(
            &pr_config.owner,
            &pr_config.repo,
            reuse.pr.number,
            &pr_title,
            &pr_body,
            &github_token,
        )
        .await?;
        info!("✓ Updated pull request #{} to {}", pr.number, new_version);
        println!("Pull request updated: {}", pr.html_url);
        return Ok(());
    }

    debug!("Creating pull request");
    let pr = github::create_pull_request(
        &pr_config.owner,
        &pr_config.repo,
        &pr_title,
        &pr_body,
        &branch_name,
        &pr_config.base_branch,
        &github_token,
    )
    .await?;

    info!("✓ Created pull request: {}", pr.html_url);
    println!("Pull request created: {}", pr.html_url);

    Ok(())
}

/// Create commit message with optional test status
fn create_commit_message(
    attr_path: &str,
    old_version: &str,
    new_version: &str,
    tests_passed: bool,
    components: &[ComponentUpdate],
) -> String {
    let title = crate::git::update_title(attr_path, old_version, new_version);
    let components = components_commit_lines(components);
    let tests = if tests_passed {
        "\n\nTests: passthru.tests passed"
    } else {
        ""
    };
    format!(
        "{title}{components}{tests}\n\n🤖 Generated with ekapkgs-update\n\nCo-Authored-By: ekapkgs-update \
         <noreply@ekapkgs.org>"
    )
}

/// Create PR body with package metadata
fn create_pr_body(
    attr_path: &str,
    metadata: &PackageMetadata,
    new_version: &str,
    components: &[ComponentUpdate],
    diff_markdown: Option<&str>,
    superseded: &[i64],
) -> String {
    let mut pr_body = format!(
        "## Update {}\n\nUpdates from version {} to {}.",
        attr_path, metadata.version, new_version
    );
    if !components.is_empty() {
        pr_body.push_str("\n\n**Bundled components:**\n");
        for component in components {
            pr_body.push_str(&format!("\n- {component}"));
        }
    }

    // Add optional metadata fields
    if let Some(description) = metadata.description.as_ref() {
        pr_body.push_str(&format!("\n\n**Description:** {description}"));
    }
    if let Some(homepage) = metadata.homepage.as_ref() {
        pr_body.push_str(&format!("\n\n**Homepage:** {homepage}"));
    }
    if let Some(changelog) = metadata.changelog.as_ref() {
        pr_body.push_str(&format!("\n\n**Changelog:** {changelog}"));
    }

    // Add directory diff if available
    if let Some(diff) = diff_markdown {
        pr_body.push_str("\n\n");
        pr_body.push_str(diff);
    }

    pr_body.push_str(&crate::github::existing_prs::supersedes_section(superseded));
    pr_body.push_str("\n\n🤖 Generated with ekapkgs-update");

    pr_body
}

/// Commit message lines for bumped components (empty without any).
pub fn components_commit_lines(components: &[ComponentUpdate]) -> String {
    if components.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = components.iter().map(|c| format!("- {c}")).collect();
    format!("\n\nComponents:\n{}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_in_commit_message() {
        let components = [
            ComponentUpdate {
                name: "containerd".to_owned(),
                old: "v2.3.3".to_owned(),
                new: "v2.4.2".to_owned(),
            },
            ComponentUpdate {
                name: "runc".to_owned(),
                old: "v1.4.3".to_owned(),
                new: "v1.5.3".to_owned(),
            },
        ];
        assert_eq!(components_commit_lines(&[]), "");
        assert_eq!(
            create_commit_message("docker", "29.7.2", "29.10.0", false, &components),
            "docker: 29.7.2 -> 29.10.0\n\nComponents:\n- containerd: v2.3.3 -> v2.4.2\n- runc: \
             v1.4.3 -> v1.5.3\n\n🤖 Generated with ekapkgs-update\n\nCo-Authored-By: \
             ekapkgs-update <noreply@ekapkgs.org>"
        );
    }
}
