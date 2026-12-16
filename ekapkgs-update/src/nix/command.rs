//! Nix subprocesses under a wall-clock limit.
//!
//! A nix command that hangs (a stuck substituter, remote builder, download or
//! lock) would otherwise hold its update forever, and with it the `watch`
//! cycle that waits for every dispatched update. Builds, URL prefetches and
//! the update workflow's evaluations therefore run through [`nix_output`],
//! which kills the command at the process-wide limit set once at startup
//! ([`set_nix_timeout`]; `--build-timeout` / `[nix] build_timeout_minutes`).

use std::process::{Output, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tracing::warn;

/// Wall-clock limit of every [`nix_output`] command. Unset means no limit.
static NIX_TIMEOUT: OnceLock<Option<Duration>> = OnceLock::new();

/// Initialize the nix command timeout. Calling more than once is a no-op.
pub fn set_nix_timeout(limit: Option<Duration>) {
    let _ = NIX_TIMEOUT.set(limit);
}

fn nix_timeout() -> Option<Duration> {
    NIX_TIMEOUT.get().copied().flatten()
}

/// How long the pipes are still read after a timed-out command was killed
/// (a local builder it forked may hold them open).
const KILLED_DRAIN: Duration = Duration::from_secs(5);

/// Run `cmd` (named `program` in errors) to completion and collect its
/// output, limited to the nix timeout. On timeout the command is killed and
/// the error carries the end of what it printed.
pub async fn nix_output(cmd: &mut Command, program: &str) -> anyhow::Result<Output> {
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    let Some(limit) = nix_timeout() else {
        return cmd
            .output()
            .await
            .with_context(|| format!("Failed to execute {program}"));
    };
    output_within(cmd, program, limit).await
}

/// [`nix_output`] with an explicit limit.
pub(crate) async fn output_within(
    cmd: &mut Command,
    program: &str,
    limit: Duration,
) -> anyhow::Result<Output> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to execute {program}"))?;
    let stdout = read_pipe(child.stdout.take());
    let stderr = read_pipe(child.stderr.take());
    match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => Ok(Output {
            status: status.with_context(|| format!("Failed to wait for {program}"))?,
            stdout: stdout.await.unwrap_or_default(),
            stderr: stderr.await.unwrap_or_default(),
        }),
        Err(_) => {
            if let Err(e) = child.kill().await {
                warn!("Failed to kill timed-out {}: {}", program, e);
            }
            stdout.abort();
            let printed = match tokio::time::timeout(KILLED_DRAIN, stderr).await {
                Ok(Ok(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                _ => String::new(),
            };
            Err(TimedOut(timeout_message(program, limit, &printed)).into())
        },
    }
}

/// The error of a command killed at the nix timeout.
#[derive(Debug)]
pub struct TimedOut(String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimedOut {}

/// Whether `error` is (or wraps) a [`nix_output`] timeout.
pub fn is_timeout(error: &anyhow::Error) -> bool {
    error.downcast_ref::<TimedOut>().is_some()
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

/// The error of a timed-out command. "timed out after N seconds" is what the
/// failure classifier recognizes as a timeout.
fn timeout_message(program: &str, limit: Duration, printed: &str) -> String {
    let printed = crate::text::tail(printed.trim_end(), 8000);
    let mut message = format!(
        "{program} timed out after {} seconds (build timeout) and was killed",
        limit.as_secs()
    );
    if !printed.is_empty() {
        message.push_str("; its last output:\n");
        message.push_str(printed);
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    #[tokio::test]
    async fn command_within_its_limit_returns_its_output() {
        let output = output_within(
            &mut sh("echo built; echo progress >&2; exit 3"),
            "nix-build",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "built\n");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "progress\n");
    }

    /// A hung command is killed at its limit; the error keeps what it
    /// printed and is classified as a timeout, whichever nix command it was.
    #[tokio::test]
    async fn hung_command_is_killed_at_its_limit() {
        for program in ["nix-build", "nix store prefetch-file", "nix-instantiate"] {
            let started = std::time::Instant::now();
            let error = output_within(
                &mut sh(
                    "echo \"copying path '/nix/store/x' from 'https://cache'\" >&2; exec sleep 60",
                ),
                program,
                Duration::from_millis(300),
            )
            .await
            .unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(20));
            assert!(is_timeout(&error), "{program}");
            let message = format!("{error:#}");
            assert!(
                message.starts_with(&format!("{program} timed out after 0 seconds")),
                "{message}"
            );
            assert!(message.contains("copying path '/nix/store/x'"), "{message}");

            let category =
                crate::failure_category::classify(&crate::failure_category::FailureInput {
                    log: &message,
                    phase: Some("build"),
                    attr_path: "hello",
                    ..Default::default()
                });
            assert_eq!(
                category.category,
                crate::failure_category::FailureCategory::Timeout,
                "{program}"
            );
        }
    }

    #[test]
    fn timeout_message_without_output() {
        assert_eq!(
            timeout_message("nix-build", Duration::from_secs(600), "  \n"),
            "nix-build timed out after 600 seconds (build timeout) and was killed"
        );
    }
}
