//! Watch's update queue: the updater service and its sessions, separate from
//! poll cycles.
//!
//! A poll cycle only finds new releases. It hands each update to the queue
//! ([`QueueHandle::submit`]) and ends once its sweep is done, however long the
//! updates take: one slow build (a cache miss rebuilding gfortran) used to
//! hold its cycle open, and with it every later poll and the periodic
//! re-index, for as long as the build ran.
//!
//! - **One updater service at a time.** The queue starts an updater service
//!   (`run_service`) and its update session when a job arrives while it is
//!   idle, and closes both when the service has gone through everything and
//!   no cycle that submitted to it is still sweeping. A session therefore
//!   spans every cycle that fed it while it was busy (the session's
//!   `packages_evaluated`/`packages_backoff` are those cycles' totals), and
//!   the concurrency limit (one update at a time in branch mode) holds across
//!   cycles.
//! - **No package twice.** A job whose package (or group) is queued or being
//!   updated is turned away ([`Submitted::Running`]); a later poll dispatches
//!   it again if it is still due once the running one finished.
//! - **Outcomes go back to their cycle.** Each finished job's updated/failed
//!   counts are added to the `watch_cycles` row that dispatched it.
//! - **Shutdown** (the watch loop's stop signal) aborts the service and the
//!   updates in flight, undoes a branch-mode update and closes the session as
//!   `cancelled`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::commands::run::{JobDone, JobKey, UpdateJob, UpdaterServiceConfig, UpdaterStats};
use crate::database::{Database, SessionMode, SessionStatus};

/// How long a signal waits for aborted updates to stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// A poll cycle submitting updates: a token unique within the process (also
/// when the cycle's row could not be recorded) and its `watch_cycles` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CycleRef {
    pub token: u64,
    pub id: Option<i64>,
}

/// What became of a submitted job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    /// Queued in this update session.
    Queued { session_id: String },
    /// The package (or group) is already queued or being updated.
    Running(JobKey),
    /// The queue cannot take updates (no session, service gone).
    Failed(String),
}

enum Command {
    Submit {
        cycle: CycleRef,
        job: UpdateJob,
        reply: oneshot::Sender<Submitted>,
    },
    CycleDone {
        cycle: CycleRef,
        observed: usize,
        backoff: usize,
    },
}

/// Submits updates to the queue; cheap to clone.
#[derive(Clone)]
pub struct QueueHandle {
    tx: mpsc::UnboundedSender<Command>,
}

impl QueueHandle {
    /// Queue a job for `cycle`.
    pub async fn submit(&self, cycle: CycleRef, job: UpdateJob) -> Submitted {
        let (reply, answer) = oneshot::channel();
        if self.tx.send(Command::Submit { cycle, job, reply }).is_err() {
            return Submitted::Failed("the update queue has stopped".to_owned());
        }
        answer
            .await
            .unwrap_or_else(|_| Submitted::Failed("the update queue has stopped".to_owned()))
    }

    /// `cycle` has submitted everything; its sweep totals count towards the
    /// session its updates joined (if any). Until then that session stays
    /// open even when its service is idle.
    pub fn cycle_done(&self, cycle: CycleRef, observed: usize, backoff: usize) {
        let _ = self.tx.send(Command::CycleDone {
            cycle,
            observed,
            backoff,
        });
    }
}

/// The update queue's task. Dropping every [`QueueHandle`] and awaiting
/// [`UpdateQueue::close`] lets the queued updates finish; the stop signal
/// cancels them.
pub struct UpdateQueue {
    handle: QueueHandle,
    task: JoinHandle<()>,
}

impl UpdateQueue {
    /// Start the queue. Sessions are created with `session_config` as their
    /// config JSON, and run `updater_config` (with their session id).
    pub fn spawn(
        db: Database,
        updater_config: UpdaterServiceConfig,
        session_config: serde_json::Value,
        stop: watch::Receiver<bool>,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let queue = Queue {
            db,
            updater_config,
            session_config,
            done_tx,
            session: None,
            running: HashMap::new(),
        };
        let task = tokio::spawn(queue.run(rx, done_rx, stop));
        Self {
            handle: QueueHandle { tx },
            task,
        }
    }

    pub fn handle(&self) -> QueueHandle {
        self.handle.clone()
    }

    /// Wait for the queue to stop: on the stop signal (cancelling its
    /// updates), or once every handle is gone and the queued updates have
    /// finished.
    pub async fn close(self) {
        drop(self.handle);
        if let Err(e) = self.task.await {
            warn!("Update queue task failed: {}", e);
        }
    }
}

/// An update session and its updater service.
struct Session {
    id: String,
    tx: mpsc::UnboundedSender<UpdateJob>,
    service: JoinHandle<UpdaterStats>,
    /// Cycles that submitted to this session and are still sweeping.
    open_cycles: HashSet<u64>,
    /// Sweep totals of the cycles that submitted to it.
    observed: usize,
    backoff: usize,
    /// The service's channel closed early: the session ends `failed`.
    broken: bool,
}

struct Queue {
    db: Database,
    updater_config: UpdaterServiceConfig,
    session_config: serde_json::Value,
    done_tx: mpsc::UnboundedSender<JobDone>,
    session: Option<Session>,
    /// Queued or running jobs, with the cycle that dispatched each.
    running: HashMap<JobKey, Option<i64>>,
}

/// Resolves when the session's service task ends (never without a session).
async fn service_ended(
    session: &mut Option<Session>,
) -> Result<UpdaterStats, tokio::task::JoinError> {
    match session {
        Some(s) => (&mut s.service).await,
        None => std::future::pending().await,
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

impl Queue {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut done: mpsc::UnboundedReceiver<JobDone>,
        mut stop: watch::Receiver<bool>,
    ) {
        let mut accepting = true;
        loop {
            if !accepting && self.running.is_empty() {
                break;
            }
            tokio::select! {
                biased;
                () = stopped(&mut stop) => {
                    self.cancel().await;
                    return;
                },
                Some(job) = done.recv() => self.finished(job).await,
                command = commands.recv(), if accepting => match command {
                    Some(Command::Submit { cycle, job, reply }) => {
                        let _ = reply.send(self.submit(cycle, job).await);
                    },
                    Some(Command::CycleDone { cycle, observed, backoff }) => {
                        self.cycle_done(cycle, observed, backoff).await;
                    },
                    None => {
                        accepting = false;
                        if let Some(s) = self.session.as_mut() {
                            s.open_cycles.clear();
                        }
                    },
                },
                ended = service_ended(&mut self.session) => self.service_ended(ended).await,
            }
            self.close_if_idle().await;
        }
        self.close_if_idle().await;
    }

    async fn submit(&mut self, cycle: CycleRef, job: UpdateJob) -> Submitted {
        let key = job.key();
        if self.running.contains_key(&key) {
            return Submitted::Running(key);
        }
        // A package that joined a group since its own update was queued.
        if let Some(member) = job
            .requests()
            .iter()
            .map(|req| UpdateJob::Single(req.clone()).key())
            .find(|k| self.running.contains_key(k))
        {
            return Submitted::Running(member);
        }
        if self.session.is_none() {
            match self.open_session().await {
                Ok(session) => self.session = Some(session),
                Err(e) => {
                    return Submitted::Failed(format!("failed to start update session: {e:#}"));
                },
            }
        }
        let Some(session) = self.session.as_mut() else {
            return Submitted::Failed("no update session".to_owned());
        };
        if session.tx.send(job).is_err() {
            session.broken = true;
            return Submitted::Failed("updater channel closed".to_owned());
        }
        session.open_cycles.insert(cycle.token);
        self.running.insert(key, cycle.id);
        Submitted::Queued {
            session_id: session.id.clone(),
        }
    }

    async fn open_session(&self) -> anyhow::Result<Session> {
        let id = self
            .db
            .create_session(SessionMode::Watch, Some(self.session_config.to_string()))
            .await?;
        let mut config = self.updater_config.clone();
        config.session_id = id.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let db = self.db.clone();
        let done = self.done_tx.clone();
        let service =
            tokio::spawn(async move { config.run_service_reporting(rx, db, Some(done)).await });
        debug!("Started update session {}", id);
        Ok(Session {
            id,
            tx,
            service,
            open_cycles: HashSet::new(),
            observed: 0,
            backoff: 0,
            broken: false,
        })
    }

    async fn cycle_done(&mut self, cycle: CycleRef, observed: usize, backoff: usize) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if !session.open_cycles.remove(&cycle.token) {
            return;
        }
        session.observed += observed;
        session.backoff += backoff;
        if let Err(e) = self
            .db
            .set_session_progress(&session.id, session.observed, session.backoff)
            .await
        {
            warn!(
                "Failed to record the totals of session {}: {:#}",
                session.id, e
            );
        }
    }

    /// A job finished: free its key and count its outcome for its cycle.
    async fn finished(&mut self, job: JobDone) {
        let Some(cycle_id) = self.running.remove(&job.key) else {
            return;
        };
        let Some(id) = cycle_id else { return };
        let updated = job.outcome.updated + job.outcome.dry_run;
        if let Err(e) = self
            .db
            .add_watch_cycle_outcomes(id, updated, job.outcome.failed)
            .await
        {
            warn!("Failed to count the outcome of {}: {:#}", job.key, e);
        }
    }

    /// The service task ended while the session was open: it panicked (it
    /// only returns once its channel is closed, which `close_if_idle` does
    /// after taking the session). Its jobs will not report back.
    async fn service_ended(&mut self, ended: Result<UpdaterStats, tokio::task::JoinError>) {
        let Some(session) = self.session.take() else {
            return;
        };
        if let Err(e) = &ended {
            warn!("Updater service panicked: {}", e);
        }
        self.running.clear();
        self.finalize(
            &session.id,
            session.observed,
            session.backoff,
            watch_session_status(true),
        )
        .await;
    }

    /// Close the session once its service has nothing left to do and no
    /// cycle that submitted to it is still sweeping.
    async fn close_if_idle(&mut self) {
        let idle = self
            .session
            .as_ref()
            .is_some_and(|s| s.open_cycles.is_empty() && self.running.is_empty());
        if !idle {
            return;
        }
        let Some(session) = self.session.take() else {
            return;
        };
        drop(session.tx);
        let joined = session.service.await;
        let failed = joined.is_err() || session.broken;
        match joined {
            Ok(stats) => info!(
                "Update session {} finished: {} updated, {} failed, {} skipped",
                session.id,
                stats.updated + stats.dry_run,
                stats.failed,
                stats.skipped
            ),
            Err(e) => warn!("Updater service panicked: {}", e),
        }
        self.finalize(
            &session.id,
            session.observed,
            session.backoff,
            watch_session_status(failed),
        )
        .await;
    }

    async fn finalize(&self, id: &str, observed: usize, backoff: usize, status: SessionStatus) {
        if let Err(e) = self
            .db
            .finalize_session(id, status, observed, backoff)
            .await
        {
            warn!("Failed to close update session {}: {:#}", id, e);
        }
    }

    /// Stop on a shutdown signal: abort the service (dropping its `JoinSet`
    /// aborts every update task), wait briefly for the updates to stop, undo
    /// an aborted branch-mode update and close the session as `cancelled`.
    async fn cancel(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        drop(session.tx);
        session.service.abort();
        if tokio::time::timeout(SHUTDOWN_GRACE, session.service)
            .await
            .is_err()
        {
            warn!("Some update tasks did not stop within {:?}", SHUTDOWN_GRACE);
        }
        self.updater_config.pending_undo.undo_aborted().await;
        if let Err(e) = self
            .db
            .close_session(&session.id, SessionStatus::Cancelled)
            .await
        {
            warn!(
                "Failed to close interrupted session {}: {:#}",
                session.id, e
            );
        }
        self.running.clear();
    }
}

/// Final status of an update session whose service stopped on its own. Like
/// `run` (`run_session_status` in `commands/run/config.rs`), it describes the
/// service, not its updates: failed updates are counted in `packages_failed`
/// (with thousands of packages watched, some update fails in most sessions),
/// and the session is `completed` whatever that count. It is `failed` only
/// when the service broke (it panicked, or its channel closed early). A
/// shutdown signal closes it as `cancelled` instead.
pub(super) fn watch_session_status(service_failed: bool) -> SessionStatus {
    if service_failed {
        SessionStatus::Failed
    } else {
        SessionStatus::Completed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_session_status_is_about_the_service() {
        assert_eq!(watch_session_status(false), SessionStatus::Completed);
        assert_eq!(watch_session_status(true), SessionStatus::Failed);
    }
}
