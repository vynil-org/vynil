use std::time::Duration;

use anyhow::Result;
use kube::{
    Api, Client,
    api::{ListParams, LogParams, Patch, PatchParams},
};
use serde_json::Value;

use super::{
    diag::DiagClient,
    types::{
        DeleteWaitOutcome, JobRun, JobStatus, JobWaitOutcome, JukeBox, ServiceInstance, SystemInstance,
        TenantInstance,
    },
};

pub struct VynilClient {
    client: Client,
    pub vynil_namespace: String,
}

impl std::fmt::Debug for VynilClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VynilClient")
            .field("vynil_namespace", &self.vynil_namespace)
            .finish_non_exhaustive()
    }
}

impl VynilClient {
    /// Create a new `VynilClient` connected to the in-cluster Kubernetes API.
    ///
    /// # Errors
    ///
    /// Returns an error if the kube client cannot be initialised
    /// (e.g. running outside a cluster without a valid kubeconfig).
    pub async fn new(vynil_namespace: String) -> Result<Self> {
        let client = Client::try_default().await?;
        Ok(Self {
            client,
            vynil_namespace,
        })
    }

    /// Build a `VynilClient` around an already constructed kube client.
    ///
    /// Lets callers (notably tests) provide a client that does not depend on
    /// ambient kubeconfig or in-cluster discovery.
    #[must_use]
    pub const fn from_client(client: Client, vynil_namespace: String) -> Self {
        Self {
            client,
            vynil_namespace,
        }
    }

    /// Client of the diagnostic API (`vynil-server`) over the same kube client: the identity that is
    /// authorized and scrubbed against is the one of this client.
    #[must_use]
    pub fn diag(&self) -> DiagClient {
        DiagClient::new(self.client.clone(), self.vynil_namespace.clone())
    }

    /// Clone of the underlying kube client, for callers needing raw API access
    /// (e.g. the self-signed JWT bootstrap reading/writing Secrets).
    #[must_use]
    pub fn kube_client(&self) -> Client {
        self.client.clone()
    }

    /// List all `JukeBox` custom resources on the cluster.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn list_jukeboxes(&self) -> Result<Vec<JukeBox>> {
        let api: Api<JukeBox> = Api::all(self.client.clone());
        Ok(api.list(&ListParams::default()).await?.items)
    }

    /// Upsert an instance via Server-Side Apply.
    /// `spec_json` must be the complete spec object (jukebox, category, package, options).
    /// `kind` must be "tenant", "system", or "service".
    ///
    /// # Errors
    ///
    /// Returns an error if `kind` is unknown or the Kubernetes API call fails.
    pub async fn upsert_instance(&self, kind: &str, name: &str, ns: &str, spec_json: Value) -> Result<()> {
        let kind_name = instance_kind_name(kind)?;
        let manifest = serde_json::json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": kind_name,
            "metadata": { "name": name, "namespace": ns },
            "spec": spec_json,
        });
        let pp = PatchParams::apply("vynil-mcp").force();
        match kind {
            "tenant" => {
                let api: Api<TenantInstance> = Api::namespaced(self.client.clone(), ns);
                api.patch(name, &pp, &Patch::Apply(&manifest)).await?;
            }
            "system" => {
                let api: Api<SystemInstance> = Api::namespaced(self.client.clone(), ns);
                api.patch(name, &pp, &Patch::Apply(&manifest)).await?;
            }
            "service" => {
                let api: Api<ServiceInstance> = Api::namespaced(self.client.clone(), ns);
                api.patch(name, &pp, &Patch::Apply(&manifest)).await?;
            }
            _ => return Err(unknown_kind(kind)),
        }
        Ok(())
    }

    /// Delete an instance. Returns false if not found, true if deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if `kind` is unknown or the Kubernetes API call fails.
    pub async fn delete_instance(&self, kind: &str, name: &str, ns: &str) -> Result<bool> {
        use kube::api::DeleteParams;
        match kind {
            "tenant" => {
                let api: Api<TenantInstance> = Api::namespaced(self.client.clone(), ns);
                match api.delete(name, &DeleteParams::default()).await {
                    Ok(_) => Ok(true),
                    Err(kube::Error::Api(e)) if e.code == 404 => Ok(false),
                    Err(e) => Err(e.into()),
                }
            }
            "system" => {
                let api: Api<SystemInstance> = Api::namespaced(self.client.clone(), ns);
                match api.delete(name, &DeleteParams::default()).await {
                    Ok(_) => Ok(true),
                    Err(kube::Error::Api(e)) if e.code == 404 => Ok(false),
                    Err(e) => Err(e.into()),
                }
            }
            "service" => {
                let api: Api<ServiceInstance> = Api::namespaced(self.client.clone(), ns);
                match api.delete(name, &DeleteParams::default()).await {
                    Ok(_) => Ok(true),
                    Err(kube::Error::Api(e)) if e.code == 404 => Ok(false),
                    Err(e) => Err(e.into()),
                }
            }
            _ => Err(unknown_kind(kind)),
        }
    }

    /// Fetch log lines from the pod of a *specific* Job run, identified by the Job's
    /// uid. Filtering by controller-uid ensures we read the failed run's pod and not a
    /// pod from a job the operator recreated under the same name during its retry loop.
    /// Matches both the modern (`batch.kubernetes.io/controller-uid`) and legacy
    /// (`controller-uid`) pod labels.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn get_job_run_logs(&self, job_name: &str, job_uid: &str) -> Result<Vec<String>> {
        use k8s_openapi::api::core::v1::Pod;

        let pod_api: Api<Pod> = Api::namespaced(self.client.clone(), &self.vynil_namespace);
        let lp = ListParams::default().labels(&format!("job-name={job_name}"));
        let pods = pod_api.list(&lp).await?;

        // Keep only pods belonging to this specific Job run, then take the most recent.
        let pod = pods
            .items
            .into_iter()
            .filter(|p| {
                p.metadata.labels.as_ref().is_some_and(|l| {
                    l.get("batch.kubernetes.io/controller-uid")
                        .or_else(|| l.get("controller-uid"))
                        .is_some_and(|v| v == job_uid)
                })
            })
            .max_by_key(|p| {
                p.metadata
                    .creation_timestamp
                    .as_ref()
                    .map(|t| t.0)
                    .unwrap_or_default()
            });

        let Some(pod) = pod else {
            return Ok(vec![]);
        };
        let pod_name = pod.metadata.name.unwrap_or_default();

        let lp = LogParams {
            tail_lines: Some(50),
            ..Default::default()
        };
        let logs = match pod_api.logs(&pod_name, &lp).await {
            Ok(logs) => logs,
            Err(e) => {
                tracing::warn!(pod = %pod_name, err = %e, "failed to fetch pod logs for failed job run");
                String::new()
            }
        };
        Ok(logs.lines().map(std::string::ToString::to_string).collect())
    }

    /// Get the tenant label key (configurable via `TENANT_LABEL` env, default vynil.solidite.fr/tenant).
    #[must_use]
    pub fn tenant_label_key() -> String {
        std::env::var("TENANT_LABEL").unwrap_or_else(|_| "vynil.solidite.fr/tenant".to_string())
    }

    /// Check if a namespace has the tenant label.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn namespace_has_tenant_label(&self, ns: &str) -> Result<bool> {
        use k8s_openapi::api::core::v1::Namespace;
        let ns_api: Api<Namespace> = Api::all(self.client.clone());
        let namespace = ns_api.get_opt(ns).await?;
        let label_key = Self::tenant_label_key();
        Ok(namespace
            .and_then(|n| n.metadata.labels)
            .is_some_and(|labels| labels.contains_key(&label_key)))
    }

    /// Get a `JukeBox` by name. Returns None if not found.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn get_jukebox(&self, name: &str) -> Result<Option<JukeBox>> {
        let api: Api<JukeBox> = Api::all(self.client.clone());
        Ok(api.get_opt(name).await?)
    }

    /// Add the force-scan annotation to a `JukeBox` via a JSON Merge Patch.
    ///
    /// Merge patch (not Server-Side Apply): an additive annotation update that never touches the
    /// `JukeBox` spec. See `annotate_instance` for why SSA with a partial manifest is unsafe here.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn annotate_jukebox_scan(&self, name: &str, value: &str) -> Result<()> {
        let api: Api<JukeBox> = Api::all(self.client.clone());
        let annotation_key = "vynil.solidite.fr/force-scan";
        let manifest = serde_json::json!({
            "metadata": {
                "annotations": {
                    annotation_key: value
                }
            }
        });
        let pp = PatchParams::default();
        api.patch(name, &pp, &Patch::Merge(&manifest)).await?;
        Ok(())
    }

    /// Check if a `JukeBox` still has a given annotation key.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn jukebox_has_annotation(&self, name: &str, key: &str) -> Result<bool> {
        let api: Api<JukeBox> = Api::all(self.client.clone());
        let jb = api.get_opt(name).await?;
        Ok(jb
            .and_then(|j| j.metadata.annotations)
            .is_some_and(|a| a.contains_key(key)))
    }

    /// Deterministic name of the install Job for an instance.
    /// Jobs live in `vynil_namespace`, named `{kind}--{instance_ns}--{instance_name}`.
    #[must_use]
    pub fn install_job_name(kind: &str, instance_ns: &str, instance_name: &str) -> String {
        format!("{kind}--{instance_ns}--{instance_name}")
    }

    /// Get the current run of a Kubernetes batch/v1 Job, or `None` if it does not exist.
    /// Captures the run identity (uid / start / completion) so callers can detect a
    /// fresh execution versus a stale one left over from a previous reconcile.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn get_job_run(&self, namespace: &str, name: &str) -> Result<Option<JobRun>> {
        use k8s_openapi::api::batch::v1::Job;

        let api: Api<Job> = Api::namespaced(self.client.clone(), namespace);
        let Some(job) = api.get_opt(name).await? else {
            return Ok(None);
        };

        let (succeeded, failed, start_time, completion_time) =
            job.status
                .as_ref()
                .map_or((0, 0, None::<String>, None::<String>), |s| {
                    (
                        s.succeeded.unwrap_or(0),
                        s.failed.unwrap_or(0),
                        s.start_time.as_ref().map(|t| t.0.to_string()),
                        s.completion_time.as_ref().map(|t| t.0.to_string()),
                    )
                });
        let desired = job.spec.as_ref().and_then(|s| s.completions).unwrap_or(1);

        let status = if failed > 0 {
            JobStatus::Failed
        } else if succeeded >= desired {
            JobStatus::Complete
        } else if succeeded > 0 {
            JobStatus::Running
        } else {
            JobStatus::Pending
        };

        Ok(Some(JobRun {
            status,
            uid: job.metadata.uid,
            start_time,
            completion_time,
        }))
    }

    /// Wait for a *fresh* run of the named Job (distinct from `baseline`) to reach a
    /// terminal state. `baseline` is the run observed *before* the reconcile was
    /// triggered (`None` if the Job did not exist). This avoids mistaking a stale
    /// `Complete` Job from a previous reconcile for the one just triggered — the cause
    /// of the immediate "ready after 0s" false positive.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails during polling.
    pub async fn wait_for_fresh_job(
        &self,
        namespace: &str,
        job_name: &str,
        baseline: &Option<JobRun>,
        interval: Duration,
        timeout: Duration,
    ) -> Result<JobWaitOutcome> {
        let start = std::time::Instant::now();
        loop {
            if start.elapsed() > timeout {
                return Ok(JobWaitOutcome::TimedOut {
                    elapsed_secs: start.elapsed().as_secs(),
                });
            }
            match self.get_job_run(namespace, job_name).await {
                Ok(Some(run)) if run.is_fresh_terminal(baseline) => {
                    let elapsed_secs = start.elapsed().as_secs();
                    return Ok(match run.status {
                        JobStatus::Failed => JobWaitOutcome::Failed {
                            elapsed_secs,
                            job_uid: run.uid,
                        },
                        _ => JobWaitOutcome::Completed { elapsed_secs },
                    });
                }
                Ok(_) => tokio::time::sleep(interval).await,
                Err(e) => {
                    tracing::warn!(err = %e, "failed to poll job run during wait");
                    tokio::time::sleep(interval).await;
                }
            }
        }
    }

    /// Check if an instance exists. Returns true if found.
    ///
    /// # Errors
    ///
    /// Returns an error if the Kubernetes API call fails.
    pub async fn instance_exists(&self, kind: &str, name: &str, ns: &str) -> Result<bool> {
        match kind {
            "tenant" => Ok(Api::<TenantInstance>::namespaced(self.client.clone(), ns)
                .get_opt(name)
                .await?
                .is_some()),
            "system" => Ok(Api::<SystemInstance>::namespaced(self.client.clone(), ns)
                .get_opt(name)
                .await?
                .is_some()),
            "service" => Ok(Api::<ServiceInstance>::namespaced(self.client.clone(), ns)
                .get_opt(name)
                .await?
                .is_some()),
            _ => Ok(false),
        }
    }

    /// Wait for an instance deletion to settle, watching two signals concurrently:
    ///
    /// * **success** — the object disappears from the API (`Deleted`);
    /// * **failure** — the teardown job (same name as the install job) reaches a
    ///   fresh `Failed` state (`JobFailed`), so its logs can be surfaced instead of
    ///   blocking until the timeout;
    /// * **timeout** — neither happened in time (likely stuck terminating).
    ///
    /// `job_baseline` is the install/teardown job run observed *before* the delete was
    /// issued, so a stale `Failed` from a previous run is not mistaken for this one.
    /// Any transient instance state (including a stale `Ready`) just means "keep
    /// waiting": the only success signal for a delete is the object disappearing.
    pub async fn wait_for_instance_deletion(
        &self,
        kind: &str,
        name: &str,
        ns: &str,
        job_baseline: &Option<JobRun>,
        interval: Duration,
        timeout: Duration,
    ) -> DeleteWaitOutcome {
        let job_name = Self::install_job_name(kind, ns, name);
        let start = std::time::Instant::now();
        loop {
            match self.instance_exists(kind, name, ns).await {
                Ok(false) => {
                    return DeleteWaitOutcome::Deleted {
                        elapsed_secs: start.elapsed().as_secs(),
                    };
                }
                Ok(true) => {}
                Err(e) => {
                    tracing::warn!(err = %e, "failed to check instance existence during delete wait");
                }
            }

            // A fresh teardown job whose first pod has failed means the deletion is
            // going wrong; surface it now rather than waiting out the job's full retry
            // budget (4 retries × ~5 min ≈ 25 min) or the timeout. `is_fresh_terminal`
            // fires on the first pod failure (failed > 0), not on full job exhaustion.
            if let Ok(Some(run)) = self.get_job_run(&self.vynil_namespace, &job_name).await
                && run.status == JobStatus::Failed
                && run.is_fresh_terminal(job_baseline)
            {
                return DeleteWaitOutcome::JobFailed {
                    elapsed_secs: start.elapsed().as_secs(),
                };
            }

            if start.elapsed() > timeout {
                return DeleteWaitOutcome::TimedOut {
                    elapsed_secs: start.elapsed().as_secs(),
                };
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// Add an annotation to an instance's metadata via a JSON Merge Patch (RFC 7386).
    ///
    /// # Errors
    ///
    /// Returns an error if `kind` is unknown or the Kubernetes API call fails.
    pub async fn annotate_instance(
        &self,
        kind: &str,
        name: &str,
        ns: &str,
        key: &str,
        value: &str,
    ) -> Result<()> {
        // JSON Merge Patch (RFC 7386), NOT Server-Side Apply: this is a purely additive
        // annotation update. An SSA patch with the shared "vynil-mcp" field manager that omits
        // `spec` would make the apiserver drop the spec fields this manager owns from a prior
        // upsert, producing "spec: Required value" (422). A merge patch touches only the
        // annotations map and leaves the rest of the object — including spec — intact.
        let manifest = serde_json::json!({
            "metadata": {
                "annotations": {
                    key: value
                }
            }
        });
        let pp = PatchParams::default();
        match kind {
            "tenant" => {
                let api: Api<TenantInstance> = Api::namespaced(self.client.clone(), ns);
                api.patch(name, &pp, &Patch::Merge(&manifest)).await?;
            }
            "system" => {
                let api: Api<SystemInstance> = Api::namespaced(self.client.clone(), ns);
                api.patch(name, &pp, &Patch::Merge(&manifest)).await?;
            }
            "service" => {
                let api: Api<ServiceInstance> = Api::namespaced(self.client.clone(), ns);
                api.patch(name, &pp, &Patch::Merge(&manifest)).await?;
            }
            _ => return Err(unknown_kind(kind)),
        }
        Ok(())
    }
}

/// Error for an instance `kind` outside `tenant`, `system`, `service`.
fn unknown_kind(kind: &str) -> anyhow::Error {
    anyhow::anyhow!("unknown instance kind '{kind}': must be one of 'tenant', 'system', 'service'")
}

/// Resolve the CRD kind name for an instance `kind` (`tenant`, `system`, `service`).
fn instance_kind_name(kind: &str) -> Result<&'static str> {
    match kind {
        "tenant" => Ok("TenantInstance"),
        "system" => Ok("SystemInstance"),
        "service" => Ok("ServiceInstance"),
        _ => Err(unknown_kind(kind)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Client pointing at an unreachable address: any network call would fail with a transport
    /// error, so an error message naming the kind proves the rejection happened before it.
    fn offline_client() -> VynilClient {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = kube::Config::new("http://127.0.0.1:1".parse().expect("static uri"));
        let client = Client::try_from(config).expect("offline kube client");
        VynilClient::from_client(client, "vynil-system".into())
    }

    #[tokio::test]
    async fn upsert_unknown_kind_is_an_error() {
        let err = offline_client()
            .upsert_instance("bogus", "n", "ns", serde_json::json!({}))
            .await
            .expect_err("unknown kind must be rejected");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[tokio::test]
    async fn delete_unknown_kind_is_an_error() {
        let err = offline_client()
            .delete_instance("bogus", "n", "ns")
            .await
            .expect_err("unknown kind must be rejected");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[tokio::test]
    async fn annotate_unknown_kind_is_an_error() {
        let err = offline_client()
            .annotate_instance("bogus", "n", "ns", "k", "v")
            .await
            .expect_err("unknown kind must be rejected");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[tokio::test]
    async fn diag_client_is_built_without_network() {
        let debug = format!("{:?}", offline_client().diag());
        assert!(debug.contains("vynil-system"), "{debug}");
    }

    #[test]
    fn instance_kind_names_are_resolved() {
        assert_eq!(instance_kind_name("tenant").expect("tenant"), "TenantInstance");
        assert_eq!(instance_kind_name("system").expect("system"), "SystemInstance");
        assert_eq!(instance_kind_name("service").expect("service"), "ServiceInstance");
        assert!(instance_kind_name("x").is_err());
    }
}
