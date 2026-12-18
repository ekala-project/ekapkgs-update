use std::path::{Path, PathBuf};

use anyhow::Context;
use tracing::{debug, info, warn};
use walkdir::WalkDir;

use super::variants::{find_version_in_siblings, replace_standalone_version};
use crate::commands::migrate::{convert_to_final_attrs_pattern_generic, fix_closing_brace};
use crate::nix::{is_many_variants_package, variant_version_position};
use crate::rewrite::{
    align_ref_with_tag, find_and_update_attr, is_single_ref_from, needs_final_attrs_conversion,
    try_fixup_stale_rev, try_update_rev_attr,
};

/// The git tag of the release being updated to, for upstreams whose releases
/// are tags in a repository (GitHub, GitLab, SourceHut).
#[derive(Debug, Clone, Copy)]
pub struct ReleaseTag<'a> {
    /// Tag name, e.g. `v1.2.3`
    pub name: &'a str,
    /// Repository name, as bound by `repo = "…";` in its fetcher
    pub repo: &'a str,
}

/// Update version and hash in a Nix file
///
/// Returns the actual file path that was updated (may differ from input due to mkManyVariants)
///
/// With a `release_tag`, the file's git ref is checked against it: a stale
/// commit SHA is rewritten to reference the version, and a ref built from an
/// older tag scheme is rewritten to the release's tag. Both only happen when
/// the file's only `rev`/`tag` fetches the release's repository.
pub async fn update_nix_file(
    eval_entry_point: &str,
    attr_path: &str,
    file_path: &Path,
    old_version: &str,
    new_version: &str,
    old_hash: Option<&str>,
    new_hash: Option<&str>,
    release_tag: Option<ReleaseTag<'_>>,
) -> anyhow::Result<PathBuf> {
    if file_path.extension().is_some_and(|ext| ext == "json") {
        return update_json_data_file(file_path, old_version, new_version, old_hash, new_hash)
            .await;
    }
    debug!(
        "Updating Nix file at {} using AST manipulation",
        file_path.display()
    );
    let content = tokio::fs::read_to_string(file_path)
        .await
        .with_context(|| format!("read nix file {}", file_path.display()))?;

    // Try to update the version attribute
    let (updated_content, actual_file_path) =
        match find_and_update_attr(&content, "version", new_version, Some(old_version)) {
            Ok(content) => {
                debug!(
                    "Updated version attribute: {} -> {}",
                    old_version, new_version
                );
                (content, file_path.to_path_buf())
            },
            Err(e) if e.is_not_found() => {
                // Version kept in a JSON data file next to the expression
                // (beads-rust: `inherit (data) version;` from hashes.json)
                if let Some(json) = find_version_in_json(file_path, old_version).await? {
                    info!("Using data file {}", json.display());
                    return update_json_data_file(
                        &json,
                        old_version,
                        new_version,
                        old_hash,
                        new_hash,
                    )
                    .await;
                }
                // Version not found - check if this is a mkManyVariants package
                debug!(
                    "Version not found in {}, checking if mkManyVariants",
                    file_path.display()
                );

                if is_many_variants_package(eval_entry_point, attr_path).await? {
                    // Where the variant binds its version (`llvm`'s
                    // `variants.nix`, two directories above `meta.position`)
                    if let Some((updated, variants_file)) = update_variant_args_version(
                        eval_entry_point,
                        attr_path,
                        old_version,
                        new_version,
                    )
                    .await?
                    {
                        info!("Using mkManyVariants file: {}", variants_file.display());
                        return finish_variant_update(variants_file, updated, old_hash, new_hash)
                            .await;
                    }
                    // Otherwise search sibling files
                    let file_path_str = file_path
                        .to_str()
                        .ok_or_else(|| anyhow::anyhow!("Invalid UTF-8 in path"))?;
                    match find_version_in_siblings(file_path_str, old_version, old_hash).await? {
                        Some(sibling_path) => {
                            info!("Using mkManyVariants file: {}", sibling_path);
                            let sibling_content = tokio::fs::read_to_string(&sibling_path)
                                .await
                                .with_context(|| format!("read sibling file {sibling_path}"))?;

                            // The sibling has the version exactly once (outside
                            // longer versions); replace that occurrence
                            let updated = replace_standalone_version(
                                &sibling_content,
                                old_version,
                                new_version,
                            )
                            .with_context(|| {
                                format!("version {old_version} not found once in {sibling_path}")
                            })?;
                            (updated, PathBuf::from(sibling_path))
                        },
                        None => {
                            // No sibling found, return original error
                            return Err(e.into());
                        },
                    }
                } else {
                    // Not a mkManyVariants package, return original error
                    return Err(e.into());
                }
            },
            Err(e) => return Err(e.into()),
        };

    // Try to update the rev attribute if it exists (non-blocking)
    // Only for normal files, not mkManyVariants (which use string replacement)
    let updated_content = if actual_file_path.as_path() == file_path {
        match try_update_rev_attr(&updated_content, old_version, new_version) {
            Ok(content) => {
                debug!(
                    "Updated rev attribute based on version change: {} -> {}",
                    old_version, new_version
                );
                content
            },
            Err(e) if e.is_not_found() => {
                // Check if this is a commit SHA that needs fixing via finalAttrs
                if let Some(tag) = release_tag {
                    try_fixup_commit_sha_rev(&updated_content, tag, new_version)
                } else {
                    debug!("No rev attribute to update (or skipped): {}", e);
                    updated_content
                }
            },
            Err(e) => {
                warn!("Failed to update rev attribute: {}", e);
                updated_content
            },
        }
    } else {
        // For mkManyVariants, we already did string replacement above
        updated_content
    };

    // Point the ref at the release's tag if the tag scheme changed
    let updated_content = match release_tag {
        Some(tag)
            if actual_file_path.as_path() == file_path
                && is_single_ref_from(&updated_content, tag.repo) =>
        {
            match align_ref_with_tag(&updated_content, tag.name, old_version, new_version) {
                Ok(aligned) => {
                    if aligned != updated_content {
                        info!("Rewrote git ref to match release tag {}", tag.name);
                    }
                    aligned
                },
                Err(e) => {
                    debug!("Git ref not aligned with tag {}: {}", tag.name, e);
                    updated_content
                },
            }
        },
        _ => updated_content,
    };

    // Update hash if provided
    let final_content = if let (Some(old_h), Some(new_h)) = (old_hash, new_hash) {
        // For mkManyVariants, use simple string replacement
        // For normal files, use AST-based replacement
        if actual_file_path.as_path() != file_path {
            // mkManyVariants file - use string replacement
            let result = updated_content.replace(old_h, new_h);
            debug!(
                "Updated hash using string replacement: {} -> {}",
                old_h, new_h
            );
            result
        } else {
            // Normal file - try AST-based replacement, then the hash's value
            // wherever it is bound (`cliHash = "…";` in a `let`)
            let hash_attrs = ["hash", "sha256", "outputHash", "src-hash"];

            let in_file = hash_attrs
                .iter()
                .find_map(|&attr_name| {
                    find_and_update_attr(&updated_content, attr_name, new_h, Some(old_h))
                        .ok()
                        .inspect(|_| {
                            debug!("Updated {} attribute: {} -> {}", attr_name, old_h, new_h);
                        })
                })
                .or_else(|| replace_unique_literal(&updated_content, old_h, new_h))
                .or_else(|| {
                    is_placeholder_hash(old_h)
                        .then(|| replace_hash_placeholder(&updated_content, new_h))
                        .flatten()
                });
            match in_file {
                Some(content) => content,
                None => {
                    // Kept in a data file next to it (`sources.json`,
                    // `hashes.nix`): the hash's one literal among the
                    // package directory's other files.
                    update_hash_in_sibling_file(file_path, old_h, new_h)
                        .await?
                        .with_context(|| {
                            format!(
                                "source hash {old_h} is not bound by {} in {} and does not \
                                 appear exactly once as a string among the package directory's \
                                 .nix/.json files",
                                hash_attrs.join("/"),
                                file_path.display()
                            )
                        })?;
                    updated_content
                },
            }
        }
    } else {
        updated_content
    };

    // Write back to file
    tokio::fs::write(&actual_file_path, final_content)
        .await
        .with_context(|| format!("write nix file {}", actual_file_path.display()))?;
    Ok(actual_file_path)
}

/// The file binding a mkManyVariants variant's version, with `old` replaced
/// by `new`: the position of `version` in the package's `variantArgs`, when
/// it binds `old` as a string literal on that line. `None` otherwise (no
/// `variantArgs`, or a version computed there, like `llvm.git`'s
/// `rev-version`).
async fn update_variant_args_version(
    eval_entry_point: &str,
    attr_path: &str,
    old: &str,
    new: &str,
) -> anyhow::Result<Option<(String, PathBuf)>> {
    let Some((file, line, version)) = variant_version_position(eval_entry_point, attr_path).await
    else {
        return Ok(None);
    };
    if version != old {
        debug!(
            "{attr_path}: variantArgs.version is {version}, not the package's {old} ({}:{line})",
            file.display()
        );
        return Ok(None);
    }
    let content = tokio::fs::read_to_string(&file)
        .await
        .with_context(|| format!("read variants file {}", file.display()))?;
    match replace_version_on_line(&content, line, old, new) {
        Some(updated) => Ok(Some((updated, file))),
        None => {
            debug!(
                "{attr_path}: \"{old}\" is not a single string literal on line {line} of {}",
                file.display()
            );
            Ok(None)
        },
    }
}

/// Write a mkManyVariants file whose version was replaced, replacing the
/// source hash in it by value (it sits next to the version there).
async fn finish_variant_update(
    file: PathBuf,
    content: String,
    old_hash: Option<&str>,
    new_hash: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let content = match (old_hash, new_hash) {
        (Some(old), Some(new)) => content.replace(old, new),
        _ => content,
    };
    tokio::fs::write(&file, content)
        .await
        .with_context(|| format!("write nix file {}", file.display()))?;
    Ok(file)
}

/// Replace the string literal `"<old>"` on 1-based `line` of `content` with
/// `"<new>"`; `None` unless it appears there exactly once.
fn replace_version_on_line(content: &str, line: usize, old: &str, new: &str) -> Option<String> {
    let start: usize = content
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(str::len)
        .sum();
    let text = content.get(start..)?.split_inclusive('\n').next()?;
    let literal = format!("\"{old}\"");
    let mut found = text.match_indices(&literal);
    let (offset, _) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    let at = start + offset;
    Some(format!(
        "{}\"{new}\"{}",
        &content[..at],
        &content[at + literal.len()..]
    ))
}

/// Whether `hash` is the value of a `lib.fakeHash`/`lib.fakeSri`/
/// `lib.fakeSha256` placeholder an unfinished package leaves in. (Our own
/// discovery placeholder is a different value and is always a literal.)
fn is_placeholder_hash(hash: &str) -> bool {
    let hash = hash.strip_prefix("sha256:").unwrap_or(hash);
    hash == crate::hash_discovery::LIB_FAKE_HASH
        || (hash.len() == 52 && hash.bytes().all(|b| b == b'0'))
}

/// Replace the file's one `lib.fakeHash`/`lib.fakeSha256`/`lib.fakeSri` with
/// the string literal `new`.
fn replace_hash_placeholder(content: &str, new: &str) -> Option<String> {
    let mut sites = super::fod_refresh::FAKE_HASH_PLACEHOLDERS
        .iter()
        .flat_map(|text| {
            super::fod_refresh::text_offsets(content, text)
                .into_iter()
                .map(move |offset| (offset, text.len()))
        });
    let (offset, len) = sites.next()?;
    if sites.next().is_some() {
        return None;
    }
    Some(format!(
        "{}\"{new}\"{}",
        &content[..offset],
        &content[offset + len..]
    ))
}

/// Replace the string literal `"old"` with `"new"` if it appears exactly once.
///
/// Hashes are unique strings, so a hash bound under any name (`cliHash`,
/// `mobyHash`) can be updated by value.
fn replace_unique_literal(content: &str, old: &str, new: &str) -> Option<String> {
    let quoted = format!("\"{old}\"");
    let offsets: Vec<usize> = content.match_indices(&quoted).map(|(i, _)| i).collect();
    // Several systems sharing one hash (`x86_64-linux = "…"; aarch64-linux =
    // "…";`, greptile-cli's single JS file): the build machine's line.
    let host = super::fod_platforms::native_system();
    let offset = match offsets.as_slice() {
        [offset] => *offset,
        [] => return None,
        several => {
            let on_host_line: Vec<usize> = several
                .iter()
                .copied()
                .filter(|&i| {
                    let line_start = content[..i].rfind('\n').map_or(0, |n| n + 1);
                    content[line_start..i]
                        .trim_start()
                        .trim_start_matches('"')
                        .starts_with(&host)
                })
                .collect();
            match on_host_line.as_slice() {
                [offset] => *offset,
                _ => return None,
            }
        },
    };
    debug!("Updated hash by value: {} -> {}", old, new);
    Some(format!(
        "{}\"{new}\"{}",
        &content[..offset],
        &content[offset + quoted.len()..]
    ))
}

/// Replace the hash bound by `attr` (`cargoHash`, `vendorHash`,
/// `npmDepsHash`, `nugetDeps`, `composerDepsHash`) from `old_hash` to
/// `new_hash`.
pub async fn update_hash_attr(
    file_path: &Path,
    attr: &str,
    old_hash: &str,
    new_hash: &str,
) -> anyhow::Result<()> {
    debug!("Updating {attr} in {}", file_path.display());
    let content = tokio::fs::read_to_string(file_path)
        .await
        .with_context(|| format!("read nix file {}", file_path.display()))?;

    // A JSON data file has no Nix to parse.
    let bound = if file_path.extension().is_some_and(|ext| ext == "json") {
        None
    } else {
        match find_and_update_attr(&content, attr, new_hash, Some(old_hash)) {
            Ok(updated) => Some(updated),
            Err(e) if e.is_not_found() => None,
            Err(e) => return Err(e.into()),
        }
    };
    let (target, updated_content) = match bound {
        Some(updated) => (file_path.to_path_buf(), updated),
        // Not bound literally (`inherit (data) cargoHash;`): the hash's
        // only occurrence among the package's files
        None => {
            let dir = file_path.parent().unwrap_or(file_path);
            replace_unique_literal_in_dir(dir, old_hash, new_hash)
                .await?
                .with_context(|| {
                    format!(
                        "{attr} is not bound literally in {}, and {old_hash} does not \
                             appear exactly once among the package's files",
                        file_path.display()
                    )
                })?
        },
    };
    debug!(
        "Updated {attr}: {old_hash} -> {new_hash} in {}",
        target.display()
    );

    tokio::fs::write(&target, updated_content)
        .await
        .with_context(|| format!("write {}", target.display()))?;
    Ok(())
}

/// Most files [`package_files`] reads below a package directory. A directory
/// with more is a shared one (`pkgs/top-level`, a scope's directory), where
/// only the files directly in it are the package's.
const MAX_PACKAGE_FILES: usize = 256;

/// How deep [`package_files`] looks below the package directory
/// (`./deps/x86_64-linux/hashes.nix` is depth 3).
const MAX_PACKAGE_DEPTH: usize = 3;

/// The `.nix`/`.json` files of the package in `dir`, with their content:
/// those in `dir` and its subdirectories (`./deps/*.nix`; hidden ones
/// skipped), or only those directly in `dir` when it holds more than
/// [`MAX_PACKAGE_FILES`].
pub(super) async fn package_files(dir: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let root = dir.to_path_buf();
    let paths = tokio::task::spawn_blocking(move || package_file_paths(&root))
        .await
        .context("list package files")??;
    let mut files = Vec::with_capacity(paths.len());
    for path in paths {
        let content = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("read {}", path.display()))?;
        files.push((path, content));
    }
    Ok(files)
}

/// The paths for [`package_files`], sorted.
fn package_file_paths(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    // `cap`: stop once there are more paths than that.
    let walk = |depth: usize, cap: Option<usize>| -> anyhow::Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        let entries = WalkDir::new(dir)
            .max_depth(depth)
            .into_iter()
            .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'));
        for entry in entries {
            let entry = entry.with_context(|| format!("read directory {}", dir.display()))?;
            let wanted = entry
                .path()
                .extension()
                .is_some_and(|ext| ext == "nix" || ext == "json");
            if wanted && entry.file_type().is_file() {
                paths.push(entry.into_path());
                if cap.is_some_and(|cap| paths.len() > cap) {
                    return Ok(paths);
                }
            }
        }
        Ok(paths)
    };
    let mut paths = walk(MAX_PACKAGE_DEPTH, Some(MAX_PACKAGE_FILES))?;
    if paths.len() > MAX_PACKAGE_FILES {
        paths = walk(1, None)?;
    }
    paths.sort();
    Ok(paths)
}

/// Replace the string literal `old` where it appears exactly once among
/// `files`, returning that file and its new content.
fn plan_unique_literal(
    files: &[(PathBuf, String)],
    old: &str,
    new: &str,
) -> Option<(PathBuf, String)> {
    let quoted = format!("\"{old}\"");
    let mut hits = files.iter().flat_map(|(path, content)| {
        std::iter::repeat_n((path, content), content.matches(&quoted).count())
    });
    let (path, content) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some((
        path.clone(),
        content.replacen(&quoted, &format!("\"{new}\""), 1),
    ))
}

/// Replace the source hash `old` where it appears exactly once among the
/// `.nix`/`.json` files next to `file_path` (`file_path` itself, which does
/// not contain it, excluded), writing that file. Returns the file written.
async fn update_hash_in_sibling_file(
    file_path: &Path,
    old: &str,
    new: &str,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(dir) = file_path.parent() else {
        return Ok(None);
    };
    let files: Vec<_> = package_files(dir)
        .await?
        .into_iter()
        .filter(|(path, _)| path != file_path)
        .collect();
    let Some((path, content)) = plan_unique_literal(&files, old, new) else {
        return Ok(None);
    };
    tokio::fs::write(&path, content)
        .await
        .with_context(|| format!("write {}", path.display()))?;
    info!("Updated source hash in {}", path.display());
    Ok(Some(path))
}

async fn replace_unique_literal_in_dir(
    dir: &Path,
    old: &str,
    new: &str,
) -> anyhow::Result<Option<(PathBuf, String)>> {
    Ok(plan_unique_literal(&package_files(dir).await?, old, new))
}

/// `"version": "<old>"` replaced, when it appears exactly once.
fn update_json_version(content: &str, old: &str, new: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(r#""version"(\s*:\s*)"{}""#, regex::escape(old))).ok()?;
    let mut matches = re.find_iter(content);
    let found = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    let replaced = re.replace(
        &content[found.start()..found.end()],
        |caps: &regex::Captures<'_>| format!(r#""version"{}"{new}""#, &caps[1]),
    );
    Some(format!(
        "{}{replaced}{}",
        &content[..found.start()],
        &content[found.end()..]
    ))
}

/// The one JSON file next to `file_path` holding `"version": "<version>"`.
async fn find_version_in_json(file_path: &Path, version: &str) -> anyhow::Result<Option<PathBuf>> {
    let Some(dir) = file_path.parent() else {
        return Ok(None);
    };
    let mut found = package_files(dir)
        .await?
        .into_iter()
        .filter(|(path, content)| {
            path.extension().is_some_and(|ext| ext == "json")
                && update_json_version(content, version, version).is_some()
        });
    let first = found.next();
    Ok(if found.next().is_some() {
        None
    } else {
        first.map(|(path, _)| path)
    })
}

/// Update the version and (by value) the hash in a JSON data file.
async fn update_json_data_file(
    path: &Path,
    old_version: &str,
    new_version: &str,
    old_hash: Option<&str>,
    new_hash: Option<&str>,
) -> anyhow::Result<PathBuf> {
    let mut content = tokio::fs::read_to_string(path)
        .await
        .with_context(|| format!("read {}", path.display()))?;
    if old_version != new_version {
        content = update_json_version(&content, old_version, new_version).with_context(|| {
            format!(
                "\"version\": \"{old_version}\" does not appear exactly once in {}",
                path.display()
            )
        })?;
    }
    if let (Some(old), Some(new)) = (old_hash, new_hash) {
        content = replace_unique_literal(&content, old, new)
            .with_context(|| format!("{old} does not appear exactly once in {}", path.display()))?;
    }
    tokio::fs::write(path, content)
        .await
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path.to_path_buf())
}

/// Attempt to fix a stale commit-SHA `rev` by converting to `finalAttrs`
/// (if needed) and rewriting `rev` to reference the version via the tag format.
///
/// Returns the fixed content on success, or the original content unchanged
/// if the fixup is not applicable.
fn try_fixup_commit_sha_rev(content: &str, tag: ReleaseTag<'_>, new_version: &str) -> String {
    use crate::rewrite::rev_update::{extract_rev_value, is_likely_commit_sha};

    // The SHA must belong to the release's repository, and be the only ref:
    // otherwise it may pin some other source (opencv's third-party data).
    if !is_single_ref_from(content, tag.repo) {
        debug!(
            "Rev not fixed up: not the only ref, or not from {}",
            tag.repo
        );
        return content.to_owned();
    }

    // Only attempt fixup when rev is actually a commit SHA
    let is_sha = extract_rev_value(content)
        .map(|rev| is_likely_commit_sha(&rev))
        .unwrap_or(false);
    if !is_sha {
        debug!("No rev attribute to update (not a commit SHA)");
        return content.to_owned();
    }

    info!("Detected stale commit SHA in rev, attempting to fix");

    let mut fixable = content.to_owned();

    // Convert to finalAttrs if the builder doesn't use rec or finalAttrs
    if needs_final_attrs_conversion(&fixable) {
        match convert_to_final_attrs_pattern_generic(&fixable).and_then(|c| fix_closing_brace(&c)) {
            Ok(converted) => {
                info!("Converted to finalAttrs pattern for version reference");
                fixable = converted;
            },
            Err(e) => {
                warn!("Could not convert to finalAttrs: {}", e);
                return content.to_owned();
            },
        }
    }

    // Rewrite rev to reference version
    match try_fixup_stale_rev(&fixable, tag.name, new_version) {
        Ok(fixed) => {
            info!("Fixed stale rev to reference version via tag format");
            fixed
        },
        Err(e) => {
            debug!("Rev fixup not applicable: {}", e);
            content.to_owned()
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        plan_unique_literal, replace_unique_literal, replace_version_on_line, update_json_version,
    };

    #[test]
    fn package_files_include_subdirectories_of_a_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for file in [
            "default.nix",
            "deps/x86_64-linux/hashes.nix",
            "deps/sources.json",
            ".git/config.nix",
            "README.md",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
        let found: Vec<_> = super::package_file_paths(root)
            .unwrap()
            .into_iter()
            .map(|p| p.strip_prefix(root).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            found,
            [
                "default.nix",
                "deps/sources.json",
                "deps/x86_64-linux/hashes.nix"
            ]
            .map(PathBuf::from)
        );

        // A shared directory (many packages below it): only its own files.
        for i in 0..=super::MAX_PACKAGE_FILES {
            let path = root.join(format!("pkgs/p{i}/default.nix"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
        let found = super::package_file_paths(root).unwrap();
        assert_eq!(found, vec![root.join("default.nix")]);
    }

    #[tokio::test]
    async fn source_hash_in_a_data_file_next_to_the_expression() {
        let dir = tempfile::tempdir().unwrap();
        let nix = dir.path().join("default.nix");
        std::fs::write(
            &nix,
            "let sources = builtins.fromJSON (builtins.readFile ./sources.json); in {\n  \
             version = \"1.0\";\n  src = fetchurl { inherit (sources) hash; };\n}\n",
        )
        .unwrap();
        let json = dir.path().join("sources.json");
        std::fs::write(&json, "{ \"hash\": \"sha256-old\" }\n").unwrap();

        super::update_nix_file(
            "default.nix",
            "pkg",
            &nix,
            "1.0",
            "1.1",
            Some("sha256-old"),
            Some("sha256-new"),
            None,
        )
        .await
        .unwrap();
        assert!(
            std::fs::read_to_string(&nix)
                .unwrap()
                .contains("version = \"1.1\";")
        );
        assert_eq!(
            std::fs::read_to_string(&json).unwrap(),
            "{ \"hash\": \"sha256-new\" }\n"
        );
    }

    #[test]
    fn version_on_a_line() {
        let variants = "{\n  v21 = {\n    version = \"21.1.8\";\n  };\n  v22 = {\n    version = \"22.1.4\";\n    officialRelease.sha256 = \"sha256-x\";\n  };\n}\n";
        let cases: &[(usize, &str, Option<&str>)] = &[
            (6, "22.1.4", Some("    version = \"22.1.8\";\n")),
            (3, "21.1.8", Some("    version = \"22.1.8\";\n")),
            // Not on that line
            (3, "22.1.4", None),
            (0, "22.1.4", None),
            (99, "22.1.4", None),
            // Only a whole string literal: `2.1` is in `22.1.4` but not `"2.1"`
            (6, "2.1", None),
        ];
        for &(line, old, expected) in cases {
            let got = replace_version_on_line(variants, line, old, "22.1.8");
            match expected {
                Some(text) => {
                    let got = got.unwrap_or_else(|| panic!("line {line} {old}"));
                    assert_eq!(
                        got.lines()
                            .nth(line - 1)
                            .map(|l| format!("{l}\n"))
                            .as_deref(),
                        Some(text)
                    );
                    // Nothing else changes
                    assert_eq!(
                        got.replace("22.1.8", old),
                        variants.replace("22.1.8", old),
                        "{line} {old}"
                    );
                },
                None => assert_eq!(got, None, "line {line} {old}"),
            }
        }
        // Twice on the line
        assert_eq!(
            replace_version_on_line("{ version = \"1.0\"; v = \"1.0\"; }", 1, "1.0", "1.1"),
            None
        );
    }

    #[test]
    fn hash_placeholders() {
        use super::{is_placeholder_hash, replace_hash_placeholder};
        assert!(is_placeholder_hash(crate::hash_discovery::LIB_FAKE_HASH));
        assert!(!is_placeholder_hash(
            crate::hash_discovery::PLACEHOLDER_HASH
        ));
        assert!(is_placeholder_hash(&"0".repeat(52)));
        assert!(!is_placeholder_hash("sha256-abc"));
        assert_eq!(
            replace_hash_placeholder("src = fetchurl { hash = lib.fakeHash; };", "sha256-x")
                .as_deref(),
            Some("src = fetchurl { hash = \"sha256-x\"; };")
        );
        // Two placeholders (another FOD left unfinished): ambiguous.
        assert_eq!(
            replace_hash_placeholder("a = lib.fakeHash; b = lib.fakeSha256;", "sha256-x"),
            None
        );
    }

    #[test]
    fn json_data_files() {
        let beads = "{\n  \"version\": \"0.7.3\",\n  \"hash\": \"sha256-src\",\n  \
                     \"frankensqlite\": { \"version\" : \"0.7.30\" }\n}\n";
        assert_eq!(
            update_json_version(beads, "0.7.3", "0.7.6").as_deref(),
            Some(beads.replacen("\"0.7.3\"", "\"0.7.6\"", 1).as_str())
        );
        // Spacing is kept; a longer version is not matched.
        assert_eq!(
            update_json_version(beads, "0.7.30", "0.8.0").as_deref(),
            Some(
                beads
                    .replace("\"version\" : \"0.7.30\"", "\"version\" : \"0.8.0\"")
                    .as_str()
            )
        );
        assert_eq!(update_json_version(beads, "0.7", "0.8"), None);
        let twice = "{\"version\": \"1.0\", \"x\": {\"version\": \"1.0\"}}";
        assert_eq!(update_json_version(twice, "1.0", "1.1"), None);

        let files = vec![
            (
                PathBuf::from("default.nix"),
                "inherit (data) cargoHash;".to_owned(),
            ),
            (
                PathBuf::from("hashes.json"),
                "{\"cargoHash\": \"sha256-old\"}".to_owned(),
            ),
        ];
        assert_eq!(
            plan_unique_literal(&files, "sha256-old", "sha256-new"),
            Some((
                PathBuf::from("hashes.json"),
                "{\"cargoHash\": \"sha256-new\"}".to_owned()
            ))
        );
        let mut twice = files.clone();
        twice[0].1 = "x = \"sha256-old\";".to_owned();
        assert_eq!(
            plan_unique_literal(&twice, "sha256-old", "sha256-new"),
            None
        );
        assert_eq!(
            plan_unique_literal(&files, "sha256-missing", "sha256-new"),
            None
        );
    }

    #[test]
    fn replace_unique_literal_cases() {
        let docker = r#"cliHash = "sha256-old"; mobyHash = "sha256-moby";"#;
        let cases = [
            (
                docker,
                "sha256-old",
                Some(r#"cliHash = "sha256-new"; mobyHash = "sha256-moby";"#),
            ),
            (docker, "sha256-missing", None),
            // Only whole string literals match.
            (r#"a = "sha256-old2";"#, "sha256-old", None),
            // Ambiguous.
            (r#"a = "sha256-old"; b = "sha256-old";"#, "sha256-old", None),
        ];
        // Shared by several systems: the build machine's line.
        let host = crate::commands::update::fod_platforms::native_system();
        let shared =
            format!("hashes = {{\n  zz-other = \"sha256-old\";\n  {host} = \"sha256-old\";\n}};\n");
        assert_eq!(
            replace_unique_literal(&shared, "sha256-old", "sha256-new"),
            Some(format!(
                "hashes = {{\n  zz-other = \"sha256-old\";\n  {host} = \"sha256-new\";\n}};\n"
            ))
        );
        for (content, old, expected) in cases {
            assert_eq!(
                replace_unique_literal(content, old, "sha256-new").as_deref(),
                expected,
                "{content}"
            );
        }
    }
}
