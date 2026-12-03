use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use kubimo::conditions::{
    NOTEBOOK_COMPLETED, NOTEBOOK_CONTAINER_CONFIG_ERROR, NOTEBOOK_DEADLINE_EXCEEDED,
    NOTEBOOK_ENVIRONMENT_FAILED, NOTEBOOK_ERROR, NOTEBOOK_FAILED, NOTEBOOK_IMAGE_PULL_FAILED,
    NOTEBOOK_NOT_FOUND, NOTEBOOK_OOM_KILLED, NOTEBOOK_SUCCEEDED,
};
use kubimo::k8s_openapi::api::batch::v1::{Job, JobCondition};
use kubimo::k8s_openapi::api::core::v1::Pod;
use kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use kubimo::k8s_openapi::jiff::Timestamp;
use kubimo::kube::api::DeleteParams;
use kubimo::{FilterParams, NotebookJob, NotebookJobStatus, prelude::*};

use crate::context::Context;

use super::NotebookJobReconciler;
use super::apply_job::{EXIT_ENVIRONMENT, EXIT_KILLED, EXIT_NOT_FOUND, NOTEBOOK_CONTAINER};

/// How much of a failure's message the condition carries: what
/// `kubimo_exec.py` writes at most, so its summary arrives whole; a log tail
/// (`FallbackToLogsOnError`) or a Kubernetes message is cut there too.
pub(super) const MAX_MESSAGE_LEN: usize = 2048;

/// How long a pod may wait on its image before the run fails, rather than at
/// its deadline: a registry hiccup recovers within it, a wrong image never.
const IMAGE_PULL_GRACE_SECS: i64 = 300;

/// How long a pod may wait on its container's configuration (an `envFrom`
/// Secret that does not exist, say): one applied alongside the NotebookJob
/// can land a moment later.
const CONFIG_GRACE_SECS: i64 = 60;

const IMAGE_PULL_REASONS: &[&str] = &[
    "ErrImagePull",
    "ImagePullBackOff",
    "InvalidImageName",
    "ErrImageNeverPull",
];
const CONFIG_REASONS: &[&str] = &["CreateContainerConfigError", "CreateContainerError"];

/// The Job's `Complete` or `Failed` condition. `None` while the Job is still
/// pending or running — including the `SuccessCriteriaMet` / `FailureTarget`
/// conditions a Job sets just before it terminates.
fn job_outcome(job: &Job) -> Option<&JobCondition> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|condition| {
            condition.status == "True"
                && (condition.type_ == "Complete" || condition.type_ == "Failed")
        })
}

/// Why the notebook container cannot start, with the grace it gets: an image
/// that does not pull, or a configuration kubelet refuses.
fn waiting_cause(pod: &Pod) -> Option<(&'static str, String, i64)> {
    let status = pod.status.as_ref()?;
    status
        .container_statuses
        .iter()
        .flatten()
        .find_map(|container| {
            let waiting = container.state.as_ref()?.waiting.as_ref()?;
            let reason = waiting.reason.as_deref()?;
            let (ours, grace) = if IMAGE_PULL_REASONS.contains(&reason) {
                (NOTEBOOK_IMAGE_PULL_FAILED, IMAGE_PULL_GRACE_SECS)
            } else if CONFIG_REASONS.contains(&reason) {
                (NOTEBOOK_CONTAINER_CONFIG_ERROR, CONFIG_GRACE_SECS)
            } else {
                return None;
            };
            let message = waiting
                .message
                .clone()
                .filter(|message| !message.trim().is_empty())
                .unwrap_or_else(|| reason.to_string());
            Some((ours, message, grace))
        })
}

/// Why the run's pod failed: the notebook container's exit, read through
/// `kubimo_exec.py`'s exit statuses, with its termination message; or why it
/// never started; or else the pod's own status, as when it was evicted.
pub(super) fn failure_cause(pod: &Pod) -> Option<(String, String)> {
    let status = pod.status.as_ref()?;
    for container in status.container_statuses.iter().flatten() {
        if container.name != NOTEBOOK_CONTAINER {
            continue;
        }
        let Some(terminated) = container
            .state
            .as_ref()
            .and_then(|state| state.terminated.as_ref())
        else {
            continue;
        };
        let exit_code = terminated.exit_code;
        if exit_code == 0 {
            continue;
        }
        let message = terminated.message.as_deref().unwrap_or_default().trim();
        let oom = terminated.reason.as_deref() == Some("OOMKilled") || exit_code == EXIT_KILLED;
        let reason = if oom {
            NOTEBOOK_OOM_KILLED
        } else if exit_code == EXIT_NOT_FOUND {
            NOTEBOOK_NOT_FOUND
        } else if exit_code == EXIT_ENVIRONMENT {
            NOTEBOOK_ENVIRONMENT_FAILED
        } else {
            NOTEBOOK_ERROR
        };
        let message = match message {
            "" if oom => "the run was killed for exceeding its memory limit".to_string(),
            "" => format!("the run exited with code {exit_code}"),
            message => message.to_string(),
        };
        return Some((reason.to_string(), message));
    }
    if let Some((reason, message, _)) = waiting_cause(pod) {
        return Some((reason.to_string(), message));
    }
    let message = status
        .message
        .as_deref()
        .filter(|message| !message.is_empty())?;
    let reason = status
        .reason
        .as_deref()
        .filter(|reason| !reason.is_empty())?;
    Some((reason.to_string(), message.to_string()))
}

/// The Job's terminal condition, as the NotebookJob reports it. `None` while
/// the Job is still pending or running.
pub(super) fn terminal_condition(
    job: &Job,
    pod: Option<&Pod>,
    generation: Option<i64>,
) -> Option<Condition> {
    let condition = job_outcome(job)?;
    let job_reason = condition.reason.clone().filter(|reason| !reason.is_empty());
    let job_message = || condition.message.clone().unwrap_or_default();
    let (type_, reason, message) = if condition.type_ == "Complete" {
        (
            NOTEBOOK_SUCCEEDED,
            NOTEBOOK_COMPLETED.to_string(),
            job_message(),
        )
    } else if job_reason.as_deref() == Some(NOTEBOOK_DEADLINE_EXCEEDED) {
        // The deadline killed the pod, so its exit says nothing; unless it
        // never started, which is the better answer.
        match pod.and_then(waiting_cause) {
            Some((reason, message, _)) => (NOTEBOOK_FAILED, reason.to_string(), message),
            None => (
                NOTEBOOK_FAILED,
                NOTEBOOK_DEADLINE_EXCEEDED.to_string(),
                job_message(),
            ),
        }
    } else {
        let (reason, message) = pod.and_then(failure_cause).unwrap_or_else(|| {
            (
                job_reason.unwrap_or_else(|| condition.type_.clone()),
                job_message(),
            )
        });
        (NOTEBOOK_FAILED, reason, message)
    };
    Some(Condition {
        type_: type_.into(),
        status: "True".into(),
        reason,
        message: truncated(message),
        // The Job's own time, so repeating the write changes nothing.
        last_transition_time: condition
            .last_transition_time
            .clone()
            .unwrap_or_else(|| Time(Timestamp::now())),
        observed_generation: generation,
    })
}

/// A run whose pod has waited longer than its grace on something that will
/// not resolve itself: it fails now rather than at its deadline.
pub(super) fn stuck_condition(
    pod: &Pod,
    now: Timestamp,
    generation: Option<i64>,
) -> Option<Condition> {
    let (reason, message, grace) = waiting_cause(pod)?;
    let created = pod.metadata.creation_timestamp.as_ref()?.0;
    if now.as_second() - created.as_second() < grace {
        return None;
    }
    Some(failed(reason, message, generation))
}

/// A failure the controller decides, not the Job.
pub(super) fn failed(reason: &str, message: String, generation: Option<i64>) -> Condition {
    Condition {
        type_: NOTEBOOK_FAILED.into(),
        status: "True".into(),
        reason: reason.into(),
        message: truncated(message),
        last_transition_time: Time(Timestamp::now()),
        observed_generation: generation,
    }
}

fn truncated(message: String) -> String {
    let mut message = message.trim().to_string();
    if message.len() > MAX_MESSAGE_LEN {
        let mut end = MAX_MESSAGE_LEN;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push('…');
    }
    message
}

pub(super) fn to_chrono(time: &Time) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(time.0.as_second(), time.0.subsec_nanosecond() as u32)
}

/// The status a Job gives its NotebookJob: its name and start, and its
/// outcome once it has one.
pub(super) fn job_status(
    notebook_job: &NotebookJob,
    job: &Job,
    condition: Option<Condition>,
) -> NotebookJobStatus {
    let completion_time = condition
        .as_ref()
        .and_then(|condition| to_chrono(&condition.last_transition_time));
    NotebookJobStatus {
        conditions: condition.map(|condition| vec![condition]),
        job_name: job.metadata.name.clone(),
        start_time: job
            .status
            .as_ref()
            .and_then(|status| status.start_time.as_ref())
            .and_then(to_chrono),
        completion_time,
    }
    .or_previous(notebook_job)
}

trait OrPrevious {
    fn or_previous(self, notebook_job: &NotebookJob) -> Self;
}

impl OrPrevious for NotebookJobStatus {
    /// Keeps what an earlier write recorded and this one does not know.
    fn or_previous(self, notebook_job: &NotebookJob) -> Self {
        let previous = notebook_job.status.clone().unwrap_or_default();
        NotebookJobStatus {
            conditions: self.conditions.or(previous.conditions),
            job_name: self.job_name.or(previous.job_name),
            start_time: self.start_time.or(previous.start_time),
            completion_time: self.completion_time.or(previous.completion_time),
        }
    }
}

impl NotebookJobReconciler {
    /// Report the Job's progress and outcome; fail a run stuck on its pod
    /// (and delete its Job, which would otherwise hold on to its deadline).
    pub(super) async fn apply_status(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        job: &Job,
    ) -> Result<(), kubimo::Error> {
        let generation = notebook_job.metadata.generation;
        let outcome = job_outcome(job);
        // A success needs no pod; anything else may, for its cause.
        let pod = if outcome.is_some_and(|condition| condition.type_ == "Complete") {
            None
        } else {
            self.latest_pod(ctx, job).await?
        };
        let mut condition = terminal_condition(job, pod.as_ref(), generation);
        let mut stuck = false;
        if outcome.is_none()
            && let Some(pod) = pod.as_ref()
        {
            condition = stuck_condition(pod, Timestamp::now(), generation);
            stuck = condition.is_some();
        }
        let status = job_status(notebook_job, job, condition);
        if notebook_job.status.as_ref() != Some(&status) {
            self.patch_status(ctx, notebook_job, status).await?;
        }
        if stuck && let Some(name) = job.metadata.name.as_deref() {
            let namespace = notebook_job.require_namespace()?;
            // Background: the default for a Job orphans its pods.
            match ctx
                .api_namespaced::<Job>(namespace)
                .kube()
                .delete(name, &DeleteParams::background())
                .await
            {
                Ok(_) => {}
                Err(kubimo::kube::Error::Api(status)) if status.code == 404 => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    /// Record a failure the controller decided, keeping what the status
    /// already says about the Job.
    pub(super) async fn patch_failed(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        condition: Condition,
    ) -> Result<(), kubimo::Error> {
        let completion_time = to_chrono(&condition.last_transition_time);
        let status = NotebookJobStatus {
            conditions: Some(vec![condition]),
            completion_time,
            ..Default::default()
        }
        .or_previous(notebook_job);
        self.patch_status(ctx, notebook_job, status).await
    }

    async fn patch_status(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        status: NotebookJobStatus,
    ) -> Result<(), kubimo::Error> {
        let namespace = notebook_job.require_namespace()?;
        let mut notebook_job = notebook_job.clone();
        notebook_job.status = Some(status);
        ctx.api_namespaced::<NotebookJob>(namespace)
            .patch_status(&notebook_job)
            .await?;
        Ok(())
    }

    /// The Job's most recent pod: its last attempt.
    async fn latest_pod(&self, ctx: &Context, job: &Job) -> Result<Option<Pod>, kubimo::Error> {
        let (Some(namespace), Some(uid)) = (
            job.metadata.namespace.as_deref(),
            job.metadata.uid.as_deref(),
        ) else {
            return Ok(None);
        };
        let params = FilterParams::new().with_labels(("batch.kubernetes.io/controller-uid", uid));
        let pods: Vec<Pod> = ctx
            .api_namespaced::<Pod>(namespace)
            .list(&params)
            .map_ok(|item| item.item)
            .try_collect()
            .await?;
        Ok(pods.into_iter().max_by(|a, b| {
            a.metadata
                .creation_timestamp
                .as_ref()
                .map(|time| time.0)
                .cmp(&b.metadata.creation_timestamp.as_ref().map(|time| time.0))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubimo::k8s_openapi::api::batch::v1::{JobCondition, JobStatus};
    use kubimo::k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStateWaiting, ContainerStatus, PodStatus,
    };
    use kubimo::kube::api::ObjectMeta;

    fn time() -> Time {
        Time("2026-09-24T12:00:00Z".parse().unwrap())
    }

    fn job(conditions: &[(&str, &str, Option<&str>)]) -> Job {
        Job {
            metadata: ObjectMeta {
                name: Some("nj-notebook".to_string()),
                ..Default::default()
            },
            status: Some(JobStatus {
                start_time: Some(Time("2026-09-24T11:00:00Z".parse().unwrap())),
                conditions: Some(
                    conditions
                        .iter()
                        .map(|(type_, status, reason)| JobCondition {
                            type_: type_.to_string(),
                            status: status.to_string(),
                            reason: reason.map(str::to_string),
                            message: Some(format!("{type_} message")),
                            last_transition_time: Some(time()),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn terminated(exit_code: i32, reason: Option<&str>, message: Option<&str>) -> Pod {
        pod(ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code,
                reason: reason.map(str::to_string),
                message: message.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn waiting(reason: &str, message: Option<&str>) -> Pod {
        pod(ContainerState {
            waiting: Some(ContainerStateWaiting {
                reason: Some(reason.to_string()),
                message: message.map(str::to_string),
            }),
            ..Default::default()
        })
    }

    fn pod(state: ContainerState) -> Pod {
        Pod {
            metadata: ObjectMeta {
                creation_timestamp: Some(time()),
                ..Default::default()
            },
            status: Some(PodStatus {
                container_statuses: Some(vec![ContainerStatus {
                    name: NOTEBOOK_CONTAINER.to_string(),
                    state: Some(state),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn failed_job() -> Job {
        job(&[
            ("FailureTarget", "True", Some("BackoffLimitExceeded")),
            ("Failed", "True", Some("BackoffLimitExceeded")),
        ])
    }

    #[test]
    fn a_complete_job_succeeds_the_run() {
        let job = job(&[
            ("SuccessCriteriaMet", "True", Some("CompletionsReached")),
            ("Complete", "True", Some("CompletionsReached")),
        ]);
        let pod = terminated(1, None, Some("x"));
        let condition = terminal_condition(&job, Some(&pod), Some(3)).unwrap();
        assert_eq!(condition.type_, NOTEBOOK_SUCCEEDED);
        assert_eq!(condition.status, "True");
        assert_eq!(condition.reason, NOTEBOOK_COMPLETED);
        assert_eq!(condition.last_transition_time, time());
        assert_eq!(condition.observed_generation, Some(3));
    }

    #[test]
    fn a_job_that_has_not_terminated_reports_nothing() {
        assert!(terminal_condition(&Job::default(), None, None).is_none());
        assert!(terminal_condition(&job(&[]), None, None).is_none());
        assert!(terminal_condition(&job(&[("Complete", "False", None)]), None, None).is_none());
        assert!(
            terminal_condition(&job(&[("FailureTarget", "True", Some("x"))]), None, None).is_none()
        );
    }

    /// `kubimo_exec.py`'s exit statuses name the reason; its termination
    /// message is the condition's message.
    #[test]
    fn the_exit_status_names_the_reason() {
        for (exit_code, reason, expected) in [
            (1, None, NOTEBOOK_ERROR),
            (2, None, NOTEBOOK_ERROR),
            (EXIT_NOT_FOUND, None, NOTEBOOK_NOT_FOUND),
            (EXIT_ENVIRONMENT, None, NOTEBOOK_ENVIRONMENT_FAILED),
            (EXIT_KILLED, None, NOTEBOOK_OOM_KILLED),
            (1, Some("OOMKilled"), NOTEBOOK_OOM_KILLED),
        ] {
            let pod = terminated(
                exit_code,
                reason,
                Some("nb.py: cell 'check' raised ValueError: bad\n"),
            );
            let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
            assert_eq!(condition.type_, NOTEBOOK_FAILED);
            assert_eq!(condition.reason, expected, "{exit_code}");
            assert_eq!(
                condition.message,
                "nb.py: cell 'check' raised ValueError: bad"
            );
        }
    }

    #[test]
    fn a_silent_exit_still_says_something() {
        let pod = terminated(EXIT_KILLED, Some("OOMKilled"), None);
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_OOM_KILLED);
        assert!(
            condition.message.contains("memory"),
            "{}",
            condition.message
        );
        let pod = terminated(70, None, Some("  "));
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_ERROR);
        assert_eq!(condition.message, "the run exited with code 70");
    }

    /// The deadline kills the pod, which then exits for it: the deadline is
    /// the cause, not the exit.
    #[test]
    fn a_deadline_is_the_cause_whatever_the_pod_says() {
        let job = job(&[("Failed", "True", Some("DeadlineExceeded"))]);
        let killed = terminated(143, None, Some("log tail"));
        for pod in [None, Some(&killed)] {
            let condition = terminal_condition(&job, pod, None).unwrap();
            assert_eq!(condition.reason, NOTEBOOK_DEADLINE_EXCEEDED);
            assert_eq!(condition.message, "Failed message");
        }
        // Unless the pod never started.
        let pod = waiting("ImagePullBackOff", Some("Back-off pulling image \"x\""));
        let condition = terminal_condition(&job, Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_IMAGE_PULL_FAILED);
        assert_eq!(condition.message, "Back-off pulling image \"x\"");
    }

    #[test]
    fn an_evicted_pod_explains_itself() {
        let mut pod = terminated(137, None, None);
        let status = pod.status.as_mut().unwrap();
        status.container_statuses = None;
        status.reason = Some("Evicted".to_string());
        status.message = Some("ephemeral local storage usage exceeds 1Gi".to_string());
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, "Evicted");
        assert_eq!(
            condition.message,
            "ephemeral local storage usage exceeds 1Gi"
        );
    }

    #[test]
    fn without_a_pod_the_jobs_reason_stands() {
        let condition = terminal_condition(&failed_job(), None, None).unwrap();
        assert_eq!(condition.reason, "BackoffLimitExceeded");
        assert_eq!(condition.message, "Failed message");
        let condition = terminal_condition(&job(&[("Failed", "True", None)]), None, None);
        assert_eq!(condition.unwrap().reason, "Failed");
    }

    #[test]
    fn a_pod_stuck_past_its_grace_fails_the_run() {
        let created = time().0;
        let at = |secs: i64| Timestamp::from_second(created.as_second() + secs).unwrap();
        let pod = waiting("ErrImagePull", None);
        assert!(stuck_condition(&pod, at(IMAGE_PULL_GRACE_SECS - 1), None).is_none());
        let condition = stuck_condition(&pod, at(IMAGE_PULL_GRACE_SECS), None).unwrap();
        assert_eq!(condition.type_, NOTEBOOK_FAILED);
        assert_eq!(condition.reason, NOTEBOOK_IMAGE_PULL_FAILED);
        assert_eq!(condition.message, "ErrImagePull");

        let pod = waiting(
            "CreateContainerConfigError",
            Some("secret \"verifier\" not found"),
        );
        assert!(stuck_condition(&pod, at(CONFIG_GRACE_SECS - 1), None).is_none());
        let condition = stuck_condition(&pod, at(CONFIG_GRACE_SECS), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_CONTAINER_CONFIG_ERROR);
        assert_eq!(condition.message, "secret \"verifier\" not found");

        // Starting up is not being stuck.
        let pod = waiting("ContainerCreating", None);
        assert!(stuck_condition(&pod, at(86400), None).is_none());
    }

    #[test]
    fn the_status_records_the_job_and_its_times() {
        let notebook_job = NotebookJob::new("nj", Default::default());
        let running = job(&[]);
        let status = job_status(&notebook_job, &running, None);
        assert_eq!(status.job_name.as_deref(), Some("nj-notebook"));
        assert_eq!(
            status.start_time,
            Some("2026-09-24T11:00:00Z".parse().unwrap())
        );
        assert_eq!(status.conditions, None);
        assert_eq!(status.completion_time, None);

        let done = failed_job();
        let condition = terminal_condition(&done, None, None);
        let status = job_status(&notebook_job, &done, condition);
        assert_eq!(status.conditions.as_ref().unwrap().len(), 1);
        assert_eq!(
            status.completion_time,
            Some("2026-09-24T12:00:00Z".parse().unwrap())
        );
    }

    #[test]
    fn a_long_message_is_truncated_on_a_char_boundary() {
        let condition = failed("JobRejected", "é".repeat(MAX_MESSAGE_LEN), None);
        assert!(condition.message.len() <= MAX_MESSAGE_LEN + '…'.len_utf8());
        assert!(condition.message.ends_with('…'));
        assert_eq!(condition.type_, NOTEBOOK_FAILED);
        assert_eq!(condition.reason, "JobRejected");
    }
}
