use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use kubimo::conditions::{
    NOTEBOOK_COMPLETED, NOTEBOOK_CONTAINER_CONFIG_ERROR, NOTEBOOK_DEADLINE_EXCEEDED,
    NOTEBOOK_DISRUPTED, NOTEBOOK_ENVIRONMENT_FAILED, NOTEBOOK_ERROR, NOTEBOOK_FAILED,
    NOTEBOOK_IMAGE_PULL_FAILED, NOTEBOOK_NOT_FOUND, NOTEBOOK_NOT_STARTED, NOTEBOOK_OOM_KILLED,
    NOTEBOOK_SUCCEEDED, NOTEBOOK_TRANSIENT_ERROR,
};
use kubimo::k8s_openapi::api::batch::v1::{Job, JobCondition};
use kubimo::k8s_openapi::api::core::v1::{ContainerStateTerminated, ContainerStatus, Pod};
use kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use kubimo::k8s_openapi::jiff::Timestamp;
use kubimo::kube::api::DeleteParams;
use kubimo::{FilterParams, NotebookJob, NotebookJobStatus, prelude::*};

use crate::context::Context;

use super::NotebookJobReconciler;
use super::apply_job::{
    DISRUPTION_TARGET, EXIT_ENVIRONMENT, EXIT_KILLED, EXIT_NOT_FOUND, EXIT_TRANSIENT,
    NOTEBOOK_CONTAINER,
};

/// How much of a failure's message the condition carries: what
/// `kubimo_exec.py` writes at most, so its summary arrives whole; a
/// Kubernetes message is cut there too.
pub(super) const MAX_MESSAGE_LEN: usize = 2048;

/// How long a pod may wait on its image before the run fails, rather than at
/// its deadline: a registry hiccup recovers within it, a wrong image never.
const IMAGE_PULL_GRACE_SECS: i64 = 300;

/// How long a pod may wait on its container's configuration (an `envFrom`
/// Secret that does not exist, say): one applied alongside the NotebookJob
/// can land a moment later.
const CONFIG_GRACE_SECS: i64 = 60;

/// How long a pod may take to start its container at all (be scheduled, have
/// its slot mounted and restored, its image pulled and its container created)
/// before the run fails as [`NOTEBOOK_NOT_STARTED`] rather than at its
/// deadline: a big workspace restored on a cold node takes minutes, a pod
/// that fits no node or a volume that does not mount never comes.
const NOT_STARTED_GRACE_SECS: i64 = 600;

const IMAGE_PULL_REASONS: &[&str] = &[
    "ErrImagePull",
    "ImagePullBackOff",
    "InvalidImageName",
    "ErrImageNeverPull",
];
const CONFIG_REASONS: &[&str] = &["CreateContainerConfigError", "CreateContainerError"];

/// A container's terminated reasons that say it never ran: the runtime could
/// not start it (a mount it refuses, say).
const START_FAILED_REASONS: &[&str] = &["StartError", "ContainerCannotRun"];

/// kubelet's terminated reason for a container it lost track of, its pod
/// deleted with its node, say.
const CONTAINER_STATUS_UNKNOWN: &str = "ContainerStatusUnknown";

/// The runtime's terminated reason for a container the OOM killer hit.
const OOM_KILLED: &str = "OOMKilled";

/// Pod reasons (`status.reason`) that say the pod was taken away from its
/// node: evicted (node pressure, the Eviction API), preempted, lost with its
/// node, or ended by a node shutdown.
const DISRUPTED_POD_REASONS: &[&str] = &[
    "Evicted",
    "Preempting",
    "NodeLost",
    "Shutdown",
    "NodeShutdown",
    "Terminated",
    "UnexpectedAdmissionError",
];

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

fn notebook_container(pod: &Pod) -> Option<&ContainerStatus> {
    pod.status
        .as_ref()?
        .container_statuses
        .iter()
        .flatten()
        .find(|container| container.name == NOTEBOOK_CONTAINER)
}

fn non_empty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

/// The containers that can keep the notebook from starting, with the label
/// their messages get: the notebook's own, then its sidecars (init
/// containers), which must start before it.
fn starting_containers(pod: &Pod) -> impl Iterator<Item = (Option<String>, &ContainerStatus)> {
    let status = pod.status.as_ref();
    let notebook = notebook_container(pod).map(|container| (None, container));
    let sidecars = status
        .and_then(|status| status.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .map(|container| (Some(format!("sidecar {}", container.name)), container));
    notebook.into_iter().chain(sidecars)
}

/// Why the notebook container cannot start, with the grace it gets: an image
/// that does not pull, a configuration kubelet refuses (its own or a
/// sidecar's), or else anything that keeps it from ever starting.
fn waiting_cause(pod: &Pod) -> Option<(&'static str, String, i64)> {
    for (label, container) in starting_containers(pod) {
        let waiting = container
            .state
            .as_ref()
            .and_then(|state| state.waiting.as_ref());
        let Some(waiting) = waiting else { continue };
        let Some(reason) = waiting.reason.as_deref() else {
            continue;
        };
        let ours = if IMAGE_PULL_REASONS.contains(&reason) {
            Some((NOTEBOOK_IMAGE_PULL_FAILED, IMAGE_PULL_GRACE_SECS))
        } else if CONFIG_REASONS.contains(&reason) {
            Some((NOTEBOOK_CONTAINER_CONFIG_ERROR, CONFIG_GRACE_SECS))
        } else {
            None
        };
        if let Some((ours, grace)) = ours {
            let message = non_empty(waiting.message.as_deref()).unwrap_or(reason);
            let message = match label {
                Some(label) => format!("{label}: {message}"),
                None => message.to_string(),
            };
            return Some((ours, message, grace));
        }
    }
    never_started(pod).map(|message| (NOTEBOOK_NOT_STARTED, message, NOT_STARTED_GRACE_SECS))
}

/// Why the notebook container has never started, if it has not: still
/// unscheduled, or waiting on its volumes or its creation. `None` once it
/// ran, even briefly.
fn never_started(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?;
    let container = notebook_container(pod);
    let state = container.and_then(|container| container.state.as_ref());
    let last_state = container.and_then(|container| container.last_state.as_ref());
    let ran = [state, last_state]
        .into_iter()
        .flatten()
        .any(|state| state.running.is_some() || state.terminated.is_some());
    if ran {
        return None;
    }
    let unscheduled = status
        .conditions
        .iter()
        .flatten()
        .find(|condition| condition.type_ == "PodScheduled" && condition.status == "False");
    if let Some(condition) = unscheduled {
        let message = non_empty(condition.message.as_deref())
            .or(non_empty(condition.reason.as_deref()))
            .unwrap_or("Unschedulable");
        return Some(format!("the pod was not scheduled: {message}"));
    }
    let waiting = state.and_then(|state| state.waiting.as_ref());
    let message = waiting
        .and_then(|waiting| {
            let reason = non_empty(waiting.reason.as_deref());
            match (reason, non_empty(waiting.message.as_deref())) {
                (Some(reason), Some(message)) => Some(format!("{reason}: {message}")),
                (reason, message) => reason.or(message).map(str::to_string),
            }
        })
        .or_else(|| non_empty(status.phase.as_deref()).map(str::to_string))
        .unwrap_or_else(|| "Pending".to_string());
    Some(format!(
        "the notebook's container did not start ({message}); its pod's events say why"
    ))
}

/// Why the pod was taken away, if it was: a `DisruptionTarget` condition, a
/// pod reason such as `Evicted`, or a container kubelet lost.
fn disruption(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?;
    let message = |reason: Option<&str>, message: Option<&str>, fallback: &str| match (
        non_empty(reason),
        non_empty(message),
    ) {
        (Some(reason), Some(message)) => format!("{reason}: {message}"),
        (reason, message) => reason.or(message).unwrap_or(fallback).to_string(),
    };
    if let Some(reason) = non_empty(status.reason.as_deref())
        && DISRUPTED_POD_REASONS.contains(&reason)
    {
        return Some(message(Some(reason), status.message.as_deref(), reason));
    }
    if let Some(condition) = status
        .conditions
        .iter()
        .flatten()
        .find(|condition| condition.type_ == DISRUPTION_TARGET && condition.status == "True")
    {
        return Some(message(
            condition.reason.as_deref(),
            condition.message.as_deref(),
            DISRUPTION_TARGET,
        ));
    }
    let terminated = notebook_container(pod)
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.terminated.as_ref())
        .filter(|terminated| terminated.reason.as_deref() == Some(CONTAINER_STATUS_UNKNOWN))?;
    Some(message(
        Some(CONTAINER_STATUS_UNKNOWN),
        terminated.message.as_deref(),
        CONTAINER_STATUS_UNKNOWN,
    ))
}

/// The reason `kubimo_exec.py`'s exit status names.
fn exit_reason(exit_code: i32) -> &'static str {
    match exit_code {
        EXIT_KILLED => NOTEBOOK_OOM_KILLED,
        EXIT_NOT_FOUND => NOTEBOOK_NOT_FOUND,
        EXIT_ENVIRONMENT => NOTEBOOK_ENVIRONMENT_FAILED,
        EXIT_TRANSIENT => NOTEBOOK_TRANSIENT_ERROR,
        _ => NOTEBOOK_ERROR,
    }
}

/// Why the run's pod failed. In order:
///
/// - the runtime says its container ran out of memory: `OOMKilled`;
/// - the runtime could not start its container: `NotStarted`;
/// - `kubimo_exec.py` gave its verdict (an exit status with a termination
///   message, which only it writes: the policy is `File`): the reason its
///   exit status names, with its message;
/// - the pod was taken away (evicted, preempted, its node lost or shut
///   down), or its container killed by a signal without a word: `Disrupted`;
/// - any other exit, by its status;
/// - it never started (see [`waiting_cause`]);
/// - else the pod's own reason and message.
pub(super) fn failure_cause(pod: &Pod) -> Option<(String, String)> {
    let status = pod.status.as_ref()?;
    let terminated = notebook_container(pod)
        .and_then(|container| container.state.as_ref())
        .and_then(|state| state.terminated.as_ref())
        .filter(|terminated| terminated.exit_code != 0);
    if let Some(terminated) = terminated
        && let Some(cause) = container_verdict(terminated)
    {
        return Some(cause);
    }
    if let Some(message) = disruption(pod) {
        return Some((NOTEBOOK_DISRUPTED.to_string(), message));
    }
    if let Some(terminated) = terminated {
        let exit_code = terminated.exit_code;
        // Killed from outside the container: a node drain's SIGKILL, say.
        // kubimo_exec.py never exits past 128 without a word, but for
        // EXIT_KILLED, which comes with one.
        if exit_code > 128 {
            return Some((
                NOTEBOOK_DISRUPTED.to_string(),
                format!("the run's container was killed (exit code {exit_code}) without a verdict"),
            ));
        }
        return Some((
            exit_reason(exit_code).to_string(),
            format!("the run exited with code {exit_code}"),
        ));
    }
    if let Some((reason, message, _)) = waiting_cause(pod) {
        return Some((reason.to_string(), message));
    }
    let message = non_empty(status.message.as_deref())?;
    let reason = non_empty(status.reason.as_deref())?;
    Some((reason.to_string(), message.to_string()))
}

/// The cause a terminated container gives on its own word: the runtime's
/// (out of memory, never started) or `kubimo_exec.py`'s (an exit status with
/// a termination message). `None` when it gave none, or was lost.
fn container_verdict(terminated: &ContainerStateTerminated) -> Option<(String, String)> {
    let message = non_empty(terminated.message.as_deref());
    match terminated.reason.as_deref() {
        Some(OOM_KILLED) => {
            let message = message
                .unwrap_or("the run was killed for exceeding its memory limit")
                .to_string();
            return Some((NOTEBOOK_OOM_KILLED.to_string(), message));
        }
        Some(CONTAINER_STATUS_UNKNOWN) => return None,
        Some(reason) if START_FAILED_REASONS.contains(&reason) => {
            let message = message.unwrap_or(reason).to_string();
            return Some((
                NOTEBOOK_NOT_STARTED.to_string(),
                format!("the notebook's container could not start: {message}"),
            ));
        }
        _ => {}
    }
    let message = message?;
    Some((
        exit_reason(terminated.exit_code).to_string(),
        message.to_string(),
    ))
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
    // A pod on its way out is replaced (a disruption the Job ignores) or
    // reported with the Job's outcome.
    let finished = pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        .is_some_and(|phase| phase == "Succeeded" || phase == "Failed");
    if finished || pod.metadata.deletion_timestamp.is_some() {
        return None;
    }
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

/// The status to record before a stuck run's Job is deleted, if its name is
/// not recorded yet: without it, a run whose failure then went unwritten
/// would find no Job and no record of one, and create it again.
fn job_name_first(notebook_job: &NotebookJob, job: &Job) -> Option<NotebookJobStatus> {
    let recorded = notebook_job
        .status
        .as_ref()
        .is_some_and(|status| status.job_name.is_some());
    (!recorded).then(|| job_status(notebook_job, job, None))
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
        if stuck && let Some(name) = job.metadata.name.as_deref() {
            // The Job goes before the run is reported Failed: a Failed run
            // is final (the next reconcile stops at it), so a Job left behind
            // by a failed delete would run the notebook once a pod came up,
            // after its failure was reported. Its name is recorded first, so
            // that a failed status write is then `JobDeleted`, never a second
            // Job.
            if let Some(recorded) = job_name_first(notebook_job, job) {
                self.patch_status(ctx, notebook_job, recorded).await?;
            }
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
        if notebook_job.status.as_ref() != Some(&status) {
            self.patch_status(ctx, notebook_job, status).await?;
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
        ContainerState, ContainerStateRunning, ContainerStateWaiting, PodCondition, PodStatus,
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
            (EXIT_TRANSIENT, None, NOTEBOOK_TRANSIENT_ERROR),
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
        let pod = waiting("ContainerCreating", None);
        let condition = terminal_condition(&job, Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_NOT_STARTED);
        assert!(
            condition.message.contains("ContainerCreating"),
            "{}",
            condition.message
        );
    }

    #[test]
    fn an_evicted_pod_explains_itself() {
        let mut pod = terminated(137, None, None);
        let status = pod.status.as_mut().unwrap();
        status.container_statuses = None;
        status.reason = Some("Evicted".to_string());
        status.message = Some("ephemeral local storage usage exceeds 1Gi".to_string());
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_DISRUPTED);
        assert_eq!(
            condition.message,
            "Evicted: ephemeral local storage usage exceeds 1Gi"
        );
    }

    fn evicted(mut pod: Pod) -> Pod {
        let status = pod.status.as_mut().unwrap();
        status.phase = Some("Failed".to_string());
        status.reason = Some("Evicted".to_string());
        status.message = Some("The node was low on resource: memory.".to_string());
        pod
    }

    fn disruption_target(mut pod: Pod) -> Pod {
        let status = pod.status.as_mut().unwrap();
        status.conditions = Some(vec![PodCondition {
            type_: DISRUPTION_TARGET.to_string(),
            status: "True".to_string(),
            reason: Some("PreemptionByScheduler".to_string()),
            message: Some(
                "default-scheduler: preempting to accommodate a higher priority pod".to_string(),
            ),
            ..Default::default()
        }]);
        pod
    }

    /// An evicted pod's container is killed with it: the eviction is the
    /// cause, never the memory, whatever the exit.
    #[test]
    fn an_eviction_is_a_disruption_whatever_the_container_says() {
        for pod in [
            evicted(terminated(137, Some("Error"), None)),
            evicted(terminated(143, Some("Error"), None)),
            evicted(terminated(EXIT_KILLED, None, Some(""))),
        ] {
            let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
            assert_eq!(condition.reason, NOTEBOOK_DISRUPTED);
            assert_eq!(
                condition.message,
                "Evicted: The node was low on resource: memory."
            );
        }
        let pod = disruption_target(terminated(137, None, None));
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_DISRUPTED);
        assert!(
            condition.message.starts_with("PreemptionByScheduler: "),
            "{}",
            condition.message
        );
        // Unless the runtime says the container ran out of memory first.
        let pod = evicted(terminated(137, Some("OOMKilled"), None));
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_OOM_KILLED);
        // Or kubimo_exec.py gave its verdict before.
        let pod = disruption_target(terminated(1, None, Some("nb.py: cell 'x' raised")));
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_ERROR);
    }

    #[test]
    fn a_lost_container_is_a_disruption() {
        let pod = terminated(
            137,
            Some("ContainerStatusUnknown"),
            Some("The container could not be located when the pod was terminated"),
        );
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_DISRUPTED);
        assert_eq!(
            condition.message,
            "ContainerStatusUnknown: The container could not be located when the pod was terminated"
        );
    }

    /// SIGKILLed without the runtime's OOMKilled, and without a word from
    /// kubimo_exec.py (which always has one for its own EXIT_KILLED): killed
    /// from outside, by a drain's grace running out, say.
    #[test]
    fn a_silent_kill_is_a_disruption_not_out_of_memory() {
        for exit_code in [EXIT_KILLED, 143] {
            let pod = terminated(exit_code, Some("Error"), None);
            let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
            assert_eq!(condition.reason, NOTEBOOK_DISRUPTED, "{exit_code}");
            assert!(
                condition.message.contains(&exit_code.to_string()),
                "{}",
                condition.message
            );
        }
    }

    #[test]
    fn a_module_s_transient_failure_is_its_own_reason() {
        let pod = terminated(EXIT_TRANSIENT, Some("Error"), Some("platform unreachable"));
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_TRANSIENT_ERROR);
        assert_eq!(condition.message, "platform unreachable");
    }

    #[test]
    fn a_container_the_runtime_could_not_start_never_started() {
        let pod = terminated(
            128,
            Some("StartError"),
            Some("failed to create task: mount"),
        );
        let condition = terminal_condition(&failed_job(), Some(&pod), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_NOT_STARTED);
        assert!(condition.message.ends_with("failed to create task: mount"));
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

        // A sidecar kubelet can't create keeps the notebook from starting.
        let mut pod = waiting("PodInitializing", None);
        pod.status.as_mut().unwrap().init_container_statuses = Some(vec![ContainerStatus {
            name: "proxy".to_string(),
            state: Some(ContainerState {
                waiting: Some(ContainerStateWaiting {
                    reason: Some("CreateContainerConfigError".to_string()),
                    message: Some("secret \"key\" not found".to_string()),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        assert!(stuck_condition(&pod, at(CONFIG_GRACE_SECS - 1), None).is_none());
        let condition = stuck_condition(&pod, at(CONFIG_GRACE_SECS), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_CONTAINER_CONFIG_ERROR);
        assert_eq!(condition.message, "sidecar proxy: secret \"key\" not found");

        let pod = waiting(
            "CreateContainerConfigError",
            Some("secret \"verifier\" not found"),
        );
        assert!(stuck_condition(&pod, at(CONFIG_GRACE_SECS - 1), None).is_none());
        let condition = stuck_condition(&pod, at(CONFIG_GRACE_SECS), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_CONTAINER_CONFIG_ERROR);
        assert_eq!(condition.message, "secret \"verifier\" not found");

        // A container that does not start, its slot not mounting, say.
        let pod = waiting("ContainerCreating", None);
        assert!(stuck_condition(&pod, at(NOT_STARTED_GRACE_SECS - 1), None).is_none());
        let condition = stuck_condition(&pod, at(NOT_STARTED_GRACE_SECS), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_NOT_STARTED);
        assert!(
            condition.message.contains("ContainerCreating"),
            "{}",
            condition.message
        );

        // A pod no node takes.
        let mut unscheduled = waiting("Pending", None);
        let status = unscheduled.status.as_mut().unwrap();
        status.phase = Some("Pending".to_string());
        status.container_statuses = None;
        status.conditions = Some(vec![PodCondition {
            type_: "PodScheduled".to_string(),
            status: "False".to_string(),
            reason: Some("Unschedulable".to_string()),
            message: Some("0/3 nodes are available: 3 Insufficient memory.".to_string()),
            ..Default::default()
        }]);
        assert!(stuck_condition(&unscheduled, at(NOT_STARTED_GRACE_SECS - 1), None).is_none());
        let condition = stuck_condition(&unscheduled, at(NOT_STARTED_GRACE_SECS), None).unwrap();
        assert_eq!(condition.reason, NOTEBOOK_NOT_STARTED);
        assert_eq!(
            condition.message,
            "the pod was not scheduled: 0/3 nodes are available: 3 Insufficient memory."
        );
    }

    /// A pod slow to start, then running, is not stuck however long it took;
    /// nor is one on its way out, which the Job replaces or reports.
    #[test]
    fn a_pod_that_started_or_is_going_is_not_stuck() {
        let created = time().0;
        let late = Timestamp::from_second(created.as_second() + 86400).unwrap();
        let running = pod(ContainerState {
            running: Some(ContainerStateRunning::default()),
            ..Default::default()
        });
        assert!(stuck_condition(&running, late, None).is_none());
        let finished = terminated(1, None, Some("x"));
        assert!(stuck_condition(&finished, late, None).is_none());
        let mut failed = waiting("ContainerCreating", None);
        failed.status.as_mut().unwrap().phase = Some("Failed".to_string());
        assert!(stuck_condition(&failed, late, None).is_none());
        let mut deleting = waiting("ContainerCreating", None);
        deleting.metadata.deletion_timestamp = Some(time());
        assert!(stuck_condition(&deleting, late, None).is_none());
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

    /// A stuck run's Job is deleted before its failure is written; its name
    /// is on record before either, so the run is never created again.
    #[test]
    fn a_stuck_runs_job_name_is_recorded_before_its_job_is_deleted() {
        let mut notebook_job = NotebookJob::new("nj", Default::default());
        let running = job(&[]);
        let status = job_name_first(&notebook_job, &running).unwrap();
        assert_eq!(status.job_name.as_deref(), Some("nj-notebook"));
        assert_eq!(status.conditions, None);
        notebook_job.status = Some(status);
        assert!(job_name_first(&notebook_job, &running).is_none());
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
