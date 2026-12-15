use std::collections::BTreeMap;

use kubimo::conditions::NOTEBOOK_JOB_REJECTED;
use kubimo::k8s_openapi::api::batch::v1::{
    Job, JobSpec, PodFailurePolicy, PodFailurePolicyOnPodConditionsPattern, PodFailurePolicyRule,
};
use kubimo::k8s_openapi::api::core::v1::{
    Container, EnvVar, PodSpec, PodTemplateSpec, Volume, VolumeMount,
};
use kubimo::kube::api::ObjectMeta;
use kubimo::{NotebookJob, Workspace, prelude::*};

use crate::command::cmd;
use crate::config::Config;
use crate::context::Context;
use crate::controllers::runner::is_invalid_request;
use crate::controllers::runner_pod::{sandbox_runtime_class, with_sandbox_env};
use crate::controllers::slot_volume;
use crate::controllers::workspace_affinity;
use crate::resources::Resources;

use super::NotebookJobReconciler;

/// The workspace's slot volume, under a fixed name: a runner's is named after
/// the workspace, which may be named anything (see the ImportJob's).
const SLOT_VOLUME: &str = "slot";

/// The container running the notebook.
pub(super) const NOTEBOOK_CONTAINER: &str = "notebook";

/// On every notebook Job, valued with its NotebookJob's name, so the
/// controller watches those Jobs and no others.
pub(super) const NOTEBOOK_JOB_LABEL: &str = "kubimo.aqora.io/notebook-job";

/// The notebook's NotebookJob name and path, in its environment.
pub(super) const NOTEBOOK_JOB_ENV: &str = "KUBIMO_NOTEBOOK_JOB";
pub(super) const NOTEBOOK_ENV: &str = "KUBIMO_NOTEBOOK";

/// The exit statuses of `/app/kubimo_exec.py` (its `EXIT_*`), which name a
/// Failed reason. A contract: keep both sides in step (a test below reads the
/// script's own values).
pub(super) const EXIT_NOT_FOUND: i32 = 3;
pub(super) const EXIT_ENVIRONMENT: i32 = 4;
/// `EX_TEMPFAIL`: a module's transient failure (module mode only).
pub(super) const EXIT_TRANSIENT: i32 = 75;
pub(super) const EXIT_KILLED: i32 = 128 + 9;

/// The pod condition Kubernetes sets on a pod it is taking away (evicting,
/// preempting, deleting with its node): the Job ignores such a failure.
pub(super) const DISRUPTION_TARGET: &str = "DisruptionTarget";

/// Suffixed so it cannot share a name with the Job of a CacheJob or an
/// ImportJob created under the same resource name.
pub(super) fn job_name(name: &str) -> String {
    format!("{name}-notebook")
}

/// What became of a run's Job.
#[derive(Debug)]
pub(super) enum AppliedJob {
    Job(Box<Job>),
    /// The Job was created once and is gone: never re-created, since the
    /// notebook may already have had effects.
    Deleted,
    /// A Job of this name is on its way out (deleting, or left by an earlier
    /// NotebookJob of the same name for the garbage collector): look again
    /// once it is gone.
    Stale,
    /// It cannot run, ever: the NotebookJob fails with this reason and message.
    Refused {
        reason: &'static str,
        message: String,
    },
}

/// What the Job found under the run's name, if any, says of the run; `None`
/// while it is still to be created.
pub(super) fn existing_job(notebook_job: &NotebookJob, job: Option<Job>) -> Option<AppliedJob> {
    let uid = notebook_job.metadata.uid.as_deref();
    let Some(job) = job else {
        // Recorded once the Job was created: it ran, at least in part.
        let created = notebook_job
            .status
            .as_ref()
            .and_then(|status| status.job_name.as_ref())
            .is_some();
        return created.then_some(AppliedJob::Deleted);
    };
    let controller = job
        .metadata
        .owner_references
        .iter()
        .flatten()
        .find(|oref| oref.controller == Some(true));
    if controller.is_some_and(|oref| Some(oref.uid.as_str()) == uid) {
        return Some(AppliedJob::Job(Box::new(job)));
    }
    // A NotebookJob deleted and created again under its name: its old Job
    // awaits the garbage collector, and is no foreign Job.
    let previous = controller.is_some_and(|oref| {
        oref.kind == NotebookJob::kind(&())
            && oref.api_version == NotebookJob::api_version(&())
            && Some(oref.name.as_str()) == notebook_job.metadata.name.as_deref()
    });
    if job.metadata.deletion_timestamp.is_some() || previous {
        return Some(AppliedJob::Stale);
    }
    let name = job.metadata.name.unwrap_or_default();
    Some(AppliedJob::Refused {
        reason: NOTEBOOK_JOB_REJECTED,
        message: format!("Job {name} already exists and is not this NotebookJob's"),
    })
}

impl NotebookJobReconciler {
    /// The run's Job as it stands, once created (see [`existing_job`]).
    pub(super) async fn get_job(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
    ) -> Result<Option<AppliedJob>, kubimo::Error> {
        let namespace = notebook_job.require_namespace()?;
        let name = job_name(notebook_job.name()?);
        let job = ctx.api_namespaced::<Job>(namespace).get_opt(&name).await?;
        Ok(existing_job(notebook_job, job))
    }

    /// Create the Job once; it is never updated or re-created.
    pub(super) async fn create_job(
        &self,
        ctx: &Context,
        notebook_job: &NotebookJob,
        workspace: &Workspace,
        deadline_secs: i64,
    ) -> Result<AppliedJob, kubimo::Error> {
        let namespace = notebook_job.require_namespace()?;
        match ctx
            .api_namespaced::<Job>(namespace)
            .patch(&build_job(
                &ctx.config,
                notebook_job,
                workspace,
                deadline_secs,
            )?)
            .await
        {
            Ok(job) => Ok(AppliedJob::Job(Box::new(job))),
            // The spec is immutable, so a Job refused once is refused for
            // good; retrying would leave the NotebookJob without a condition.
            Err(err) if is_invalid_request(&err) => Ok(AppliedJob::Refused {
                reason: NOTEBOOK_JOB_REJECTED,
                message: match err {
                    kubimo::Error::Kube(kubimo::kube::Error::Api(status)) => status.message,
                    err => err.to_string(),
                },
            }),
            Err(err) => Err(err),
        }
    }
}

/// The Job running the notebook: one container on the marimo image, in the
/// workspace's sandbox backend, co-located with the workspace's slot, with
/// `deadline_secs` to finish in (what is left of `spec.timeoutSecs`).
pub(super) fn build_job(
    config: &Config,
    notebook_job: &NotebookJob,
    workspace: &Workspace,
    deadline_secs: i64,
) -> Result<Job, kubimo::Error> {
    let namespace = notebook_job.require_namespace()?;
    let name = notebook_job.name()?;
    let spec = &notebook_job.spec;
    let workspace_name = &spec.workspace;

    let mut command = cmd!["bash", "/setup/start.sh"];
    if let Some(log_level) = spec.log_level.as_ref() {
        command.extend(cmd!["--log-level", log_level]);
    }
    // `--flag value`, and start.sh takes the value as-is, so a path starting
    // with `-` is still a value.
    command.extend(cmd!["--notebook", spec.notebook]);
    if let Some(module) = spec.module.as_ref() {
        command.extend(cmd!["--module", module]);
    }
    command.push("exec".into());

    let mut env = spec.env.clone().unwrap_or_default();
    env.retain(|var| var.name != NOTEBOOK_JOB_ENV && var.name != NOTEBOOK_ENV);
    env.extend([
        EnvVar {
            name: NOTEBOOK_JOB_ENV.into(),
            value: Some(name.to_string()),
            ..Default::default()
        },
        EnvVar {
            name: NOTEBOOK_ENV.into(),
            value: Some(spec.notebook.clone()),
            ..Default::default()
        },
    ]);

    let container = Container {
        name: NOTEBOOK_CONTAINER.into(),
        image: Some(config.marimo_image.clone()),
        command: Some(command),
        // The workspace root, as the image's own: start.sh runs from it.
        working_dir: Some(slot_volume::WORKSPACE_DIR.into()),
        // Run in the environments the workspace's runners use, so with its
        // sandbox backend, whatever the spec's env says.
        env: Some(with_sandbox_env(
            env,
            workspace.spec.python_runtime.unwrap_or_default(),
        )),
        env_from: spec.env_from.clone(),
        resources: Resources::default()
            .cpu(spec.cpu.clone())
            .memory(spec.memory.clone())
            .into(),
        volume_mounts: Some(vec![
            // The slot read-write: the notebook's environment is synced into
            // its caches (`~/.cache`), which stay on the node, outside the
            // workspace archive, and warm the next run.
            VolumeMount {
                name: SLOT_VOLUME.into(),
                mount_path: slot_volume::MOUNT_DIR.into(),
                ..Default::default()
            },
            // The workspace's files over it, read-only: the run never changes
            // the workspace, so nothing of it is flushed back to the archive.
            VolumeMount {
                name: SLOT_VOLUME.into(),
                mount_path: slot_volume::WORKSPACE_DIR.into(),
                sub_path: Some(workspace_subdir().into()),
                read_only: Some(true),
                ..Default::default()
            },
        ]),
        // kubimo_exec.py writes the verdict there, and nothing else ever
        // becomes the message: never a log tail, which may hold whatever the
        // notebook printed. A run that died without a verdict is classified
        // from its exit and its pod.
        termination_message_policy: Some("File".into()),
        ..Default::default()
    };

    let slot = Volume {
        name: SLOT_VOLUME.into(),
        ..slot_volume::workspace_volume(
            workspace_name,
            false,
            slot_volume::SlotSources::from_workspace(Some(workspace)),
        )
    };

    // Native sidecars: started before the notebook, stopped after it, so they
    // never keep the Job from completing.
    let sidecars = spec.sidecars.as_ref().map(|sidecars| {
        sidecars
            .iter()
            .map(|sidecar| Container {
                restart_policy: Some("Always".into()),
                ..sidecar.clone()
            })
            .collect::<Vec<_>>()
    });

    // Sandboxed like a runner pod (see `runner_pod`): it runs user notebooks.
    let pod_spec = PodSpec {
        init_containers: sidecars,
        runtime_class_name: sandbox_runtime_class(),
        automount_service_account_token: Some(false),
        enable_service_links: Some(false),
        affinity: Some(workspace_affinity::new_pod_affinity(workspace)),
        containers: vec![container],
        volumes: Some(vec![slot]),
        restart_policy: Some("Never".into()),
        ..Default::default()
    };

    Ok(Job {
        metadata: ObjectMeta {
            name: Some(job_name(name)),
            namespace: Some(namespace.to_string()),
            labels: Some(BTreeMap::from([(
                NOTEBOOK_JOB_LABEL.to_string(),
                name.to_string(),
            )])),
            owner_references: Some(vec![notebook_job.static_controller_owner_ref()?]),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(spec.backoff_limit()),
            // A pod Kubernetes takes away (evicted, preempted, its node
            // drained or lost) failed for nothing the notebook did: a new pod
            // runs it, and it does not count against the backoff limit. Needs
            // the restart policy Never, which the pod has.
            pod_failure_policy: Some(PodFailurePolicy {
                rules: vec![PodFailurePolicyRule {
                    action: "Ignore".into(),
                    on_pod_conditions: Some(vec![PodFailurePolicyOnPodConditionsPattern {
                        type_: DISRUPTION_TARGET.into(),
                        status: Some("True".into()),
                    }]),
                    on_exit_codes: None,
                }],
            }),
            // Bounds the whole run, a pod stuck Pending or replaced included.
            active_deadline_seconds: Some(deadline_secs),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(workspace_affinity::workspace_label_map(workspace_name)),
                    ..Default::default()
                }),
                spec: Some(pod_spec),
            },
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// [`slot_volume::WORKSPACE_DIR`] relative to [`slot_volume::MOUNT_DIR`].
fn workspace_subdir() -> &'static str {
    slot_volume::WORKSPACE_DIR
        .strip_prefix(slot_volume::MOUNT_DIR)
        .and_then(|rest| rest.strip_prefix('/'))
        .expect("WORKSPACE_DIR is under MOUNT_DIR")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubimo::k8s_openapi::api::core::v1::{EnvFromSource, SecretEnvSource};
    use kubimo::{
        NotebookJobSpec, Requirement, WorkspaceIndexer, WorkspaceIndexerPod,
        WorkspacePythonRuntime, WorkspaceRestoreFrom, WorkspaceSpec,
    };

    fn notebook_job(spec: NotebookJobSpec) -> NotebookJob {
        let mut notebook_job = NotebookJob::new("bmonj-x", spec);
        notebook_job.metadata.namespace = Some("ns".to_string());
        notebook_job.metadata.uid = Some("uid-1".to_string());
        notebook_job
    }

    fn spec() -> NotebookJobSpec {
        NotebookJobSpec {
            workspace: "bmow-x".to_string(),
            notebook: "verify/verifier.py".to_string(),
            ..Default::default()
        }
    }

    /// A throwaway workspace restored from a published version: credentials
    /// for its seed, and no archive of its own to flush to.
    fn workspace(python_runtime: Option<WorkspacePythonRuntime>) -> Workspace {
        let mut workspace = Workspace::new(
            "bmow-x",
            WorkspaceSpec {
                python_runtime,
                restore_from: Some(WorkspaceRestoreFrom {
                    bucket: "versions".to_string(),
                    key_prefix: Some("competition/v3/".to_string()),
                    ..Default::default()
                }),
                indexer: Some(WorkspaceIndexer {
                    pod: Some(WorkspaceIndexerPod {
                        env_from: Some(vec![EnvFromSource {
                            secret_ref: Some(SecretEnvSource {
                                name: "workspace-s3".to_string(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        workspace.metadata.namespace = Some("ns".to_string());
        workspace
    }

    fn build(spec: NotebookJobSpec) -> Job {
        let deadline = spec.timeout_secs();
        build_job(
            &Config::test_default(),
            &notebook_job(spec),
            &workspace(None),
            deadline,
        )
        .unwrap()
    }

    fn pod_spec(job: &Job) -> &PodSpec {
        job.spec.as_ref().unwrap().template.spec.as_ref().unwrap()
    }

    fn container(job: &Job) -> &Container {
        let pod = pod_spec(job);
        assert_eq!(pod.containers.len(), 1);
        &pod.containers[0]
    }

    fn env<'a>(container: &'a Container, name: &str) -> Vec<Option<&'a str>> {
        container
            .env
            .iter()
            .flatten()
            .filter(|var| var.name == name)
            .map(|var| var.value.as_deref())
            .collect()
    }

    #[test]
    fn sidecars_run_as_native_sidecars_beside_the_notebook() {
        let job = build(spec());
        assert!(pod_spec(&job).init_containers.is_none());

        let proxy = Container {
            name: "proxy".to_string(),
            image: Some("nginx".to_string()),
            ..Default::default()
        };
        let job = build(NotebookJobSpec {
            sidecars: Some(vec![proxy.clone()]),
            ..spec()
        });
        // Still the notebook alone among the containers, so the Job
        // completes with it.
        assert_eq!(container(&job).name, NOTEBOOK_CONTAINER);
        let sidecars = pod_spec(&job).init_containers.as_ref().unwrap();
        assert_eq!(
            sidecars,
            &vec![Container {
                restart_policy: Some("Always".to_string()),
                ..proxy
            }]
        );
    }

    #[test]
    fn the_job_is_named_labelled_and_owned_after_its_notebook_job() {
        let job = build(spec());
        assert_eq!(job.metadata.name.as_deref(), Some("bmonj-x-notebook"));
        assert_eq!(job.metadata.namespace.as_deref(), Some("ns"));
        assert_eq!(
            job.metadata.labels.as_ref().unwrap()[NOTEBOOK_JOB_LABEL],
            "bmonj-x"
        );
        let owner = &job.metadata.owner_references.as_ref().unwrap()[0];
        assert_eq!(owner.kind, "NotebookJob");
        assert_eq!(owner.uid, "uid-1");
        assert_eq!(owner.controller, Some(true));
        // Its pod is one of the workspace's, for the affinity and the sweep.
        let labels = job
            .spec
            .as_ref()
            .unwrap()
            .template
            .metadata
            .as_ref()
            .unwrap()
            .labels
            .as_ref()
            .unwrap();
        assert_eq!(labels, &workspace_affinity::workspace_label_map("bmow-x"));
    }

    #[test]
    fn the_run_is_bounded_by_its_timeout_and_runs_once_by_default() {
        let job = build(spec());
        let job_spec = job.spec.as_ref().unwrap();
        assert_eq!(
            job_spec.active_deadline_seconds,
            Some(NotebookJobSpec::DEFAULT_TIMEOUT_SECS)
        );
        assert_eq!(job_spec.backoff_limit, Some(0));
        assert_eq!(job_spec.ttl_seconds_after_finished, None);
        assert_eq!(pod_spec(&job).restart_policy.as_deref(), Some("Never"));

        let job = build(NotebookJobSpec {
            timeout_secs: Some(90),
            backoff_limit: Some(2),
            ..spec()
        });
        let job_spec = job.spec.as_ref().unwrap();
        assert_eq!(job_spec.active_deadline_seconds, Some(90));
        assert_eq!(job_spec.backoff_limit, Some(2));
    }

    #[test]
    fn the_container_execs_the_notebook_through_start_sh() {
        let job = build(NotebookJobSpec {
            log_level: Some(kubimo::LogLevel::Debug),
            ..spec()
        });
        let container = container(&job);
        assert_eq!(container.name, NOTEBOOK_CONTAINER);
        assert_eq!(
            container.command.as_deref().unwrap(),
            [
                "bash",
                "/setup/start.sh",
                "--log-level",
                "debug",
                "--notebook",
                "verify/verifier.py",
                "exec"
            ]
        );
        assert_eq!(
            container.working_dir.as_deref(),
            Some(slot_volume::WORKSPACE_DIR)
        );
        assert_eq!(
            container.termination_message_policy.as_deref(),
            Some("File")
        );
    }

    /// The caches are writable, the workspace's files are not.
    #[test]
    fn the_workspace_is_mounted_read_only_over_a_writable_slot() {
        let job = build(spec());
        let mounts = container(&job).volume_mounts.as_deref().unwrap();
        assert_eq!(mounts.len(), 2);
        assert_eq!(mounts[0].name, SLOT_VOLUME);
        assert_eq!(mounts[0].mount_path, slot_volume::MOUNT_DIR);
        assert_eq!(mounts[0].read_only, None);
        assert_eq!(mounts[1].name, SLOT_VOLUME);
        assert_eq!(mounts[1].mount_path, slot_volume::WORKSPACE_DIR);
        assert_eq!(mounts[1].sub_path.as_deref(), Some("workspace"));
        assert_eq!(mounts[1].read_only, Some(true));
    }

    /// Restored from `restoreFrom`, with no archive bucket: nothing to flush
    /// the slot back to.
    #[test]
    fn the_slot_is_seeded_from_the_workspaces_restore_source() {
        let job = build(spec());
        let volumes = pod_spec(&job).volumes.as_deref().unwrap();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].name, SLOT_VOLUME);
        let csi = volumes[0].csi.as_ref().unwrap();
        assert_eq!(csi.driver, slot_volume::SLOT_CSI_DRIVER);
        assert_eq!(
            csi.node_publish_secret_ref.as_ref().unwrap().name,
            "workspace-s3"
        );
        let attributes = csi.volume_attributes.as_ref().unwrap();
        assert_eq!(attributes["workspace"], "bmow-x");
        assert_eq!(attributes["seedBucket"], "versions");
        assert_eq!(attributes["seedKeyPrefix"], "competition/v3/");
        assert!(!attributes.contains_key("bucket"), "{attributes:?}");
    }

    #[test]
    fn the_pod_is_sandboxed_like_a_runner_pod() {
        let job = build(spec());
        let pod = pod_spec(&job);
        assert_eq!(pod.runtime_class_name, sandbox_runtime_class());
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.enable_service_links, Some(false));
        assert!(pod.affinity.is_some());
        assert_eq!(
            container(&job).image.as_deref(),
            Some(Config::test_default().marimo_image.as_str())
        );
    }

    #[test]
    fn a_module_runs_in_place_of_the_notebook() {
        let job = build(NotebookJobSpec {
            module: Some("aqora.competitions.evaluate".to_string()),
            ..spec()
        });
        assert_eq!(
            container(&job).command.as_deref().unwrap(),
            [
                "bash",
                "/setup/start.sh",
                "--notebook",
                "verify/verifier.py",
                "--module",
                "aqora.competitions.evaluate",
                "exec"
            ]
        );
    }

    #[test]
    fn the_spec_env_and_resources_reach_the_notebook() {
        let job = build(NotebookJobSpec {
            env: Some(vec![
                EnvVar {
                    name: "AQORA_TOKEN".into(),
                    value: Some("t".into()),
                    ..Default::default()
                },
                EnvVar {
                    name: NOTEBOOK_ENV.into(),
                    value: Some("spoofed.py".into()),
                    ..Default::default()
                },
            ]),
            env_from: Some(vec![EnvFromSource {
                secret_ref: Some(SecretEnvSource {
                    name: "verifier".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            memory: Some(Requirement {
                min: Some("1Gi".parse().unwrap()),
                max: Some("2Gi".parse().unwrap()),
            }),
            cpu: Some(Requirement {
                min: Some("500m".parse().unwrap()),
                max: Some("1".parse().unwrap()),
            }),
            ..spec()
        });
        let container = container(&job);
        assert_eq!(env(container, "AQORA_TOKEN"), [Some("t")]);
        assert_eq!(env(container, NOTEBOOK_ENV), [Some("verify/verifier.py")]);
        assert_eq!(env(container, NOTEBOOK_JOB_ENV), [Some("bmonj-x")]);
        assert_eq!(
            container.env_from.as_deref().unwrap()[0]
                .secret_ref
                .as_ref()
                .unwrap()
                .name,
            "verifier"
        );
        let resources = container.resources.as_ref().unwrap();
        assert_eq!(resources.requests.as_ref().unwrap()["memory"].0, "1Gi");
        assert_eq!(resources.limits.as_ref().unwrap()["memory"].0, "2Gi");
        assert_eq!(resources.requests.as_ref().unwrap()["cpu"].0, "500m");
        assert_eq!(resources.limits.as_ref().unwrap()["cpu"].0, "1");
    }

    #[test]
    fn notebook_jobs_run_the_workspaces_sandbox_backend() {
        use crate::controllers::runner_pod::SANDBOX_ENV;
        for (python_runtime, backend) in
            [(None, "uv"), (Some(WorkspacePythonRuntime::Conda), "pixi")]
        {
            let job = build_job(
                &Config::test_default(),
                &notebook_job(spec()),
                &workspace(python_runtime),
                60,
            )
            .unwrap();
            assert_eq!(
                env(container(&job), SANDBOX_ENV),
                [Some(backend)],
                "{python_runtime:?}"
            );
        }
    }
    #[test]
    fn the_job_gets_the_deadline_it_is_given() {
        let job = build_job(
            &Config::test_default(),
            &notebook_job(spec()),
            &workspace(None),
            1234,
        )
        .unwrap();
        assert_eq!(
            job.spec.as_ref().unwrap().active_deadline_seconds,
            Some(1234)
        );
    }

    /// An eviction or preemption gets a new pod, and does not use up the
    /// backoff limit.
    #[test]
    fn a_disrupted_pod_is_ignored_by_the_job() {
        let job = build(spec());
        let job_spec = job.spec.as_ref().unwrap();
        let rules = &job_spec.pod_failure_policy.as_ref().unwrap().rules;
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].action, "Ignore");
        let conditions = rules[0].on_pod_conditions.as_deref().unwrap();
        assert_eq!(conditions[0].type_, DISRUPTION_TARGET);
        assert_eq!(conditions[0].status.as_deref(), Some("True"));
        // A pod failure policy needs it.
        assert_eq!(pod_spec(&job).restart_policy.as_deref(), Some("Never"));
    }

    fn found(owner: Option<(&str, &str, &str)>, deleting: bool) -> Option<Job> {
        let mut job = build(spec());
        job.metadata.owner_references = owner.map(|(kind, name, uid)| {
            vec![
                kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                    api_version: NotebookJob::api_version(&()).into_owned(),
                    kind: kind.to_string(),
                    name: name.to_string(),
                    uid: uid.to_string(),
                    controller: Some(true),
                    ..Default::default()
                },
            ]
        });
        if deleting {
            job.metadata.deletion_timestamp = Some(
                kubimo::k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    "2026-09-24T12:00:00Z".parse().unwrap(),
                ),
            );
        }
        Some(job)
    }

    /// Found under the run's name, or recorded as created: the run is past
    /// creating its Job, and the Workspace no longer gates it.
    #[test]
    fn a_job_once_created_is_found_or_reported_deleted() {
        let mut nj = notebook_job(spec());
        assert!(existing_job(&nj, None).is_none());
        assert!(matches!(
            existing_job(&nj, found(Some(("NotebookJob", "bmonj-x", "uid-1")), false)),
            Some(AppliedJob::Job(_))
        ));
        // Ours, even while it goes.
        assert!(matches!(
            existing_job(&nj, found(Some(("NotebookJob", "bmonj-x", "uid-1")), true)),
            Some(AppliedJob::Job(_))
        ));
        nj.status = Some(kubimo::NotebookJobStatus {
            job_name: Some("bmonj-x-notebook".to_string()),
            ..Default::default()
        });
        assert!(matches!(existing_job(&nj, None), Some(AppliedJob::Deleted)));
    }

    /// A NotebookJob deleted and created again under its name finds the old
    /// one's Job awaiting the garbage collector: it waits for it to go.
    #[test]
    fn a_previous_notebook_jobs_job_is_waited_out() {
        let nj = notebook_job(spec());
        for (owner, deleting) in [
            (Some(("NotebookJob", "bmonj-x", "uid-0")), false),
            (Some(("NotebookJob", "bmonj-x", "uid-0")), true),
            (Some(("CacheJob", "bmonj-x", "uid-0")), true),
            (None, true),
        ] {
            assert!(
                matches!(
                    existing_job(&nj, found(owner, deleting)),
                    Some(AppliedJob::Stale)
                ),
                "{owner:?} {deleting}"
            );
        }
    }

    #[test]
    fn a_foreign_job_is_refused() {
        let nj = notebook_job(spec());
        for owner in [
            None,
            Some(("CacheJob", "bmonj-x", "uid-0")),
            Some(("NotebookJob", "other", "uid-0")),
        ] {
            assert!(
                matches!(
                    existing_job(&nj, found(owner, false)),
                    Some(AppliedJob::Refused {
                        reason: NOTEBOOK_JOB_REJECTED,
                        ..
                    })
                ),
                "{owner:?}"
            );
        }
    }

    /// The exit statuses here are kubimo_exec.py's own: read them from the
    /// script, so neither side changes without the other.
    #[test]
    fn the_exit_statuses_match_kubimo_exec() {
        let script = include_str!("../../../../docker/app/kubimo_exec.py");
        let value = |name: &str| -> i32 {
            let prefix = format!("{name} = ");
            let line = script
                .lines()
                .find(|line| line.starts_with(&prefix))
                .unwrap_or_else(|| panic!("{name} not in kubimo_exec.py"));
            let value = line[prefix.len()..].split('#').next().unwrap().trim();
            value
                .parse()
                .unwrap_or_else(|_| panic!("{name} = {value:?} is not a literal"))
        };
        assert_eq!(value("EXIT_NOT_FOUND"), EXIT_NOT_FOUND);
        assert_eq!(value("EXIT_ENVIRONMENT"), EXIT_ENVIRONMENT);
        assert_eq!(value("EXIT_TRANSIENT"), EXIT_TRANSIENT);
        assert_eq!(value("EXIT_KILLED"), EXIT_KILLED);
    }
}
