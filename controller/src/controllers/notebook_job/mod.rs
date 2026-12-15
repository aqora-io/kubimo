mod apply_job;
mod apply_owner_reference;
mod apply_status;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::prelude::*;
use kubimo::conditions::{
    NOTEBOOK_JOB_DELETED, NOTEBOOK_NOT_STARTED, NOTEBOOK_WORKSPACE_MISSING,
    NOTEBOOK_WORKSPACE_NOT_READY,
};
use kubimo::k8s_openapi::api::batch::v1::Job;
use kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kubimo::kube::runtime::{Controller, controller::Action, watcher};
use kubimo::{NotebookJob, Workspace, prelude::*};

use crate::backoff::default_error_policy;
use crate::context::Context;
use crate::controllers::lost_node::{LostNodeSweep, recheck_while_running, release_stranded_pods};
use crate::controllers::runner::is_workspace_ready;
use crate::error::ControllerResult;
use crate::reconciler::{ReconcileError, Reconciler, ReconcilerExt};

use apply_job::{AppliedJob, NOTEBOOK_JOB_LABEL};

/// How long after the NotebookJob's creation a missing Workspace may still
/// turn up: one applied alongside it can land a moment later.
const WORKSPACE_GRACE_SECS: i64 = 60;

/// The least a run's Job is given to finish in, however long it waited for
/// its Workspace (or `timeoutSecs` itself, if shorter): a Workspace Ready a
/// moment before the budget runs out still gets a real try.
const MIN_RUN_SECS: i64 = 60;

/// How often to look again at a Workspace that is missing or not Ready.
const WORKSPACE_RETRY: Duration = Duration::from_secs(5);

/// How often to look again at a Job of the run's name on its way out.
const STALE_JOB_RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct NotebookJobReconciler;

#[async_trait::async_trait]
impl Reconciler for NotebookJobReconciler {
    type Resource = NotebookJob;
    type Error = kubimo::Error;

    async fn apply(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
    ) -> Result<Action, Self::Error> {
        // A run happens once. Finished is final, even if its Job is later
        // deleted: the notebook may have had effects already.
        if notebook_job.is_finished() {
            return Ok(Action::await_change());
        }
        // A job-only workspace has no runner to release its pods from a lost
        // node, and a stranded pod pins this job's pod to that node too.
        let namespace = notebook_job.require_namespace()?;
        let sweep = release_stranded_pods(ctx, namespace, &notebook_job.spec.workspace).await;
        if sweep == LostNodeSweep::Released {
            return Ok(sweep.settle(Action::await_change()));
        }
        let action = self.apply_job_resources(ctx, notebook_job).await?;
        Ok(sweep.settle(action))
    }
}

/// Seconds since `since`, or `None` without one.
fn seconds_since(since: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Option<i64> {
    since.map(|since| (now - since).num_seconds())
}

fn created_at(notebook_job: &NotebookJob) -> Option<DateTime<Utc>> {
    notebook_job
        .metadata
        .creation_timestamp
        .as_ref()
        .and_then(apply_status::to_chrono)
}

/// When the NotebookJob starts waiting for its Workspace to be Ready: its
/// creation, or its `startAfter` if later.
fn wait_started_at(notebook_job: &NotebookJob) -> Option<DateTime<Utc>> {
    match (created_at(notebook_job), notebook_job.spec.start_after) {
        (Some(created), Some(start_after)) => Some(created.max(start_after)),
        (created, start_after) => created.or(start_after),
    }
}

/// The Job's `activeDeadlineSeconds`: what is left of `timeoutSecs` once the
/// NotebookJob has waited for its Workspace, so the whole run stays within
/// it; never less than [`MIN_RUN_SECS`] (or `timeoutSecs`, if shorter).
fn job_deadline_secs(notebook_job: &NotebookJob, now: DateTime<Utc>) -> i64 {
    let timeout = notebook_job.spec.timeout_secs();
    let waited = seconds_since(wait_started_at(notebook_job), now)
        .unwrap_or(0)
        .max(0);
    (timeout - waited).max(MIN_RUN_SECS.min(timeout))
}

/// Whether a run whose Job doesn't exist yet may start now.
#[derive(Debug)]
enum StartGate {
    /// The Workspace is Ready, with time left: create the Job.
    Start,
    /// The Workspace is not Ready yet, with time left: look again.
    Wait,
    /// `timeoutSecs` ran out before the run could start: fail it with this.
    Expired(Condition),
}

/// Whether to start a run whose Job doesn't exist yet: only within
/// `timeoutSecs` of [`wait_started_at`], even with its Workspace Ready (a
/// controller down past the deadline must not start the run late).
fn start_gate(notebook_job: &NotebookJob, workspace_ready: bool, now: DateTime<Utc>) -> StartGate {
    let timeout = notebook_job.spec.timeout_secs();
    let expired =
        seconds_since(wait_started_at(notebook_job), now).is_some_and(|waited| waited >= timeout);
    let generation = notebook_job.metadata.generation;
    match (workspace_ready, expired) {
        (true, false) => StartGate::Start,
        (false, false) => StartGate::Wait,
        (false, true) => StartGate::Expired(apply_status::failed(
            NOTEBOOK_WORKSPACE_NOT_READY,
            format!(
                "Workspace {:?} was not Ready within {timeout}s",
                notebook_job.spec.workspace,
            ),
            generation,
        )),
        (true, true) => StartGate::Expired(apply_status::failed(
            NOTEBOOK_NOT_STARTED,
            format!("The run was not started within {timeout}s"),
            generation,
        )),
    }
}

impl NotebookJobReconciler {
    async fn apply_job_resources(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
    ) -> Result<Action, kubimo::Error> {
        // Once the Job exists, the Workspace no longer gates the run: a
        // Workspace briefly not Ready (or gone) mid-run must neither fail it
        // nor keep its Job's outcome from the status.
        if let Some(applied) = self.get_job(ctx, notebook_job).await? {
            return self.settle_job(ctx, notebook_job, applied).await;
        }

        let namespace = notebook_job.require_namespace()?;
        let generation = notebook_job.metadata.generation;
        let now = Utc::now();
        let workspace = ctx
            .api_namespaced::<Workspace>(namespace)
            .get_opt(&notebook_job.spec.workspace)
            .await?;
        let Some(workspace) = workspace else {
            if seconds_since(created_at(notebook_job), now)
                .is_some_and(|age| age >= WORKSPACE_GRACE_SECS)
            {
                let condition = apply_status::failed(
                    NOTEBOOK_WORKSPACE_MISSING,
                    format!("Workspace {:?} not found", notebook_job.spec.workspace),
                    generation,
                );
                self.patch_failed(ctx, notebook_job, condition).await?;
                return Ok(Action::await_change());
            }
            return Ok(Action::requeue(WORKSPACE_RETRY));
        };

        // Before the readiness gate, so the NotebookJob is garbage-collected
        // even if the workspace never becomes ready.
        self.apply_owner_reference(ctx, notebook_job, &workspace)
            .await?;

        // Held back deliberately, as a CacheJob is: requeue until due. The
        // deadline lives in the spec, so it survives a controller restart.
        if let Some(start_after) = notebook_job.spec.start_after
            && let Ok(remaining) = (start_after - now).to_std()
        {
            return Ok(Action::requeue(remaining));
        }

        match start_gate(notebook_job, is_workspace_ready(&workspace), now) {
            StartGate::Start => {}
            StartGate::Wait => return Ok(Action::requeue(WORKSPACE_RETRY)),
            StartGate::Expired(condition) => {
                self.patch_failed(ctx, notebook_job, condition).await?;
                return Ok(Action::await_change());
            }
        }

        let deadline_secs = job_deadline_secs(notebook_job, now);
        let applied = self
            .create_job(ctx, notebook_job, &workspace, deadline_secs)
            .await?;
        self.settle_job(ctx, notebook_job, applied).await
    }

    /// Report what became of the run's Job.
    async fn settle_job(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        applied: AppliedJob,
    ) -> Result<Action, kubimo::Error> {
        let generation = notebook_job.metadata.generation;
        let job = match applied {
            AppliedJob::Job(job) => job,
            AppliedJob::Deleted => {
                let condition = apply_status::failed(
                    NOTEBOOK_JOB_DELETED,
                    format!(
                        "Job {} was deleted before it finished",
                        apply_job::job_name(notebook_job.name()?)
                    ),
                    generation,
                );
                self.patch_failed(ctx, notebook_job, condition).await?;
                return Ok(Action::await_change());
            }
            // Its deletion comes back through `.owns(jobs)` too; the requeue
            // is in case the watch misses it.
            AppliedJob::Stale => return Ok(Action::requeue(STALE_JOB_RETRY)),
            AppliedJob::Refused { reason, message } => {
                let condition = apply_status::failed(reason, message, generation);
                self.patch_failed(ctx, notebook_job, condition).await?;
                return Ok(Action::await_change());
            }
        };
        // Job status changes come back through `.owns(jobs)`; a pod's, while
        // the Job runs, through the recheck.
        self.apply_status(ctx, notebook_job, &job).await?;
        Ok(recheck_while_running(&job))
    }
}

#[allow(clippy::result_large_err)]
pub async fn run(
    ctx: Arc<Context>,
    shutdown_signal: impl Future<Output = ()> + Send + Sync + 'static,
) -> Result<
    impl Stream<Item = ControllerResult<NotebookJob, ReconcileError<kubimo::Error>>>,
    ReconcileError<kubimo::Error>,
> {
    let notebook_jobs = ctx.api_global::<NotebookJob>().kube().clone();
    let jobs = ctx.api_global::<Job>().kube().clone();
    Ok(Controller::new(notebook_jobs, Default::default())
        .owns(jobs, watcher::Config::default().labels(NOTEBOOK_JOB_LABEL))
        .graceful_shutdown_on(shutdown_signal)
        .run(
            NotebookJobReconciler.reconcile("controller").await?,
            default_error_policy,
            ctx,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubimo::NotebookJobSpec;
    use kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    fn notebook_job(start_after: Option<&str>) -> NotebookJob {
        let mut notebook_job = NotebookJob::new(
            "nj",
            NotebookJobSpec {
                start_after: start_after.map(|at| at.parse().unwrap()),
                ..Default::default()
            },
        );
        notebook_job.metadata.creation_timestamp =
            Some(Time("2026-09-24T12:00:00Z".parse().unwrap()));
        notebook_job
    }

    #[test]
    fn the_workspace_wait_starts_at_creation_or_start_after_whichever_is_later() {
        let at = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        assert_eq!(
            wait_started_at(&notebook_job(None)),
            at("2026-09-24T12:00:00Z")
        );
        assert_eq!(
            wait_started_at(&notebook_job(Some("2026-09-24T13:00:00Z"))),
            at("2026-09-24T13:00:00Z")
        );
        assert_eq!(
            wait_started_at(&notebook_job(Some("2026-09-24T11:00:00Z"))),
            at("2026-09-24T12:00:00Z")
        );
    }

    #[test]
    fn seconds_since_needs_a_start() {
        let now: DateTime<Utc> = "2026-09-24T12:01:00Z".parse().unwrap();
        assert_eq!(seconds_since(None, now), None);
        assert_eq!(
            seconds_since(Some("2026-09-24T12:00:00Z".parse().unwrap()), now),
            Some(60)
        );
    }
    #[test]
    fn the_job_gets_what_the_workspace_wait_left_of_the_timeout() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let mut nj = notebook_job(None);
        nj.spec.timeout_secs = Some(600);
        // Ready at once: the whole timeout.
        assert_eq!(job_deadline_secs(&nj, at("2026-09-24T12:00:00Z")), 600);
        // Ready after four minutes: what is left.
        assert_eq!(job_deadline_secs(&nj, at("2026-09-24T12:04:00Z")), 360);
        // Ready at the last moment: still a minute.
        assert_eq!(
            job_deadline_secs(&nj, at("2026-09-24T12:09:50Z")),
            MIN_RUN_SECS
        );
        // A timeout shorter than the floor is the floor.
        nj.spec.timeout_secs = Some(30);
        assert_eq!(job_deadline_secs(&nj, at("2026-09-24T12:00:29Z")), 30);
        // Held back by startAfter: the wait counts from then.
        let mut held = notebook_job(Some("2026-09-24T13:00:00Z"));
        held.spec.timeout_secs = Some(600);
        assert_eq!(job_deadline_secs(&held, at("2026-09-24T13:01:00Z")), 540);
    }

    #[test]
    fn a_run_starts_only_within_its_timeout_even_with_its_workspace_ready() {
        let at = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let mut nj = notebook_job(None);
        nj.spec.timeout_secs = Some(90);
        let reason = |gate: StartGate| match gate {
            StartGate::Expired(condition) => Some(condition.reason),
            StartGate::Start | StartGate::Wait => None,
        };
        // Within the timeout: start when Ready, else wait.
        let within = at("2026-09-24T12:01:29Z");
        assert!(matches!(start_gate(&nj, true, within), StartGate::Start));
        assert!(matches!(start_gate(&nj, false, within), StartGate::Wait));
        // Past it (a controller down meanwhile): never a Job, Ready or not.
        let past = at("2026-09-24T12:01:30Z");
        assert_eq!(
            reason(start_gate(&nj, true, past)).as_deref(),
            Some(NOTEBOOK_NOT_STARTED)
        );
        assert_eq!(
            reason(start_gate(&nj, false, past)).as_deref(),
            Some(NOTEBOOK_WORKSPACE_NOT_READY)
        );
        // Held back by startAfter: the timeout counts from then.
        let mut held = notebook_job(Some("2026-09-24T13:00:00Z"));
        held.spec.timeout_secs = Some(90);
        assert!(matches!(
            start_gate(&held, true, at("2026-09-24T13:01:00Z")),
            StartGate::Start
        ));
    }
}
