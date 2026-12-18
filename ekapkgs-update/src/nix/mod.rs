//! Nix expression evaluation and package metadata extraction.
//!
//! This module provides utilities for interacting with the Nix package manager:
//!
//! - **Expression evaluation**: [`eval_nix_expr`] runs `nix eval` to compute Nix expressions and
//!   returns their JSON-serialized output.
//! - **Attribute introspection**: [`has_attr`] checks whether a Nix file defines a specific
//!   attribute path.
//! - **Entry point normalization**: [`normalize_entry_point`] ensures paths used in `import`
//!   expressions are correctly prefixed.
//!
//! Submodules handle more specialized tasks:
//!
//! - [`command`]: Nix subprocesses under the process-wide timeout
//! - [`flake`]: Flake-based package building and evaluation
//! - [`nix_eval_jobs`]: The nix-eval-jobs JSON format `iets eval-jobs` emits
//! - [`eval_cache`]: Caching of evaluation results keyed by git commit
//! - [`rebuild_count`]: Derivation impact analysis (how many packages rebuild)
//! - [`run_eval`]: Streaming `iets eval-jobs` invocation and output parsing

pub mod command;
pub mod eval_cache;
pub mod flake;
pub mod nix_eval_jobs;
pub mod rebuild_count;
pub mod run_eval;

use std::borrow::Cow;
use std::path::PathBuf;

use anyhow::Context;
use tokio::process::Command;
use tracing::debug;

/// `nix-instantiate <entry> -A <attr>`: the attr's `.drv` path (without a
/// `!<output>` suffix).
pub async fn instantiate_attr(entry: &str, attr: &str) -> anyhow::Result<String> {
    let entry = normalize_entry_point(entry);
    let output = command::nix_output(
        Command::new("nix-instantiate")
            .arg(entry.as_ref())
            .arg("-A")
            .arg(attr),
        "nix-instantiate",
    )
    .await?;
    if !output.status.success() {
        anyhow::bail!(
            "nix-instantiate -A {attr} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().split('!').next().unwrap_or_default())
        .find(|line| line.ends_with(".drv"))
        .map(str::to_owned)
        .with_context(|| format!("nix-instantiate -A {attr} printed no .drv path"))
}

/// Normalize a Nix entry point path by prepending `./` if needed
///
/// Ensures that relative paths are properly prefixed with `./` for use in Nix
/// import expressions, while leaving absolute paths and already-prefixed paths unchanged.
///
/// # Arguments
/// * `entry_point` - The entry point path to normalize
///
/// # Returns
/// A normalized path suitable for use in `import` expressions
///
/// # Examples
/// ```
/// # use ekapkgs_update::nix::normalize_entry_point;
/// assert_eq!(normalize_entry_point("default.nix"), "./default.nix");
/// assert_eq!(normalize_entry_point("./default.nix"), "./default.nix");
/// assert_eq!(
///     normalize_entry_point("/absolute/path.nix"),
///     "/absolute/path.nix"
/// );
/// ```
pub fn normalize_entry_point(entry_point: &str) -> Cow<'_, str> {
    if entry_point.starts_with("./") || entry_point.starts_with('/') {
        Cow::Borrowed(entry_point)
    } else {
        Cow::Owned(format!("./{entry_point}"))
    }
}

/// Evaluate a Nix expression and return the result as a string
///
/// Executes `nix-instantiate --eval -E <expr> --raw` to evaluate arbitrary Nix expressions
/// and returns the result as a trimmed, unquoted string.
///
/// # Arguments
/// * `expr` - The Nix expression to evaluate
///
/// # Returns
/// The evaluated result as a string, with whitespace trimmed and quotes removed
///
/// # Errors
/// Returns an error if:
/// - The nix-instantiate command fails to execute
/// - The evaluation fails (invalid Nix syntax, undefined variables, etc.)
/// - The output cannot be decoded as UTF-8
///
/// # Example
/// ```no_run
/// # use ekapkgs_update::nix::eval_nix_expr;
/// # async fn example() -> anyhow::Result<()> {
/// let version = eval_nix_expr("with import ./. {}; pkgs.hello.version").await?;
/// println!("Hello version: {}", version);
/// # Ok(())
/// # }
/// ```
pub async fn eval_nix_expr(expr: impl AsRef<str>) -> anyhow::Result<String> {
    let expr = expr.as_ref();

    let output = command::nix_output(
        Command::new("nix-instantiate")
            .arg("--eval")
            .arg("-E")
            .arg(expr)
            .arg("--raw"),
        "nix-instantiate",
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("nix-instantiate evaluation failed: {}", stderr.trim());
    }

    let result = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_matches('"')
        .to_owned();

    Ok(result)
}

/// Evaluate a Nix expression for a specific target system
///
/// Like [`eval_nix_expr`] but passes `--system <system>` so that
/// `builtins.currentSystem` resolves to the requested platform.
pub async fn eval_nix_expr_for_system(
    expr: impl AsRef<str>,
    system: &str,
) -> anyhow::Result<String> {
    let expr = expr.as_ref();

    let output = command::nix_output(
        Command::new("nix-instantiate")
            .arg("--eval")
            .arg("-E")
            .arg(expr)
            .arg("--raw")
            .arg("--system")
            .arg(system),
        "nix-instantiate",
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("nix-instantiate evaluation failed: {}", stderr.trim());
    }

    let result = String::from_utf8_lossy(&output.stdout)
        .trim()
        .trim_matches('"')
        .to_owned();

    Ok(result)
}

/// Evaluate a Nix expression that returns a boolean, using `--json` for reliable parsing.
async fn eval_nix_bool(expr: &str) -> anyhow::Result<bool> {
    let output = command::nix_output(
        Command::new("nix-instantiate")
            .arg("--eval")
            .arg("--json")
            .arg("-E")
            .arg(expr),
        "nix-instantiate",
    )
    .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("nix-instantiate evaluation failed: {}", stderr.trim());
    }

    let result = String::from_utf8_lossy(&output.stdout);
    Ok(result.trim() == "true")
}

/// Whether a package's PyPI project may be guessed from its pname: it is a
/// Python package (built with `buildPythonPackage`, which sets
/// `pythonModule`) and its `src` is not a local path (`src = ./stub`: nothing
/// is fetched, so there is no source to update). Evaluation failures count as
/// `false`.
pub async fn may_guess_pypi_project(eval_entry_point: &str, attr_path: &str) -> bool {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let check_expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; p = pkgs.{attr_path}; \
         src = p.src or null; in p ? pythonModule \
         && !(builtins.isPath src || builtins.isString src)"
    );
    eval_nix_bool(&check_expr).await.unwrap_or(false)
}

/// Where a mkManyVariants variant binds its `version`: the position of
/// `version` in the package's `passthru.variantArgs` (set by corepkgs'
/// `mkManyVariants`; `llvm`'s is in `pkgs-many/llvm/variants.nix`, far from
/// `meta.position`), with the version bound there.
///
/// Returns `(file, line, version)`, or `None` when the package has no
/// `variantArgs.version` or it can't be evaluated. The version can differ
/// from the package's (`llvm.git`: `22.0.0-git` vs. its `rev-version`).
pub async fn variant_version_position(
    eval_entry_point: &str,
    attr_path: &str,
) -> Option<(PathBuf, usize, String)> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; a = pkgs.{attr_path}.variantArgs or {{ }}; \
         pos = builtins.unsafeGetAttrPos \"version\" a; in \
         if pos == null || !(builtins.isString (a.version or null)) then \"\" \
         else \"${{pos.file}}\\n${{toString pos.line}}\\n${{a.version}}\""
    );
    let output = eval_nix_expr(&expr)
        .await
        .inspect_err(|e| debug!("{attr_path}: no variantArgs.version position: {e:#}"))
        .ok()?;
    let mut parts = output.lines();
    let file = PathBuf::from(parts.next().filter(|f| !f.is_empty())?);
    let line = parts.next()?.parse().ok()?;
    let version = parts.next()?.to_owned();
    Some((file, line, version))
}

/// Check if a package uses mkManyVariants pattern by evaluating '<pkg> ? variants'
pub async fn is_many_variants_package(
    eval_entry_point: &str,
    attr_path: &str,
) -> anyhow::Result<bool> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let check_expr =
        format!("let pkgs = import {normalized_entry} {{ }}; in pkgs.{attr_path} ? variants");

    match eval_nix_bool(&check_expr).await {
        Ok(is_many_variants) => {
            if is_many_variants {
                debug!("{} is a mkManyVariants package", attr_path);
            }
            Ok(is_many_variants)
        },
        Err(e) => {
            debug!("Failed to check if {} is mkManyVariants: {}", attr_path, e);
            Ok(false)
        },
    }
}

/// Get list of all variant names for a mkManyVariants package
///
/// Evaluates `builtins.attrNames pkg.variants` to get all variant attribute names.
///
/// # Arguments
/// * `eval_entry_point` - Path to the Nix file to import (e.g., "default.nix")
/// * `attr_path` - The package attribute path (e.g., "pkgs.isl")
///
/// # Returns
/// A vector of variant names (e.g., ["v0_20", "v0_23", "v0_27"])
///
/// # Errors
/// Returns an error if the package is not mkManyVariants or evaluation fails
pub async fn get_variants_list(
    eval_entry_point: &str,
    attr_path: &str,
) -> anyhow::Result<Vec<String>> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; in builtins.toJSON (builtins.attrNames \
         pkgs.{attr_path}.variants)"
    );

    let output = eval_nix_expr(&expr).await?;
    let variants: Vec<String> = serde_json::from_str(&output)?;

    debug!("{} has variants: {:?}", attr_path, variants);
    Ok(variants)
}

/// Get version for a specific variant
///
/// # Arguments
/// * `eval_entry_point` - Path to the Nix file to import
/// * `attr_path` - The package attribute path
/// * `variant_name` - The variant to query (e.g., "v0_20")
///
/// # Returns
/// The version string for the specified variant
pub async fn get_variant_version(
    eval_entry_point: &str,
    attr_path: &str,
    variant_name: &str,
) -> anyhow::Result<String> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; in pkgs.{attr_path}.variants.{variant_name}.version"
    );

    eval_nix_expr(&expr).await
}

/// Check if a package has a specific attribute
///
/// Evaluates a Nix expression using the `?` operator to check if an attribute exists
/// on a package. This works for both simple attributes (e.g., "version") and nested
/// attributes (e.g., "passthru.tests").
///
/// # Arguments
/// * `eval_entry_point` - Path to the Nix file to import (e.g., "default.nix")
/// * `attr_path` - The package attribute path (e.g., "pkgs.hello")
/// * `attribute_name` - The attribute to check for (e.g., "version" or "passthru.tests")
///
/// # Returns
/// * `Ok(true)` - The attribute exists
/// * `Ok(false)` - The attribute doesn't exist or evaluation failed
///
/// # Errors
/// This function is designed to be forgiving - evaluation errors are logged and
/// result in `Ok(false)` rather than propagating the error. This makes it suitable
/// for checking optional attributes.
///
/// # Examples
/// ```no_run
/// # use ekapkgs_update::nix::has_attr;
/// # async fn example() -> anyhow::Result<()> {
/// // Check for a simple attribute
/// let has_version = has_attr("default.nix", "pkgs.hello", "version").await?;
///
/// // Check for a nested attribute
/// let has_tests = has_attr("default.nix", "pkgs.mypackage", "passthru.tests").await?;
/// # Ok(())
/// # }
/// ```
pub async fn has_attr(
    eval_entry_point: &str,
    attr_path: &str,
    attribute_name: &str,
) -> anyhow::Result<bool> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let check_expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; in pkgs.{attr_path} ? {attribute_name}"
    );

    match eval_nix_bool(&check_expr).await {
        Ok(has_attribute) => {
            if has_attribute {
                debug!("{} has attribute '{}'", attr_path, attribute_name);
            }
            Ok(has_attribute)
        },
        Err(e) => {
            debug!(
                "Failed to check if {} has attribute '{}': {}",
                attr_path, attribute_name, e
            );
            Ok(false)
        },
    }
}

/// Whether `attr_path` has `passthru.tests`. Unlike [`has_attr`], an
/// evaluation error is returned: a package whose tests were asked for and
/// can't be evaluated must not count as having none (and pass).
pub async fn has_passthru_tests(eval_entry_point: &str, attr_path: &str) -> anyhow::Result<bool> {
    let normalized_entry = normalize_entry_point(eval_entry_point);
    let check_expr = format!(
        "let pkgs = import {normalized_entry} {{ }}; pkg = pkgs.{attr_path}; in \
         pkg ? passthru && pkg.passthru ? tests"
    );
    eval_nix_bool(&check_expr)
        .await
        .with_context(|| format!("evaluate {attr_path}.passthru.tests"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_entry_point_simple() {
        assert_eq!(normalize_entry_point("default.nix"), "./default.nix");
        assert_eq!(normalize_entry_point("./default.nix"), "./default.nix");
    }

    #[test]
    fn test_normalize_entry_point_nested() {
        assert_eq!(
            normalize_entry_point("/absolute/path.nix"),
            "/absolute/path.nix"
        );
        assert_eq!(
            normalize_entry_point("path/to/default.nix"),
            "./path/to/default.nix"
        );

        assert_eq!(
            normalize_entry_point("./path/to/default.nix"),
            "./path/to/default.nix"
        );
        assert_eq!(
            normalize_entry_point("/absolute/path/to/default.nix"),
            "/absolute/path/to/default.nix"
        );
    }
}
