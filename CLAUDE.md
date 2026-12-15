# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Overview

kubimo is a Kubernetes operator for running [marimo](https://marimo.io) Python notebooks — our fork, whose kernels each run in a per-notebook environment built from the notebook's PEP 723 header by uv or pixi, as the workspace's runtime selects (conda dependencies, under `[tool.pixi.dependencies]`, need pixi). It defines CRDs (group `kubimo.aqora.io/v1`) for notebook workspaces and runners, a controller that reconciles them into Pods/Services/Jobs and routes (Ingresses and/or Gateway API HTTPRoutes), and a per-node agent (CSI driver) that serves each workspace a slot on the node's shared data volume, with S3 as the source of truth for workspace files.

## Commands

```bash
cargo build                          # builds kubimo-controller (default workspace member)
cargo run                            # run the controller against current kubeconfig
cargo test --workspace               # unit tests
cargo test -p kubimo <name>          # single test by name filter
cargo fmt --all && cargo clippy --workspace
```

Integration tests (`api/tests/integration.rs`) are all `#[ignore]`d because they need a live cluster; they apply CRDs and create/delete namespaces:

```bash
cargo test -p kubimo --test integration -- --ignored
```

### Local development against minikube

From the README — set up the environment (example `.envrc`):

```bash
export RUST_LOG=info
export KUBIMO__RUNNER_STATUS__RESOLUTION__METHOD="Ingress"
export KUBIMO__RUNNER_STATUS__RESOLUTION__HOST="http://$(minikube ip):31439"
export KUBIMO__INGRESS_ENABLED=false                  # route runners with Gateway API only
export KUBIMO__GATEWAY__NAME=kubimo                   # the Gateway setup-minikube.sh creates
export KUBIMO__GATEWAY__NAMESPACE=envoy-gateway-system
export BUILDX_BAKE_FILE="docker-bake.hcl:docker-bake.dev.hcl"
export KUBIMO__MARIMO_IMAGE="ghcr.io/aqora-io/kubimo-marimo:dev"
export KUBIMO__AGENT_IMAGE="ghcr.io/aqora-io/kubimo-agent:dev"   # ImportJob fetch step
```

```bash
scripts/setup-minikube-dev                                 # minikube + Envoy Gateway + MinIO + node agent
docker buildx bake marimo agent                            # build marimo + agent images (:dev tag via bake.dev file)
minikube image load ghcr.io/aqora-io/kubimo-marimo:dev
minikube image load ghcr.io/aqora-io/kubimo-agent:dev
cargo run -p kubimo --example apply_crds                   # apply CRDs to the cluster
cargo run                                                  # run controller
kubectl apply -f examples/basic.yaml                       # create example Workspace + Runners
# then visit $(minikube ip):31439/workspace/edit
```

CRD schema changes require re-running `apply_crds` against the cluster.

### Docker images

`docker buildx bake` targets: `controller` (Dockerfile.controller), `marimo` (Dockerfile.marimo) and `agent` (Dockerfile.agent), plus the non-default `marimo-test` (builds the `marimo` image through its `test` stage, which runs the whole `docker/app` suite, `image`-marked tests included, against the real pixi/uv and the fork wheel the image ships; output is `cacheonly`, so nothing is pushed). The marimo image builds marimo from the aqora-io fork — the git ref is pinned in the `MARIMO_GIT` variable in `docker-bake.hcl`; "update marimo" means bumping that pin. To build against a local fork checkout instead, export its tree to a directory and point the `marimo-src` context at it: `docker buildx bake marimo --allow=fs.read=<dir> --set marimo.contexts.marimo-src=<dir>`. `docker/setup/` holds the files baked into the marimo image (start.sh, kubimo-uv, seed-notebook.py, system-requirements.txt); `docker/app/` holds the Python that runs inside it (cache.py, kubimo_import.py, kubimo_exec.py, kubimo_migrate.py, kubimo_walk.py, kubimo_prebuild_overlay.py). The workspace template a new workspace is seeded from (readme.py, `.ignore`, `.secrets`) lives in the `aqora-template` crate of the aqora-io/cli repo and is rendered by the platform, not by this repo.

## Architecture

### Crates

- `api/` (crate name **`kubimo`**) — CRD type definitions plus a typed client wrapper. Features: `client` + `runtime` (default), `ws`. Examples: `apply_crds`, `print_crds`.
- `controller/` (**`kubimo-controller`**, default member) — the operator binary.
- `indexer/` — library the agent links against (no binary): watches the workspace directory, parses notebooks with tree-sitter-python, uploads files/metadata + a `manifest.json` (archive manifest) to S3 via `object_store`, writes `WorkspaceDirectory` CRs, and restores tracked files from such an archive (used by `spec.restoreFrom`). Secret paths — the workspace `.env` (always) plus anything matched by a gitignore-syntax `.secrets` file in the workspace root — never become archive entries or `WorkspaceDirectory` listings; they are exported to a separate `secrets.json` object next to the manifest (env keys/values + inline file contents, 1 MiB/file cap), with a names-only section in the manifest, and restored according to `restoreFrom.secrets`.
- `agent/` — per-node DaemonSet binary: a CSI driver that provisions each workspace an XFS-project-quota'd slot on the node data volume (reflinked from a node template at `/data/template`, staged once per node from the marimo image's `/home/me`, with the kernel overlays of both backends pre-built on the node), hydrates it from S3 on publish, flushes it back on unpublish, and serves warm-pool claims. Its `s3-get` subcommand is also what an ImportJob's fetch containers run.
- `notebook_meta/` — serde types for marimo notebook metadata (shared by indexer / written to S3).
- `json-patch-macros/` — `patch!`/`path!`/`add!`/`put!`… macros for building JSON patches used in reconcilers.

### CRDs (`api/src/crd.rs`)

All defined with `#[derive(CustomResource, JsonSchema, ...)]` + `#[kube(...)]`, with CEL validation rules attached in the kube attribute:

- **Workspace** (`bmow`) — persistent notebook workspace. The Workspace reconciler does not directly provision storage resources: its files live in S3 (`spec.indexer` names the bucket/keyPrefix) and its slot is carved out of the node data volume by the agent when a runner's inline CSI volume is published, so the controller only materializes status (`Ready` means "nothing left to provision"). `spec.storage.max` is the slot's hard quota. `spec.pythonRuntime` (`Uv` | `Conda`; absent = `Uv`; immutable, compared resolved) selects the marimo sandbox backend every runner and cache job of the workspace uses: `Uv` runs `--sandbox=uv` (PyPI only, the fastest environments), `Conda` runs `--sandbox=pixi` (conda and PyPI). It reaches the pod as `KUBIMO_SANDBOX` (start.sh maps it to `--sandbox=`), and `status.pythonRuntime` records the resolved value. `spec.restoreFrom` (`{bucket, keyPrefix, pod.env, secrets}`) seeds a new workspace's tracked files from an indexer S3 archive — works even after the source workspace was deleted, but requires the archive was written with `uploadContent: true` (see `examples/restore.yaml`). `restoreFrom.secrets` (`Values` | `NamesOnly`, default `NamesOnly`) controls whether the archive's secrets come back with values or as empty `.env` placeholders; the mode reaches the agent as the `seedSecrets` volume attribute.
- **Runner** (`bmor`) — one marimo process (`spec.command`: Edit / Run / Render) in a workspace (`spec.workspace`). Reconciles into Pod + Service + routes (Ingress and/or HTTPRoute, see "Routing" below). Not reconciled until its Workspace is Ready; owned by the Workspace. A Run runner serves every session of a notebook from one marimo app host (marimo's experimental `isolate_apps`, which start.sh writes into the slot's marimo config); `KUBIMO_ISOLATE_APPS=false` in its env opts out. Optional `spec.pool` names a Pool to claim a pre-booted warm pod from (best-effort: any ineligibility falls back to a cold start). A claimed runner serves the pod's pre-minted base-url/token — consumers must read `status.claim.{ingressPath,token}` instead of `spec.ingress.path`/`spec.token`.
- **Pool** (`bmop`) — a fleet of pre-booted warm runner pods (marimo already serving on an anonymous, template-seeded slot). Claim protocol constants + `PoolClaim` payload live in `api/src/pool.rs`; the claim itself is a `test`-guarded JSON patch flipping the `kubimo.aqora.io/pool-state` label, the agent hydrates, waits for the pod to report its claim-time legacy migration done (`KUBIMO_MIGRATION_MARKER`, so no session plans a notebook before its header exists), then acks via `kubimo.aqora.io/claim-state`. Each warm pod gets its own Service and routes (named after it) at mint, so the proxy has programmed the route long before a claim: an Ingress (`service-upstream`, created once and never re-applied) while Ingresses are on, an HTTPRoute (re-applied every pool pass) while a Gateway is set. The Service selects only `kubimo.aqora.io/route`, which the runner reconciler adds to the pod at the ack. A pod claimed under an older controller (no `warm-route` annotation) still gets the runner's routes instead — never both: ingress-nginx refuses duplicate paths, and Gateway API silently lets the oldest of two matching HTTPRoutes win. Pool names are DNS-1035 labels of at most 54 characters (CEL). Edit/Run only (CEL-enforced). `spec.pythonRuntime` (absent = `Uv`, immutable) fixes the backend its warm pods boot with; a runner claims only from a pool of its workspace's runtime and otherwise cold-starts. See `examples/pool.yaml`; only create Pools after the agent DaemonSet and marimo image with pool support are rolled (skew wedges warm pods or skips post-claim dependency sync).
- **CacheJob** (`bmocj`) — a Job that runs each of a workspace's notebooks in its own sandbox environment, built by the workspace's backend, to write the render caches marimo-ssr serves from; building those environments along the way pre-warms them for the next kernel that opens the notebook.
- **ImportJob** (`bmoij`) — imports up to 100 files (`spec.files[]`: `input.s3 {bucket, key, secretName}` (required), `output.path` relative to the workspace root, unique) into a Workspace's slot, so live editors see them and the indexer syncs them. A file is copied as-is, or with `convert: true` converted into a marimo notebook as `marimo convert` does (input key `.ipynb`/`.md`/`.qmd`/`.py`, output `.py`; markdown gains the `import marimo as mo` its cells need). The Job (`<name>-import`, labelled `kubimo.aqora.io/import-job`, the only Jobs the controller watches for it) splits the credentials from the untrusted files: one `fetch-<n>` init container per distinct Secret, on the agent image (`KUBIMO__AGENT_IMAGE`), runs `s3-get` into an emptyDir with `envFrom` that Secret, then an `import` container on the marimo image runs `/app/kubimo_import.py` with no credentials, gVisor-sandboxed and uv offline. All or nothing: every file is converted, its path checked and its content staged before any is written. Runs once (spec immutable, no retries, 600s deadline, 1 GiB of staged inputs); `status.conditions` gets exactly one terminal `Complete`/`Failed` (constants in `api/src/conditions.rs`). A Failed reason says where it failed — `FetchFailed`/`ImportFailed` (with the container's termination message, which `s3-get` and the importer write sanitized), `SecretNotFound` (checked before the Job is created, after a minute's grace for a Secret applied alongside), fetch containers with fixed requests/limits, `JobRejected` (a 422 on the Job create is terminal, not retried) — or is Kubernetes' (`DeadlineExceeded`); admission refuses what would only fail later (bad `secretName`, min > max, keys the S3 client would rewrite).
- **NotebookJob** (`bmonj`) — runs one notebook (`spec.notebook`, a `.py` path relative to the workspace root, CEL-checked, `$` refused since Kubernetes expands `$(VAR)` in commands and env values) of `spec.workspace` (an object name, CEL-checked) once, to completion, as a Job (`<name>-notebook`, labelled `kubimo.aqora.io/notebook-job`): `start.sh exec` runs `/app/kubimo_exec.py`, which syncs the notebook's environment with the workspace's backend and runs it as a script from the workspace root, stopping at the first cell that raises — or, with `spec.module` (a dotted module name, CEL-checked), runs `python -m <module> <notebook>` in that environment instead, for a caller that imports the notebook's definitions and drives them (a `SystemExit("why")` becomes the termination message verbatim). The slot is mounted read-write at `/home/me` (environment caches) with the workspace's files over it read-only (a `subPath` mount), so a run never changes the workspace; for a pinned run of a published version, the creator points it at a throwaway Workspace with `restoreFrom` that archive and an `indexer` with credentials only (no `bucket`: seeded, never flushed), see `examples/notebook-job.yaml`. Spec: `env`/`envFrom` (plus `KUBIMO_NOTEBOOK_JOB`/`KUBIMO_NOTEBOOK`), `sidecars` (run as native sidecars — init containers with `restartPolicy: Always`, Kubernetes ≥ 1.29 — so they start before the notebook and never keep the Job from completing; one kubelet can't pull or create fails the run like the notebook's own container would), `cpu`/`memory`, `timeoutSecs` (default 3600: the whole budget from creation or `startAfter`, so the wait for the Workspace to be Ready, then the Job's `activeDeadlineSeconds` is what that wait left, at least 60s), `backoffLimit` (default 0), `startAfter`; immutable. The Job has a `podFailurePolicy` that `Ignore`s a pod failed with a `DisruptionTarget` condition (eviction, preemption, node drain/loss): a new pod reruns the notebook, outside `backoffLimit`. Status: `jobName`, `startTime`, `completionTime`, and exactly one terminal `Succeeded` (reason `Completed`) / `Failed` condition (constants in `api/src/conditions.rs`). A Failed reason comes from kubimo_exec.py's exit status with its termination message (`NotebookError` 1, `NotebookNotFound` 3, `EnvironmentFailed` 4, `TransientError` 75 — module mode only, the module's summary written to `$KUBIMO_SUMMARY_FILE`, which also stands over the generic message for any other `sys.exit(n)` —, `OOMKilled` 137 with kubimo_exec's message; the cell, exception and line; `terminationMessagePolicy: File`, so a log tail never becomes the message; 2 KiB; the `EXIT_*` values are pinned by a test in `apply_job.rs` that reads the script), from the runtime (`OOMKilled` when the container's terminated reason says so; a bare SIGKILL, with no verdict, is never `OOMKilled`), from the pod (`Disrupted` — evicted/preempted/node lost or shut down, `DisruptionTarget`, `ContainerStatusUnknown`, or a signal exit without a verdict; `ImagePullFailure` after 5 minutes, `ContainerConfigError` after 1, `NotStarted` after 10 — unschedulable, volumes not mounting, `StartError` — the Job is then deleted, before the failure is written; also from the controller, for a run whose Job was not created within `timeoutSecs` though its Workspace was Ready), the Job (`DeadlineExceeded` once started, `BackoffLimitExceeded`), or the controller (`WorkspaceMissing` after a minute, `WorkspaceNotReady` after `timeoutSecs` — both only until the Job exists: the Workspace gates nothing after —, `JobRejected` — a Job of its name it does not own, but for one deleting or left by an earlier NotebookJob of the same name, which it waits out —, `JobDeleted` — never re-created). The Workspace is its controller owner, or a plain owner if something else already controls it. No TTL: like the other jobs, its Job lives until the NotebookJob (or its Workspace) is deleted.
- **WorkspaceDirectory** (`bmowd`) — directory listing + file metadata. Written by the **indexer**, not the controller (the controller only attaches owner references).

`all_crds()` returns the full set; factory helpers like `Workspace::new_runner()` set owner references.

### Controller (`controller/src/`)

`main.rs` spawns nine controller loops with graceful shutdown: `workspace`, `workspace_directory`, `runner`, `runner_status`, `cache_job`, `import_job`, `notebook_job`, `budget`, `pool` (under `controllers/`).

- Reconcilers implement the `Reconciler` trait (`apply`/`cleanup`, `reconciler.rs`) and are wrapped via `ReconcilerExt` in a Tower stack: tracing → backoff → finalizer (`service.rs`). All cleanup goes through finalizers.
- Each resource's reconcile logic is split into `apply_*.rs` files (e.g. `controllers/runner/apply_pod.rs`); steps for a resource run concurrently with `join_all`.
- `runner_status` is poll-based, not watch-based: it hits the marimo HTTP API and writes `status.lastActive` / `status.marimoVersion`. Endpoint resolution is configured via `StatusCheckResolution`: `ServiceDns` (default, in-cluster) or `Ingress { host }` (used for local dev, where the controller runs outside the cluster).
- `workspace_affinity.rs`: all pods of a workspace get pod-affinity to the same node (its slot lives on one node's data volume).
- Config (`config.rs`) loads env vars with prefix `KUBIMO` and `__` separator, e.g. `KUBIMO__MARIMO_IMAGE`, `KUBIMO__AGENT_IMAGE`, `KUBIMO__RUNNER_STATUS__RESOLUTION__METHOD`.
- Routing: `ingress.rs` builds a route's Ingress and `http_route.rs` its HTTPRoute from the same `RouteParams`; `ingress_enabled` and `gateway` in the config pick which are written (README "Routing: Ingress vs Gateway API"). `HTTPRoute` is a minimal local type, not the `gateway-api` crate, because that crate would bump `Cargo.lock` and roll the agent (see below).

### API client layer (`api/src/`)

`Client`/`ClientBuilder` wrap `kube::Client`; `Api<T>` wraps `kube::Api` with apply-style `patch()` (strips system/status fields), `patch_json`, and filtered list streams. Common extension traits (`ObjectMetaExt`, `ResourceOwnerRefExt`, …) live in the prelude. Typed quantities (`StorageQuantity`, `CpuQuantity`, `Requirement<T>` min/max) wrap `k8s_openapi::Quantity`.

### Helm chart (`charts/kubimo-controller/`)

Deploys the controller (Deployment + ClusterRole/Binding + ServiceAccount). `templates/crds.json` is **generated in CI** from the Rust types via `cargo run -p kubimo --example print_crds -- --helm-if .Values.crds.enabled` — never hand-edit chart CRDs; change `api/src/crd.rs` instead. Charts are published by the `cd.yaml` workflow with chart-releaser.

## Releases & conventions

- Version lives in the root `Cargo.toml` `[workspace.package]`. A release commit (`chore: release vX.Y.Z`) bumps it together with `charts/kubimo-controller/Chart.yaml` (`version` and `appVersion`).
- **Agent rolls are expensive; keep controller features inside `controller/`.** The agent image is tagged by a content hash of `agent api indexer notebook_meta json-patch-macros Cargo.toml Cargo.lock docker/Dockerfile.agent` (`scripts/agent-image-rev`). Any edit there, even a doc comment under `api/` or a `Cargo.lock` change from a new dependency, moves the tag, and the next release rolls the agent DaemonSet, which wipes every node's data volume and restarts every runner. For a controller-only change, add no dependencies, leave `api/` alone, and check that `scripts/agent-image-rev` prints the same hash as on trunk.
- Commit messages follow Conventional Commits with optional scope: `feat(controller): ...`, `fix:`, `build:`, `chore:`, `test:`.
