mod attrs;
mod branch_git;
mod checker;
pub(crate) mod claude_fix;
mod config;
mod group_update;
mod grouping;
pub mod preservation;
mod release_assets;
mod types;
pub(crate) mod updater;

pub use branch_git::PendingUndo;
pub(crate) use claude_fix::warn_if_claude_unavailable;
#[cfg(test)]
pub(crate) use config::JobExecutor;
pub use config::{
    JobDone, RunConfig, UpdaterServiceConfig, UpdaterStats, shutdown_signal,
    warn_if_branch_concurrency_ignored,
};
pub use grouping::{group_jobs, resolve_declarations};
#[cfg(test)]
pub(crate) use types::UpdateResult;
pub use types::{JobKey, UpdateJob, UpdateRequest};
