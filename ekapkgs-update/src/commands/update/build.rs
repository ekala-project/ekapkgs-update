use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tracing::{debug, warn};

/// Extra arguments appended to every `nix-build` invocation.
/// Set once at process startup (e.g., `--builders 'external'`).
static EXTRA_NIX_BUILD_ARGS: OnceLock<Vec<String>> = OnceLock::new();

/// Initialize extra nix-build arguments. Must be called before any builds.
/// Calling more than once is a no-op (OnceLock semantics).
pub fn set_extra_nix_build_args(args: Vec<String>) {
    let _ = EXTRA_NIX_BUILD_ARGS.set(args);
}

pub fn get_extra_nix_build_args() -> &'static [String] {
    EXTRA_NIX_BUILD_ARGS.get().map_or(&[], |v| v.as_slice())
}

/// Wall-clock limit of every update `nix-build` ([`nix_build_output`]).
/// Set once at startup by `run`/`watch`/`update`; unset means no limit.
static NIX_BUILD_TIMEOUT: OnceLock<Option<Duration>> = OnceLock::new();

/// Initialize the build timeout. Calling more than once is a no-op.
pub fn set_nix_build_timeout(limit: Option<Duration>) {
    let _ = NIX_BUILD_TIMEOUT.set(limit);
}

fn nix_build_timeout() -> Option<Duration> {
    NIX_BUILD_TIMEOUT.get().copied().flatten()
}

/// How long the pipes are still read after a timed-out build was killed
/// (a local builder it forked may hold them open).
const KILLED_BUILD_DRAIN: Duration = Duration::from_secs(5);

/// Run a `nix-build` (or `nix build`) of the update workflow, limited to the
/// build timeout. A build that hangs (a stuck substituter, remote builder or
/// lock) would otherwise hold its update forever, and with it the `watch`
/// cycle that waits for every dispatched update. On timeout nix-build is
/// killed and the error carries the end of what it printed.
pub async fn nix_build_output(cmd: &mut Command) -> anyhow::Result<Output> {
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    let Some(limit) = nix_build_timeout() else {
        return cmd.output().await.context("Failed to execute nix-build");
    };
    output_within(cmd, limit).await
}

/// [`nix_build_output`] with an explicit limit.
async fn output_within(cmd: &mut Command, limit: Duration) -> anyhow::Result<Output> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to execute nix-build")?;
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => Ok(Output {
            status: status.context("Failed to wait for nix-build")?,
            stdout: stdout.await.unwrap_or_default(),
            stderr: stderr.await.unwrap_or_default(),
        }),
        Err(_) => {
            if let Err(e) = child.kill().await {
                warn!("Failed to kill timed-out nix-build: {}", e);
            }
            stdout.abort();
            let printed = match tokio::time::timeout(KILLED_BUILD_DRAIN, stderr).await {
                Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                _ => String::new(),
            };
            anyhow::bail!("{}", timeout_message(limit, &printed))
        },
    }
}

/// Read a child's pipe to the end in the background.
fn read_pipe<R>(pipe: Option<R>) -> tokio::task::JoinHandle<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes).await;
        }
        bytes
    })
}

/// The error of a timed-out build. "timed out after N seconds" is what the
/// failure classifier recognizes as a timeout.
fn timeout_message(limit: Duration, printed: &str) -> String {
    let printed = crate::text::tail(printed.trim_end(), 8000);
    let mut message = format!(
        "nix-build timed out after {} seconds (build timeout) and was killed",
        limit.as_secs()
    );
    if !printed.is_empty() {
        message.push_str("; its last output:\n");
        message.push_str(printed);
    }
    message
}

/// Build Nix expression and return stdout/stderr
///
/// Returns a tuple of (success, stdout, stderr)
pub async fn build_nix_expr(
    eval_entry_point: &str,
    attr_path: &str,
    attr_suffix: Option<&str>,
) -> anyhow::Result<(bool, String, String)> {
    build_nix_expr_with(eval_entry_point, attr_path, attr_suffix, &[]).await
}

/// [`build_nix_expr`] with additional `nix-build` arguments (`--keep-going`).
pub async fn build_nix_expr_with(
    eval_entry_point: &str,
    attr_path: &str,
    attr_suffix: Option<&str>,
    args: &[&str],
) -> anyhow::Result<(bool, String, String)> {
    let full_attr = if let Some(suffix) = attr_suffix {
        format!("{attr_path}.{suffix}")
    } else {
        attr_path.to_owned()
    };

    debug!("Building {}", full_attr);

    // `--no-out-link`: no caller reads the out-link, and a `result` symlink
    // in the process's cwd is shared (and overwritten) by concurrent builds.
    // `kill_on_drop`: a cancelled or timed-out build stops nix-build.
    let mut cmd = Command::new("nix-build");
    cmd.arg(eval_entry_point)
        .arg("-A")
        .arg(&full_attr)
        .arg("--no-out-link")
        .args(args)
        .kill_on_drop(true);
    for arg in get_extra_nix_build_args() {
        cmd.arg(arg);
    }
    let output = nix_build_output(&mut cmd).await?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    Ok((output.status.success(), stdout, stderr))
}

/// Build Nix expression for a specific target system
///
/// Like [`build_nix_expr`] but passes `--system <system>` so that
/// `builtins.currentSystem` resolves to the requested platform.
#[allow(dead_code)] // public API, not called yet
pub async fn build_nix_expr_for_system(
    eval_entry_point: &str,
    attr_path: &str,
    attr_suffix: Option<&str>,
    system: &str,
) -> anyhow::Result<(bool, String, String)> {
    let full_attr = if let Some(suffix) = attr_suffix {
        format!("{attr_path}.{suffix}")
    } else {
        attr_path.to_owned()
    };

    debug!("Building {} for system {}", full_attr, system);

    let mut cmd = Command::new("nix-build");
    cmd.arg(eval_entry_point)
        .arg("-A")
        .arg(&full_attr)
        .arg("--system")
        .arg(system);
    for arg in get_extra_nix_build_args() {
        cmd.arg(arg);
    }
    let output = nix_build_output(&mut cmd).await?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    Ok((output.status.success(), stdout, stderr))
}

/// Build a flake package and return stdout/stderr
///
/// Uses `nix build <installable>` to build flake packages.
///
/// # Arguments
/// * `installable` - The flake installable path (e.g., ".#hello" or
///   ".#packages.x86_64-linux.hello")
/// * `attr_suffix` - Optional suffix to append (e.g., "passthru.tests")
///
/// # Returns
/// A tuple of (success, stdout, stderr)
pub async fn build_flake_package(
    installable: &str,
    attr_suffix: Option<&str>,
) -> anyhow::Result<(bool, String, String)> {
    let full_installable = if let Some(suffix) = attr_suffix {
        format!("{installable}.{suffix}")
    } else {
        installable.to_owned()
    };

    debug!("Building flake package: {}", full_installable);

    let mut cmd = Command::new("nix");
    cmd.arg("build").arg(&full_installable).arg("--no-link"); // Don't create result symlink
    let output = nix_build_output(&mut cmd).await?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    Ok((output.status.success(), stdout, stderr))
}

/// Detect reversed patch errors and extract the patch filename
///
/// Looks for "Reversed (or previously applied) patch detected!" in the last 20 lines
/// and extracts the patch name from the preceding "applying patch" line.
///
/// Returns the patch filename to be removed from the patches array.
pub fn detect_reversed_patch(stderr: &str) -> Option<String> {
    let patch_regex = Regex::new(r"applying patch /nix/store/[^-]+-(.+)").ok()?;

    // Take last 20 lines in reverse order
    let last_lines: Vec<_> = stderr.lines().rev().take(20).collect();

    // Find position of error message
    last_lines
        .iter()
        .position(|line| line.contains("Reversed (or previously applied) patch detected!"))
        .and_then(|error_pos| {
            // From error position onward, find first patch name
            last_lines[error_pos..].iter().find_map(|line| {
                patch_regex
                    .captures(line)
                    .and_then(|caps| caps.get(1))
                    .map(|m| m.as_str().to_owned())
            })
        })
}

/// Temporary directory holding `nix-build` out-links, removed on drop.
///
/// Every build gets its own directory so concurrent builds (run/watch
/// update many packages at once) never share or clobber `result*` links.
struct OutLinkDir(PathBuf);

impl OutLinkDir {
    fn create() -> anyhow::Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("ekapkgs-update-build-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create out-link directory {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for OutLinkDir {
    fn drop(&mut self) {
        // Removing the links only drops their GC roots; the outputs stay in
        // the store until the next garbage collection.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Build a Nix expression and return all output paths
///
/// Builds the package and returns a list of (output_name, store_path) tuples
/// for all outputs (e.g., "out", "dev", "lib", etc.), with "out" first.
///
/// This never reads or changes the process working directory: `nix-build`
/// runs in `work_dir` (when given, so a relative `eval_entry_point`
/// resolves against it) and its out-links go to a private temporary
/// directory that is removed before returning. It is safe to call
/// concurrently.
///
/// # Arguments
/// * `work_dir` - Directory to run `nix-build` in (`None`: inherit the cwd)
/// * `eval_entry_point` - Path to the Nix file to evaluate
/// * `attr_path` - Attribute path to build
/// * `attr_suffix` - Optional suffix to append
///
/// # Returns
/// A vector of (output_name, store_path) tuples, or an error if the build failed
pub async fn build_and_get_outputs(
    work_dir: Option<&Path>,
    eval_entry_point: &str,
    attr_path: &str,
    attr_suffix: Option<&str>,
) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let full_attr = if let Some(suffix) = attr_suffix {
        format!("{attr_path}.{suffix}")
    } else {
        attr_path.to_owned()
    };

    debug!("Building {} and extracting outputs", full_attr);

    let links = OutLinkDir::create()?;
    let out_link = links.0.join("result");

    let mut cmd = Command::new("nix-build");
    cmd.arg(eval_entry_point)
        .arg("-A")
        .arg(&full_attr)
        .arg("-o")
        .arg(&out_link);
    if let Some(dir) = work_dir {
        cmd.current_dir(dir);
    }
    for arg in get_extra_nix_build_args() {
        cmd.arg(arg);
    }
    let output = nix_build_output(&mut cmd).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Build failed for {full_attr}: {stderr}");
    }

    collect_out_links(&links.0)
}

/// Read the `result` / `result-<output>` links `nix-build -o <dir>/result`
/// created, as (output_name, store_path) with "out" first and the rest
/// sorted by name.
fn collect_out_links(dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut outputs = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let output_name = match name.strip_prefix("result") {
            Some("") => "out",
            Some(rest) => match rest.strip_prefix('-') {
                Some(suffix) if !suffix.is_empty() => suffix,
                _ => continue,
            },
            None => continue,
        };
        let store_path = std::fs::canonicalize(entry.path())
            .with_context(|| format!("resolve build output link {name}"))?;
        outputs.push((output_name.to_owned(), store_path));
    }
    outputs.sort_by(|(a, _), (b, _)| (a != "out", a).cmp(&(b != "out", b)));
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[tokio::test]
    async fn build_within_its_limit_returns_its_output() {
        let output = output_within(
            &mut sh("echo built; echo progress >&2; exit 3"),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "built\n");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "progress\n");
    }

    /// A hung build is killed at its limit; the error keeps what it printed
    /// and is classified as a timeout.
    #[tokio::test]
    async fn hung_build_is_killed_at_its_limit() {
        let started = std::time::Instant::now();
        let error = output_within(
            &mut sh("echo \"copying path '/nix/store/x' from 'https://cache'\" >&2; exec sleep 60"),
            Duration::from_millis(300),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(20));
        let message = format!("{error:#}");
        assert!(
            message.starts_with("nix-build timed out after 0 seconds"),
            "{message}"
        );
        assert!(message.contains("copying path '/nix/store/x'"), "{message}");

        let category = crate::failure_category::classify(&crate::failure_category::FailureInput {
            log: &message,
            phase: Some("build"),
            attr_path: "hello",
            ..Default::default()
        });
        assert_eq!(
            category.category,
            crate::failure_category::FailureCategory::Timeout
        );
    }

    #[test]
    fn timeout_message_without_output() {
        assert_eq!(
            timeout_message(Duration::from_secs(600), "  \n"),
            "nix-build timed out after 600 seconds (build timeout) and was killed"
        );
    }

    #[test]
    fn collect_out_links_names_outputs_out_first() {
        let links = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        for name in ["out", "dev", "lib", "man"] {
            std::fs::create_dir(store.path().join(name)).unwrap();
        }
        symlink(store.path().join("man"), links.path().join("result-man")).unwrap();
        symlink(store.path().join("out"), links.path().join("result")).unwrap();
        symlink(store.path().join("dev"), links.path().join("result-dev")).unwrap();
        symlink(store.path().join("lib"), links.path().join("result-lib")).unwrap();
        // Not out-links.
        std::fs::write(links.path().join("resultx"), "").unwrap();
        std::fs::write(links.path().join("result-"), "").unwrap();
        std::fs::write(links.path().join("other"), "").unwrap();

        let outputs = collect_out_links(links.path()).unwrap();
        let names: Vec<_> = outputs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["out", "dev", "lib", "man"]);
        let store = std::fs::canonicalize(store.path()).unwrap();
        assert_eq!(outputs[0].1, store.join("out"));
        assert_eq!(outputs[3].1, store.join("man"));
    }

    #[test]
    fn out_link_dirs_are_unique_and_removed_on_drop() {
        let a = OutLinkDir::create().unwrap();
        let b = OutLinkDir::create().unwrap();
        assert_ne!(a.0, b.0);
        let path = a.0.clone();
        assert!(path.is_dir());
        drop(a);
        assert!(!path.exists());
    }
}
