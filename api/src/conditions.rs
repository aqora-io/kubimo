//! Condition types kubimo resources report: a `Runner` as it starts up, an
//! `ImportJob` or a `NotebookJob` once it finishes.
//!
//! These strings are a public contract, not an implementation detail. Consumers
//! match on them byte-exactly and treat a *missing* condition as unsatisfied, so
//! renaming one does not surface as an error anywhere — it silently pins every
//! runner at the phase before it, forever. They live here rather than in the
//! controller so that both the writer and its readers compile against the same
//! constant.

/// The workspace's storage is attached and usable: the runner's slot on the
/// node data volume is mounted (or, for a claimed warm pod, the claim is
/// acked).
///
/// Named for the retired `Dedicated` mechanism (a bound PVC) and deliberately
/// kept under that name: consumers match the string byte-exactly, and renaming
/// it would silently pin every runner at the phase before it.
pub const PVC_BOUND: &str = "PvcBound";
/// The runner's `Workspace` reports `Ready`.
pub const WORKSPACE_READY: &str = "WorkspaceReady";
/// The runner's pod has been assigned to a node.
pub const POD_SCHEDULED: &str = "PodScheduled";
/// The runner's pod is passing its readiness probe.
pub const POD_READY: &str = "PodReady";

/// Every startup condition, in the order they are fulfilled.
pub const STARTUP_CONDITIONS: [&str; 4] = [PVC_BOUND, WORKSPACE_READY, POD_SCHEDULED, POD_READY];

/// An `ImportJob`'s import succeeded: every file is in the workspace.
/// Terminal.
pub const IMPORT_COMPLETE: &str = "Complete";
/// An `ImportJob`'s import failed — fetching a file, converting it, writing
/// it, or running out of time. Terminal. Its reason is one of the `IMPORT_*`
/// reasons below, or else Kubernetes' (`DeadlineExceeded`, `Evicted`); its
/// message says what went wrong.
pub const IMPORT_FAILED: &str = "Failed";

/// [`IMPORT_FAILED`] reason: a file could not be fetched from S3. The message
/// names its bucket and key.
pub const IMPORT_FETCH_FAILED: &str = "FetchFailed";
/// [`IMPORT_FAILED`] reason: a file could not be converted or written into the
/// workspace. The message names its output path; nothing was written.
pub const IMPORT_WRITE_FAILED: &str = "ImportFailed";
/// [`IMPORT_FAILED`] reason: the apiserver refused the import's Job, so it
/// never ran. The message is the apiserver's.
pub const IMPORT_JOB_REJECTED: &str = "JobRejected";
/// [`IMPORT_FAILED`] reason: a `secretName` names a Secret that still did not
/// exist a minute after the ImportJob was created, so the import never ran.
pub const IMPORT_SECRET_NOT_FOUND: &str = "SecretNotFound";

/// A `NotebookJob`'s notebook ran to completion: every cell ran without
/// raising. Terminal. Its reason is [`NOTEBOOK_COMPLETED`].
pub const NOTEBOOK_SUCCEEDED: &str = "Succeeded";
/// A `NotebookJob`'s run failed. Terminal. Its reason is one of the
/// `NOTEBOOK_*` reasons below, or else Kubernetes' own (`Evicted`, say); its
/// message says what went wrong, in the run's own words when it had any.
pub const NOTEBOOK_FAILED: &str = "Failed";

/// [`NOTEBOOK_SUCCEEDED`] reason.
pub const NOTEBOOK_COMPLETED: &str = "Completed";
/// [`NOTEBOOK_FAILED`] reason: a cell raised (or called `sys.exit` with an
/// error), or the notebook's process died. The message names the notebook, the
/// cell and the exception.
pub const NOTEBOOK_ERROR: &str = "NotebookError";
/// [`NOTEBOOK_FAILED`] reason: there is no marimo notebook at `spec.notebook`
/// in the workspace.
pub const NOTEBOOK_NOT_FOUND: &str = "NotebookNotFound";
/// [`NOTEBOOK_FAILED`] reason: the notebook's environment could not be synced
/// from its PEP 723 header, so none of it ran. The message is the backend's.
pub const NOTEBOOK_ENVIRONMENT_FAILED: &str = "EnvironmentFailed";
/// [`NOTEBOOK_FAILED`] reason: the run was killed for exceeding its memory
/// limit: the container's runtime says so (its terminated reason is
/// `OOMKilled`), or `kubimo_exec.py` saw the notebook's process SIGKILLed
/// while it lived on (only the OOM killer does that) and said so in its
/// termination message. A container SIGKILLed whole, with no such word, is
/// [`NOTEBOOK_DISRUPTED`] instead. Deterministic enough not to retry as is.
pub const NOTEBOOK_OOM_KILLED: &str = "OOMKilled";
/// [`NOTEBOOK_FAILED`] reason: the run's pod was taken away from under it, by
/// nothing the notebook did: evicted (node pressure, the Eviction API, a node
/// drain), preempted, deleted with its node or by a node shutdown (a pod
/// condition `DisruptionTarget`, a pod reason such as `Evicted`), its
/// container lost (`ContainerStatusUnknown`), or its container killed by a
/// signal from outside without a word from `kubimo_exec.py`. Worth a new run.
/// The Job ignores a failure its pod marks `DisruptionTarget` and starts a new
/// pod (within `timeoutSecs`), so this reason mostly comes from disruptions
/// Kubernetes does not mark. The message is Kubernetes', when it has one.
pub const NOTEBOOK_DISRUPTED: &str = "Disrupted";
/// [`NOTEBOOK_FAILED`] reason: the run's container never started: its pod
/// could not be scheduled, its volumes not mounted (the workspace's slot not
/// restored, say), or its container not created, for ten minutes (or until
/// its deadline); or its Job was never created within `spec.timeoutSecs`
/// though its Workspace was Ready (the controller was down, say). Usually
/// the cluster's trouble, not the notebook's: worth a new run. The message is
/// the pod's or kubelet's latest word on it, or the controller's.
pub const NOTEBOOK_NOT_STARTED: &str = "NotStarted";
/// [`NOTEBOOK_FAILED`] reason: with `spec.module`, the module exited with
/// status 75 (`EX_TEMPFAIL`), reporting a failure that a new run may not
/// meet (a service it needs was unreachable, say). The message is the one the
/// module wrote to the file `$KUBIMO_SUMMARY_FILE` names. Only a module can
/// claim it; a notebook's exit 75 is a [`NOTEBOOK_ERROR`].
pub const NOTEBOOK_TRANSIENT_ERROR: &str = "TransientError";
/// [`NOTEBOOK_FAILED`] reason: the run took longer than `spec.timeoutSecs`
/// (less the time it waited for its Workspace) once its container started;
/// one that never started is [`NOTEBOOK_NOT_STARTED`]. Kubernetes' own Job
/// reason.
pub const NOTEBOOK_DEADLINE_EXCEEDED: &str = "DeadlineExceeded";
/// [`NOTEBOOK_FAILED`] reason: the run's image could not be pulled, for five
/// minutes or until its deadline. The message is kubelet's.
pub const NOTEBOOK_IMAGE_PULL_FAILED: &str = "ImagePullFailure";
/// [`NOTEBOOK_FAILED`] reason: kubelet could not create the run's container
/// for a minute, most often because a Secret or ConfigMap named by
/// `spec.env`/`spec.envFrom` does not exist. The message is kubelet's.
pub const NOTEBOOK_CONTAINER_CONFIG_ERROR: &str = "ContainerConfigError";
/// [`NOTEBOOK_FAILED`] reason: every attempt failed and none said why (its
/// pod is gone). Kubernetes' own Job reason.
pub const NOTEBOOK_BACKOFF_LIMIT_EXCEEDED: &str = "BackoffLimitExceeded";
/// [`NOTEBOOK_FAILED`] reason: `spec.workspace` names a Workspace that still
/// did not exist a minute after the NotebookJob was created.
pub const NOTEBOOK_WORKSPACE_MISSING: &str = "WorkspaceMissing";
/// [`NOTEBOOK_FAILED`] reason: the Workspace was not Ready within
/// `spec.timeoutSecs` of the NotebookJob's creation (or of `spec.startAfter`).
pub const NOTEBOOK_WORKSPACE_NOT_READY: &str = "WorkspaceNotReady";
/// [`NOTEBOOK_FAILED`] reason: the apiserver refused the run's Job, or a Job
/// of its name belongs to something else, so it never ran.
pub const NOTEBOOK_JOB_REJECTED: &str = "JobRejected";
/// [`NOTEBOOK_FAILED`] reason: the run's Job was deleted before it finished.
/// It is not re-created: the notebook may already have had effects.
pub const NOTEBOOK_JOB_DELETED: &str = "JobDeleted";
