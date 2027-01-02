# Package Lifecycle

The agent runs Rhai scripts for each operation (`install`, `delete`, `reconfigure`,
`backup`, `restore`). This page describes the orchestration, the phases, and the
extension points. The reference scripts are in
[`agent/scripts/{system,service,tenant}/`](../../../agent/scripts/).

## General orchestration

Each operation has an orchestrator script (`install.rhai`, `delete.rhai`, …) that:

1. runs an optional `<op>_pre` hook;
2. processes each **phase** that is present (based on whether the corresponding directory exists);
3. reloads the instance from the API between phases (to see updated statuses);
4. runs an optional `<op>_post` hook;
5. updates the final status (`set_status_ready`).

The `import_run(name, …)` mechanism imports and runs `name::run(...)` if it exists,
and silently ignores missing modules/functions — this is what makes phases and hooks
optional.

## Installation phases

```mermaid
flowchart LR
    PRE[install_pre hook] --> B[befores]
    B --> V[vitals]
    V --> T[tofu]
    T --> IF[init_from]
    IF --> O[others]
    O --> SC[scalables]
    SC --> P[posts]
    P --> POST[install_post hook]
    POST --> READY[set_status_ready]
```

Application order (tenant — `agent/scripts/tenant/install.rhai`):

| # | Phase | Directory | Typical content | Status updated |
|---|---|---|---|---|
| 1 | befores | `befores/` | init jobs, prerequisite secrets | `status.befores` |
| 2 | vitals | `vitals/` | PVC, persistent data | `status.vitals` |
| 3 | tofu | `tofu/` | OpenTofu/Terraform resources | `status.tfstate` |
| — | init_from | — | restore if first install + `initFrom` | — |
| 4 | others | `others/` | Service, ConfigMap, Ingress, Role… | `status.others` |
| 5 | scalables | `scalables/` | Deployment, StatefulSet… | `status.scalables` |
| 6 | posts | `posts/` | final actions | `status.posts` |
| — | backup | — | `schedule_backup` or `delete_backup` | — |

After the phases, if the instance has `vitals` and backup is enabled (`use_backup`)
and a `backup-settings` secret exists, a `schedule_backup` is set; otherwise any
existing backup is removed.

## Uninstallation phases

`delete.rhai` proceeds in **reverse order** and relies on the `status` lists
(not the package content) to determine what to remove:

```mermaid
flowchart LR
    PRE2[delete_pre hook] --> P[posts]
    P --> SC[scalables]
    SC --> T[tofu]
    T --> O[others + delete_backup]
    O --> V[vitals]
    V --> B[befores]
    B --> POST2[delete_post hook]
```

Each sub-script (`delete_others`, `delete_vitals`, …) iterates over `instance.status.<phase>`,
retrieves each object via `k8s::resource(...)`, deletes it, and waits for it to disappear
(`wait_deleted`, 5 min timeout). `NotFound` errors are tolerated.

> The `status` is the source of truth for *what was directly created*: even if the package
> content changes, the uninstallation knows what to destroy as long as the `status` is
> available. However, the `status` alone is **not** sufficient to guarantee a complete
> cleanup: the package's `delete_*` hooks (see below) remove resources created
> *indirectly* — typically by a third-party operator driven by the package — that do not
> carry the instance's ownership markers. A delete without the package image (and therefore
> without its hooks) is inherently *best-effort* and may leave residual resources.
> See the tenant→service limitation in [Troubleshooting](../operations/troubleshooting.md).

### Final backup before deletion

Before any stage runs, the deletion lane calls `pre_delete_backup::run(instance, context)`
(`scripts/lib/pre_delete_backup.rhai`). When the instance has `vitals`, scheduled backups
are enabled (`use_backup`) and the `backup-settings` Secret exists, it creates a dedicated
Job `<appslug>-pre-delete-backup` — reusing the `jobTemplate` of the `<appslug>-backups`
CronJob as-is — and **blocks the deletion** until that Job reports `Complete=True` or
`Failed=True` (a failed Job never loops the wait; the lane raises, sets the `Backuped=False`
status and a Warning event). The lane is replayable: an existing Job owned by the instance
is waited on, never duplicated; a completed one lets the lane through.

To skip the backup and proceed with the deletion anyway, set the annotation
`vynil.solidite.fr/skip-backup-on-delete: "true"` on the instance (a warning is logged).

While the deletion waits for a backup Job, the instance carries the condition `Backuped=False` and
a `BackupPending` event naming that Job: check its Pod if it does not start. The backup CronJob is
suspended during that time. A namespace that cannot be read stops the deletion, and an existing
backup CronJob is enough to require the backup.

### Backup before an upgrade

When the package version changes (downgrades included), and under the same conditions as the
backup before deletion, the install lane backs up the vitals **before changing anything**, with a
Job `<appslug>-pre-upgrade-backup`. If that backup fails, the upgrade is blocked and the instance
stays on its previous version. An install that fails and is retried keeps the first backup.

To go ahead anyway, set `vynil.solidite.fr/skip-backup-on-upgrade: "<target version>"` on the
instance: the annotation only applies to that version.

## Extension points (hooks)

For each phase and each operation, `*_pre`/`*_post` hooks can be provided by
the package in `scripts/`:

- `install_pre.rhai`, `install_post.rhai`
- `install_befores_pre.rhai`, `install_befores_post.rhai`, … (likewise for vitals/others/scalables/posts)
- `install_<phase>_add.rhai` — adds objects to a phase in addition to the templates
- `delete_pre.rhai`, `delete_post.rhai`, and the `delete_<phase>_pre/post` variants
- `context_extra.rhai` — enriches the context with **derived** values before any
  rendering (the result is exposed under `context.extra`)
- `context.rhai` / `context_tenant.rhai` / `context_service.rhai` — build the execution
  context (variables available to templates and scripts)

A hook receives `(instance, context[, args])` and can return a `map` to enrich the
`context` returned to subsequent phases.

### Proven hook patterns

Some recurring patterns observed in production packages:

- **`context_extra.rhai` as the sole computation point**: replica count derived from the
  namespace HA mode, storage class selection, conditional feature activation based on the
  presence of a CRD (`context.cluster.crds.contains(...)`), discovery of services provided
  by other packages (`resolv_service`). Templates remain purely declarative.
- **`delete_vitals_pre.rhai` to prepare for destruction**: for example, switching a
  replicated database back to single-replica mode (by patching the third-party operator
  resource) before destroying the volumes, to avoid quorum deadlocks.
- **`delete_vitals_post.rhai` to purge indirect resources**: explicitly deleting PVCs
  created by a StatefulSet or a third-party operator (which do not belong to the instance
  in terms of Vynil ownership markers), then waiting for them to disappear (`wait_deleted`).
  Without this hook, an uninstallation would leave these volumes orphaned.
- **`install_<phase>_add.rhai` for non-templatizable objects**: objects whose list depends
  on an option (one PVC per element of a list, for example).

These patterns show why the package image is required for deletion: only its hooks know
how to undo what the installation caused indirectly.

## Other operations

| Operation | Script | Role |
|---|---|---|
| `reconfigure` | `reconfigure.rhai` | Recomputes and reapplies without reinstalling everything (following an options change). |
| `backup` | `backup.rhai` + `backup_run.rhai` + `backup_prepare_*` | Backup of vitals with rustic, in the restic format, (PostgreSQL, MySQL, MongoDB, Redis, secrets). |
| `restore` | `restore.rhai` + `restore_run.rhai` + `restore_*` | Restore from a snapshot. |
| `maintenance_start` / `maintenance_stop` | — | Puts the application on pause (scale down) for data operations. |

## Backup content and retention

The agent backs up and restores with `rustic`, using the `restic` repository format: existing
repositories are reused as they are. `restic` stays in the image for package scripts that call
it with `s3_url` and `restic_args`. `rustic` takes no lock and ignores `restic` locks: do not
run a `restic` prune on a repository while it is in use.

### What belongs in `vitals/`

The backup saves the vitals of these kinds: `PersistentVolumeClaim`, `Secret`, `Cluster`
(CloudNativePG), `MariaDB`, `NdbCluster`, `MongoDBCommunity`, `Dragonfly`, `RedisCluster`
and `RedisSentinel`. Any other kind is **not** saved: the backup logs a warning naming the
kind and the object.

Only put in `vitals/` the Secrets tied to the data, such as encryption or signing keys:
without them the restored data cannot be read. Credentials that are regenerated at install
time belong in `befores/` or `others/`. A restore writes the saved values back over the new
ones, so an old credential would replace the one the freshly installed application uses.

### Retention

Once a backup is written and checked, `rustic forget … --prune` removes the snapshots that
fall outside the retention policy. It is **enabled by default** and deletes them
permanently. The `backup-settings` Secret configures it:

| Key | Default | Meaning |
|---|---|---|
| `RESTIC_MAX_DAYLY` | `7` | daily snapshots kept (note the spelling) |
| `RESTIC_MAX_WEEKLY` | `5` | weekly snapshots kept |
| `RESTIC_MAX_MONTHLY` | `12` | monthly snapshots kept |
| `RESTIC_MAX_YEARLY` | `4` | yearly snapshots kept |
| `RESTIC_PRUNE` | enabled | `"false"` disables the retention |

A failed prune logs a warning and does not fail the backup Job. A package that replaces the
whole backup with its own `backup.sh` is not pruned: retention is then up to that script.

### Failed backup Jobs

Kubernetes keeps the last failed Job of a CronJob (`failedJobsHistoryLimit: 1`) even after
successful backups: the failure stays signalled indefinitely, and its logs — often the only
trace of why a backup failed — remain readable in the Job's Pods.

After every successful backup, the agent deletes the older failed backup Jobs of the same
instance (and, by propagation, their Pods), so a failure is only ever kept until the next
success. If you need the logs of a failed backup, read them before the next successful
backup runs. The cleanup never deletes a successful, active, newer, or differently-scoped
(`restore`, other instance) Job, and never fails the backup itself.

## Reusable library

`agent/scripts/lib/` provides shared functions:

- `gen_package.rhai` — template generation (see [Generation](../gen-package.md))
- `secret_dockerconfigjson.rhai` — reading imagePull secrets
- `scan_harbor.rhai` — listing Harbor repositories
- `backup_context.rhai`, `wait.rhai`, `storage_class.rhai`, `resolv_service.rhai`,
  `install_from_dir.rhai`, `tofu_gen.rhai`, …

These functions are covered by regression tests (see [Package tests](../tooling/test.md)
and the `agent/tests/rhai_*.rs` suite).
