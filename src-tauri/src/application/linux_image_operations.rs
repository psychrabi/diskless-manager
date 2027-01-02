//! Running and recently finished Linux ISO checks and image builds.

use crate::infrastructure::linux_image_progress::LinuxImageStep;
use chrono::Utc;
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};
use uuid::Uuid;

/// How many finished operations are kept for the status endpoint.
const MAX_FINISHED: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Check,
    Build,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Running,
    Completed,
    Failed,
}

/// What administrators see of an operation. It never holds account settings.
#[derive(Debug, Clone, Serialize)]
pub struct LinuxImageOperation {
    pub id: Uuid,
    pub kind: OperationKind,
    /// The requested image name; absent for a check.
    pub image_name: Option<String>,
    pub state: OperationState,
    pub step: LinuxImageStep,
    /// Present only while the share of finished work in `step` is known.
    pub percent: Option<u8>,
    pub error: Option<String>,
    pub started_at: String,
    /// Measured here so that a browser with a wrong clock shows it correctly.
    pub elapsed_seconds: u64,
}

struct Entry {
    operation: LinuxImageOperation,
    started: Instant,
}

/// In-process state, like the work it describes: a server restart ends both.
#[derive(Clone, Default)]
pub struct LinuxImageOperations {
    entries: Arc<Mutex<VecDeque<Entry>>>,
}

impl LinuxImageOperations {
    /// Newest first.
    pub fn list(&self) -> Vec<LinuxImageOperation> {
        self.lock()
            .iter()
            .rev()
            .map(|entry| {
                let mut operation = entry.operation.clone();
                if operation.state == OperationState::Running {
                    operation.elapsed_seconds = entry.started.elapsed().as_secs();
                }
                operation
            })
            .collect()
    }

    /// Register an operation, or return `None` if its ID is already in use.
    pub fn begin(
        &self,
        id: Uuid,
        kind: OperationKind,
        image_name: Option<String>,
    ) -> Option<RunningOperation> {
        let mut entries = self.lock();
        if entries.iter().any(|entry| entry.operation.id == id) {
            return None;
        }
        entries.push_back(Entry {
            operation: LinuxImageOperation {
                id,
                kind,
                image_name,
                state: OperationState::Running,
                step: match kind {
                    OperationKind::Check => LinuxImageStep::VerifyingIso,
                    OperationKind::Build => LinuxImageStep::WaitingForBuild,
                },
                percent: None,
                error: None,
                started_at: Utc::now().to_rfc3339(),
                elapsed_seconds: 0,
            },
            started: Instant::now(),
        });
        Some(RunningOperation {
            reporter: ProgressReporter {
                operations: self.clone(),
                id,
            },
        })
    }

    fn finish(&self, id: Uuid, state: OperationState, error: Option<String>) {
        let mut entries = self.lock();
        let Some(entry) = entries.iter_mut().find(|entry| {
            entry.operation.id == id && entry.operation.state == OperationState::Running
        }) else {
            return;
        };
        entry.operation.state = state;
        entry.operation.error = error;
        entry.operation.elapsed_seconds = entry.started.elapsed().as_secs();
        let finished = |entry: &Entry| entry.operation.state != OperationState::Running;
        while entries.iter().filter(|entry| finished(entry)).count() > MAX_FINISHED {
            // The page promises the outcome of the last build, however many
            // ISOs were checked since.
            let last_build = entries
                .iter()
                .rposition(|entry| finished(entry) && entry.operation.kind == OperationKind::Build);
            let Some(oldest) = (0..entries.len())
                .find(|index| finished(&entries[*index]) && Some(*index) != last_build)
            else {
                break;
            };
            entries.remove(oldest);
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<Entry>> {
        // Every change leaves the list consistent, so a panic elsewhere must
        // not turn each status request into an error.
        self.entries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

/// Updates the step of one operation from any task or thread.
#[derive(Clone)]
pub struct ProgressReporter {
    operations: LinuxImageOperations,
    id: Uuid,
}

impl ProgressReporter {
    /// Move forward. An earlier step or a smaller percentage is ignored.
    pub fn report(&self, step: LinuxImageStep, percent: Option<u8>) {
        let mut entries = self.operations.lock();
        let Some(Entry { operation, .. }) = entries
            .iter_mut()
            .find(|entry| entry.operation.id == self.id)
        else {
            return;
        };
        if operation.state != OperationState::Running || step < operation.step {
            return;
        }
        if step > operation.step {
            operation.step = step;
            operation.percent = percent;
        } else {
            operation.percent = operation.percent.max(percent);
        }
    }
}

/// Owned by the work itself. Dropping it without an outcome, for example when
/// the task panics, marks the operation failed instead of running forever.
pub struct RunningOperation {
    reporter: ProgressReporter,
}

impl RunningOperation {
    pub fn reporter(&self) -> ProgressReporter {
        self.reporter.clone()
    }

    pub fn finish(self, error: Option<String>) {
        let state = match error {
            Some(_) => OperationState::Failed,
            None => OperationState::Completed,
        };
        self.reporter
            .operations
            .finish(self.reporter.id, state, error);
    }
}

impl Drop for RunningOperation {
    fn drop(&mut self) {
        self.reporter.operations.finish(
            self.reporter.id,
            OperationState::Failed,
            Some("The operation stopped unexpectedly".into()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(operations: &LinuxImageOperations) -> RunningOperation {
        operations
            .begin(Uuid::new_v4(), OperationKind::Build, Some("lab".into()))
            .unwrap()
    }

    #[test]
    fn progress_never_moves_backwards() {
        let operations = LinuxImageOperations::default();
        let running = build(&operations);
        let reporter = running.reporter();
        let current = || {
            let operation = operations.list().remove(0);
            (operation.step, operation.percent)
        };
        reporter.report(LinuxImageStep::CopyingFiles, None);
        assert_eq!(current(), (LinuxImageStep::CopyingFiles, None));
        reporter.report(LinuxImageStep::CopyingFiles, Some(40));
        reporter.report(LinuxImageStep::CopyingFiles, Some(12));
        reporter.report(LinuxImageStep::CopyingFiles, None);
        reporter.report(LinuxImageStep::PreparingDisk, Some(99));
        assert_eq!(current(), (LinuxImageStep::CopyingFiles, Some(40)));
        reporter.report(LinuxImageStep::InstallingPackages, None);
        assert_eq!(current(), (LinuxImageStep::InstallingPackages, None));
    }

    #[test]
    fn outcomes_are_final_and_abandoned_work_is_failed() {
        let operations = LinuxImageOperations::default();
        let succeeded = build(&operations);
        let reporter = succeeded.reporter();
        succeeded.finish(None);
        reporter.report(LinuxImageStep::PublishingImage, None);
        build(&operations).finish(Some("disk is full".into()));
        drop(build(&operations));

        let list = operations.list();
        let outcome = |index: usize| (list[index].state, list[index].error.as_deref());
        assert_eq!(
            outcome(0),
            (
                OperationState::Failed,
                Some("The operation stopped unexpectedly")
            )
        );
        assert_eq!(outcome(1), (OperationState::Failed, Some("disk is full")));
        assert_eq!(outcome(2), (OperationState::Completed, None));
        assert_eq!(list[2].step, LinuxImageStep::WaitingForBuild);
    }

    #[test]
    fn iso_checks_do_not_push_out_the_last_build() {
        let operations = LinuxImageOperations::default();
        build(&operations).finish(None);
        build(&operations).finish(Some("disk is full".into()));
        for _ in 0..MAX_FINISHED + 5 {
            let check = operations.begin(Uuid::new_v4(), OperationKind::Check, None);
            check.unwrap().finish(None);
        }
        let list = operations.list();
        assert_eq!(list.len(), MAX_FINISHED);
        assert_eq!(list.last().unwrap().error.as_deref(), Some("disk is full"));
    }

    #[test]
    fn an_id_is_used_once_and_only_finished_operations_are_dropped() {
        let operations = LinuxImageOperations::default();
        let id = Uuid::new_v4();
        let _running = operations.begin(id, OperationKind::Check, None).unwrap();
        assert!(operations.begin(id, OperationKind::Build, None).is_none());
        for _ in 0..MAX_FINISHED + 5 {
            build(&operations).finish(None);
        }
        let list = operations.list();
        assert_eq!(list.len(), MAX_FINISHED + 1);
        assert_eq!(list.last().unwrap().id, id);
    }
}
