mod apply_job;
mod apply_owner_reference;
mod apply_status;

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::prelude::*;
use kubimo::conditions::{
    NOTEBOOK_JOB_DELETED, NOTEBOOK_WORKSPACE_MISSING, NOTEBOOK_WORKSPACE_NOT_READY,
};
use kubimo::k8s_openapi::api::batch::v1::Job;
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

/// How often to look again at a Workspace that is missing or not Ready.
const WORKSPACE_RETRY: Duration = Duration::from_secs(5);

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

impl NotebookJobReconciler {
    async fn apply_job_resources(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
    ) -> Result<Action, kubimo::Error> {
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

        if !is_workspace_ready(&workspace) {
            if seconds_since(wait_started_at(notebook_job), now)
                .is_some_and(|waited| waited >= notebook_job.spec.timeout_secs())
            {
                let condition = apply_status::failed(
                    NOTEBOOK_WORKSPACE_NOT_READY,
                    format!(
                        "Workspace {:?} was not Ready within {}s",
                        notebook_job.spec.workspace,
                        notebook_job.spec.timeout_secs()
                    ),
                    generation,
                );
                self.patch_failed(ctx, notebook_job, condition).await?;
                return Ok(Action::await_change());
            }
            return Ok(Action::requeue(WORKSPACE_RETRY));
        }

        let job = match self.apply_job(ctx, notebook_job, &workspace).await? {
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
}
