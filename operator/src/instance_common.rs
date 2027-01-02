use crate::{
    Error, Reconciler, Result, ServiceInstance, get_client_name, manager::Context,
    metrics::ReconcileMeasurerInstance, telemetry,
};
use async_trait::async_trait;
use chrono::Utc;
use common::{
    exports::{ConsumerKind, Declared},
    rhaihandler::Script,
    vynilpackage::{VynilPackage, VynilPackageRecommandation, VynilPackageRequirement, VynilPackageType},
};
use k8s_openapi::{
    NamespaceResourceScope, api::batch::v1::Job,
    apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition,
};
use kube::{
    Client, ResourceExt,
    api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams},
    runtime::{
        conditions,
        controller::Action,
        finalizer::{Event as Finalizer, finalizer},
        wait::{Condition, await_condition},
    },
};
use opentelemetry::trace::TraceId;
use serde_json::Value;
use std::sync::Arc;
use tokio::time::Duration;
use tracing::{Span, field};

// ── Recommendation context ────────────────────────────────────────────────────

/// Holds the three recommendation lists computed during reconciliation
#[derive(Debug)]
pub struct RecoContext {
    pub crds: Vec<String>,
    pub system_services: Vec<String>,
    pub tenant_services: Vec<String>,
}

// ── InstanceKind trait ────────────────────────────────────────────────────────

/// Captures all behaviors that differ between the three instance kinds
/// (`ServiceInstance`, `SystemInstance`, `TenantInstance`).
///
/// The generic reconcile/cleanup logic lives in [`do_reconcile`] and [`do_cleanup`];
/// those functions call the methods below for every type-specific decision.
#[async_trait]
pub trait InstanceKind:
    kube::Resource<DynamicType = (), Scope = NamespaceResourceScope>
    + Clone
    + std::fmt::Debug
    + serde::de::DeserializeOwned
    + serde::Serialize
    + Send
    + Sync
    + 'static
{
    // ── Type-level constants ──────────────────────────────────────────────
    fn type_name() -> &'static str
    where
        Self: Sized;
    fn finalizer_name() -> &'static str
    where
        Self: Sized;
    fn package_type() -> VynilPackageType
    where
        Self: Sized;

    // ── Spec accessors ────────────────────────────────────────────────────
    fn spec_jukebox(&self) -> &str;
    fn spec_category(&self) -> &str;
    fn spec_package(&self) -> &str;
    /// Returns the currently installed tag from the status, or an empty string.
    fn current_tag(&self) -> String;
    /// Returns the version requested for initial restore, or None if absent.
    /// Default implementation returns None (`SystemInstance`, or no initFrom.version).
    fn init_from_version(&self) -> Option<&str> {
        None
    }
    fn have_child(&self) -> bool;
    fn get_options_digest(&mut self) -> String;

    // ── Exports consommés (#361-T4) ───────────────────────────────────────

    /// Nature du consommateur d'exports que ce kind représente : `Service`,
    /// `System` ou `Tenant`.
    fn consumer_kind() -> ConsumerKind
    where
        Self: Sized;

    /// Ce que le kind ajoute à la résolution des exports : son nom de tenant —
    /// le `context.tenant.name` de l'agent — et les `TenantInstance` de ses
    /// namespaces, listées dans l'ordre de
    /// `common::instancetenant::TenantInstance::get_tenant_namespaces`, le même
    /// que `context.tenant.namespaces`. Le default rend `None` : seuls les kinds
    /// qui ne sont pas un tenant ont ce comportement, et il ne touche jamais au
    /// cluster.
    async fn exports_tenant(&self) -> Result<Option<(String, Vec<Value>)>> {
        Ok(None)
    }

    // ── Status update methods ─────────────────────────────────────────────
    async fn set_missing_box(self, jukebox: String) -> Result<Self>;
    async fn set_missing_package(self, category: String, package: String) -> Result<Self>;
    async fn set_missing_requirement(self, reason: String) -> Result<Self>;
    /// Drops stale `missing box` / `missing package` lookup conditions from the status.
    async fn clear_missing_lookup(self) -> Result<Self>;
    /// Records that the requested init version was not found.
    /// Default no-op for instance types that don't support initFrom (e.g. `SystemInstance`).
    async fn set_missing_init_version(self, _version: String) -> Result<Self>
    where
        Self: Sized,
    {
        Ok(self)
    }

    // ── Type-specific behaviors ───────────────────────────────────────────

    /// Checks every requirement; returns `None` when all pass, or
    /// `Some(Action)` (a requeue) on the first failure, after recording
    /// the missing requirement in the resource status.
    async fn check_requirements(
        &self,
        reqs: Vec<VynilPackageRequirement>,
        client: Client,
    ) -> Result<Option<Action>>;

    /// Builds the three recommendation lists (CRDs, system services, tenant services).
    /// `TenantInstance` overrides this to also fill `tenant_services`.
    async fn build_recommendations(
        &self,
        recos: Option<Vec<VynilPackageRecommandation>>,
        client: Client,
    ) -> Result<RecoContext>;

    /// Registers `self` as the `instance` variable in the rhai scope.
    /// Implemented concretely by each type so the rhai engine's registered
    /// methods for that type remain available.
    fn set_rhai_instance(&self, rhai: &mut Script);

    // ── Metrics ───────────────────────────────────────────────────────────
    fn count_and_measure_metrics(&self, ctx: &Context, trace_id: &TraceId) -> ReconcileMeasurerInstance;
    fn record_reconcile_failure(&self, ctx: &Context, error: &Error);
}

// ── Namespace helper ──────────────────────────────────────────────────────────

/// Returns the namespace of a namespaced resource.
///
/// `NamespaceResourceScope` guarantees the API server sets `metadata.namespace`
/// on every object served by a namespaced watch. The `Option` in kube-rs's API
/// exists only because the crate unifies namespaced and cluster-wide types; for
/// a type bound to `NamespaceResourceScope` this value is always `Some`.
fn ns<T: kube::ResourceExt>(inst: &T) -> String {
    inst.namespace().unwrap_or_default()
}

// ── Shared recommendation helpers ─────────────────────────────────────────────

/// Builds the CRD and system-service recommendation lists that are common
/// to all three instance types.
///
/// # Errors
///
/// Propagates the [`common::instanceservice`] lookup error and any [`Error::KubeError`]
/// raised while checking recommendation metadata existence.
pub async fn build_base_recommendations(
    recos: Option<Vec<VynilPackageRecommandation>>,
    client: Client,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut rec_crds: Vec<String> = Vec::new();
    let mut rec_system_services: Vec<String> = Vec::new();
    if let Some(recos) = recos {
        let current_system_services =
            common::instanceservice::ServiceInstance::get_all_services_names().await?;
        for reco in recos {
            match reco {
                VynilPackageRecommandation::CustomResourceDefinition(crd) => {
                    let api: Api<CustomResourceDefinition> = Api::all(client.clone());
                    if api.get_metadata_opt(&crd).await.map_err(Error::from)?.is_some() {
                        rec_crds.push(crd);
                    }
                }
                VynilPackageRecommandation::SystemService(svc) if current_system_services.contains(&svc) => {
                    rec_system_services.push(svc);
                }
                _ => {}
            }
        }
        rec_crds.sort();
        rec_system_services.sort();
    }
    Ok((rec_crds, rec_system_services))
}

// ── Init version resolver ─────────────────────────────────────────────────────

/// Resolves the package version to use for initial restoration.
///
/// Returns `Ok(Some(version))` if a valid `initFrom.version` is found,
/// `Ok(None)` if no version was requested or the instance is already installed,
/// or `Err(Error::MissingInitVersion)` if the requested version doesn't exist.
///
/// # Errors
///
/// Returns [`Error::MissingInitVersion`] when the requested version cannot be resolved, or
/// the underlying [`Error::KubeError`] raised while querying the registry.
pub async fn resolve_init_version<T: InstanceKind>(
    inst: &T,
    pck: &VynilPackage,
    cached_packages: &[VynilPackage],
    pull_secret: &Option<String>,
    client: Client,
    vynil_ns: &str,
) -> Result<Option<String>> {
    let Some(requested) = inst.init_from_version() else {
        return Ok(None);
    };
    // Already installed: ignore the init version override
    if !inst.current_tag().is_empty() {
        return Ok(None);
    }

    // 1. Check local cache first (no network call)
    let in_cache = cached_packages.iter().any(|p| {
        p.metadata.name == inst.spec_package()
            && p.metadata.category == inst.spec_category()
            && p.metadata.usage == T::package_type()
            && p.tag == requested
    });
    if in_cache {
        return Ok(Some(requested.to_string()));
    }

    // 2. Fallback: verify directly in the OCI registry
    let auth = match pull_secret {
        Some(secret_name) => {
            common::ocihandler::resolve_registry_auth(secret_name, &pck.registry, client, vynil_ns).await?
        }
        None => common::ocihandler::OciRegistryAuth::Anonymous,
    };
    let exists =
        common::ocihandler::verify_tag_in_registry(&pck.registry, &pck.image, requested, auth).await?;
    if exists {
        Ok(Some(requested.to_string()))
    } else {
        inst.clone()
            .set_missing_init_version(requested.to_string())
            .await?;
        Err(Error::MissingInitVersion(requested.to_string()))
    }
}

// ── Job helpers ───────────────────────────────────────────────────────────────

/// True if the Job has a `Complete` or `Failed` condition set to "True".
#[must_use]
pub fn is_job_terminal(job: &Job) -> bool {
    let Some(status) = &job.status else { return false };
    let Some(conditions) = &status.conditions else {
        return false;
    };
    conditions
        .iter()
        .any(|c| c.status == "True" && (c.type_ == "Complete" || c.type_ == "Failed"))
}

/// True if the Job has a `Failed` condition set to "True".
#[must_use]
pub fn is_job_failed(job: &Job) -> bool {
    job.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|cs| cs.iter().any(|c| c.status == "True" && c.type_ == "Failed"))
}

/// A [`Condition`] that matches once the Job is terminal (Complete or Failed).
#[must_use]
pub fn is_job_terminal_cond() -> impl Condition<Job> {
    |obj: Option<&Job>| obj.is_some_and(is_job_terminal)
}

/// Deletes a Job using foreground deletion and waits until it disappears.
///
/// # Errors
///
/// Returns [`Error::Elapsed`] when the deletion was not observed within the deadline, or
/// [`Error::KubeWaitError`] when the underlying watch failed.
pub async fn delete_job_and_wait(job_api: &Api<Job>, job_name: &str) -> Result<()> {
    match job_api.delete(job_name, &DeleteParams::foreground()).await {
        Ok(eith) => {
            if let either::Left(j) = eith {
                let uid = j.metadata.uid.unwrap_or_default();
                let cond = await_condition(job_api.clone(), job_name, conditions::is_deleted(&uid));
                tokio::time::timeout(std::time::Duration::from_secs(20), cond)
                    .await
                    .map_err(Error::Elapsed)?
                    .map_err(Error::from)?;
            }
        }
        Err(e) => tracing::warn!("Deleting Job {} failed with: {e}", job_name),
    }
    Ok(())
}

/// Applies (SSA patch) a Job definition, falling back to delete-then-create
/// if the server-side apply is rejected.
///
/// # Errors
///
/// Returns [`Error::KubeError`] when the delete-then-create fallback fails, or
/// [`Error::Elapsed`] / [`Error::KubeWaitError`] when waiting for the old Job to disappear.
pub async fn upsert_job(job_api: &Api<Job>, job_name: &str, job_def: Value) -> Result<()> {
    let patch_result = job_api
        .patch(
            job_name,
            &PatchParams::apply(&get_client_name()).force(),
            &Patch::Apply(job_def.clone()),
        )
        .await;
    if patch_result.is_ok() {
        return Ok(());
    }
    {
        if let either::Left(j) = job_api
            .delete(job_name, &DeleteParams::foreground())
            .await
            .map_err(Error::from)?
        {
            let uid = j.metadata.uid.unwrap_or_default();
            let cond = await_condition(job_api.clone(), job_name, conditions::is_deleted(&uid));
            tokio::time::timeout(std::time::Duration::from_secs(20), cond)
                .await
                .map_err(Error::Elapsed)?
                .map_err(Error::from)?;
        }
        job_api
            .create(
                &PostParams::default(),
                &serde_json::from_value(job_def).map_err(Error::SerializationError)?,
            )
            .await
            .map_err(Error::from)?;
    }
    Ok(())
}

// ── Shared reconcile/cleanup building blocks ─────────────────────────────────

/// Listage d'instances en objets JSON `{metadata, status}` : la forme que
/// [`common::exports::resolve`] attend.
///
/// # Errors
///
/// Propage l'erreur de listage (`Error::KubeError`) et l'échec de conversion
/// (`Error::SerializationError`).
pub(crate) async fn list_instances_json<T>(api: &Api<T>) -> Result<Vec<Value>>
where
    T: kube::Resource<DynamicType = (), Scope = NamespaceResourceScope>
        + Clone
        + std::fmt::Debug
        + serde::de::DeserializeOwned
        + serde::Serialize,
{
    let list = api.list(&ListParams::default()).await.map_err(Error::from)?;
    let mut out = Vec::with_capacity(list.items.len());
    for item in &list.items {
        out.push(serde_json::to_value(item).map_err(Error::SerializationError)?);
    }
    Ok(out)
}

/// Pose `exports_hash` dans le contexte de rendu quand le paquet consomme des
/// exports (#361-T4) : les services d'exports déclarés sont résolus, puis leur
/// hash combiné est posé — seulement quand il est non vide.
///
/// Listage dans le même ordre que l'agent (`agent/scripts/lib/exports.rhai`,
/// `load`) : les `ServiceInstance` du cluster, puis pour un consommateur tenant
/// les `TenantInstance` des namespaces de son tenant. La résolution et le hash
/// viennent de `/common/src/exports.sdd`, jamais reimplementés ici. Une liste
/// déclarée vide ne déclenche aucun appel API ; un paquet qui déclare une clé
/// sans fournisseur exportant ne pose aucune clé, donc le Job rendu reste celui
/// d'un paquet qui ne consomme rien.
///
/// # Errors
///
/// Propage l'erreur de listage et la lecture du nom de tenant du kind.
pub(crate) async fn apply_exports_hash<T: InstanceKind>(
    inst: &T,
    declared: &[Declared],
    context: &mut Value,
    client: &Client,
) -> Result<()> {
    if declared.is_empty() {
        // Aucun service d'exports déclaré : le paquet ne touche jamais au cluster.
        return Ok(());
    }
    let service_instances = list_instances_json(&Api::<ServiceInstance>::all(client.clone())).await?;
    let (tenant, tenant_instances) = match inst.exports_tenant().await? {
        Some((name, instances)) => (Some(name), instances),
        None => (None, Vec::new()),
    };
    let resolved = common::exports::resolve(
        T::consumer_kind(),
        tenant.as_deref(),
        declared,
        &tenant_instances,
        &service_instances,
    );
    let hash = common::exports::combined_hash(&resolved);
    if hash.is_empty() {
        return Ok(());
    }
    if let Some(obj) = context.as_object_mut() {
        obj.insert("exports_hash".to_string(), hash.into());
    }
    Ok(())
}

/// Injects the fields every package job template relies on before rendering,
/// common to install and delete flows.
fn insert_base_context<T: InstanceKind>(context: &mut Value, inst: &T, package_action: &str, job_name: &str) {
    if let Some(obj) = context.as_object_mut() {
        obj.insert("name".to_string(), inst.name_any().into());
        obj.insert("namespace".to_string(), ns(inst).into());
        obj.insert("package_type".to_string(), T::type_name().into());
        obj.insert("package_action".to_string(), package_action.into());
        obj.insert("job_name".to_string(), job_name.to_string().into());
        obj.insert("digest".to_string(), inst.clone().get_options_digest().into());
        obj.insert("oci_mount".to_string(), false.into());
    }
}

/// Finds the package targeted by the instance inside its cached jukebox content.
///
/// Returns `None` when the jukebox itself is absent from the cache. The third tuple
/// field only holds the cached package list when `with_package_list` is set; otherwise
/// it is empty (the delete flow does not need it and avoids cloning it).
async fn lookup_cached_package<T: InstanceKind>(
    inst: &T,
    ctx: &Context,
    current_version: &str,
    with_package_list: bool,
) -> Option<(Option<VynilPackage>, Option<String>, Vec<VynilPackage>)> {
    let packages = ctx.packages.read().await;
    let cached_box = packages.get(inst.spec_jukebox())?;
    let pck = cached_box
        .packages
        .iter()
        .find(|p| {
            p.metadata.name == inst.spec_package()
                && p.metadata.category == inst.spec_category()
                && p.metadata.usage == T::package_type()
                && p.is_min_version_ok(current_version)
                && p.is_vynil_version_ok()
        })
        .cloned();
    let pull_secret = cached_box.pull_secret.clone();
    let cached_packages = if with_package_list {
        cached_box.packages.clone()
    } else {
        Vec::new()
    };
    drop(packages);
    Some((pck, pull_secret, cached_packages))
}

/// Injects the registry-secret fields into the templating context.
fn apply_pull_secret(context: &mut Value, pull_secret: Option<&String>) {
    if let Some(obj) = context.as_object_mut() {
        obj.insert("use_secret".to_string(), pull_secret.is_some().into());
        if let Some(ps) = pull_secret {
            obj.insert("pull_secret".to_string(), ps.clone().into());
        }
    }
}

/// Injects the three recommendation lists into the templating context.
fn insert_recommendations(context: &mut Value, recos: &RecoContext) {
    if let Some(obj) = context.as_object_mut() {
        obj.insert("rec_crds".to_string(), recos.crds.join(",").into());
        obj.insert(
            "rec_system_services".to_string(),
            recos.system_services.join(",").into(),
        );
        obj.insert(
            "rec_tenant_services".to_string(),
            recos.tenant_services.join(",").into(),
        );
    }
}

/// Runs the package value script (when set) and stores its rendered map in the context.
///
/// # Errors
///
/// Returns [`Error::JsonError`] when the stored script cannot be decoded as a string, or
/// the script-evaluation error raised by the Rhai engine.
fn apply_value_script<T: InstanceKind>(
    inst: &T,
    value_script: Option<String>,
    context: &mut Value,
) -> Result<()> {
    let val = match value_script {
        Some(script) => {
            let mut rhai = Script::new(vec![]);
            inst.set_rhai_instance(&mut rhai);
            let script = serde_json::from_str::<String>(&script).map_err(Error::JsonError)?;
            format!("{:?}", rhai.eval_map_string(&script)?)
        }
        None => "\"{}\"".to_string(),
    };
    if let Some(obj) = context.as_object_mut() {
        obj.insert("ctrl_values".to_string(), val.into());
    }
    Ok(())
}

// ── Generic entry point (finalizer wrapper) ───────────────────────────────────

/// Entry point called by the kube controller. Wires tracing, metrics, and the
/// finalizer, then delegates to the `Reconciler` impl on `T`.
///
/// # Errors
///
/// Propagates the finalizer transaction error and any [`Error`] raised by the underlying
/// reconcile or cleanup phase.
pub async fn run_with_finalizer<T>(inst: Arc<T>, ctx: Arc<Context>) -> Result<Action>
where
    T: InstanceKind + Reconciler,
{
    let trace_id = telemetry::get_trace_id();
    Span::current().record("trace_id", field::display(&trace_id));
    if trace_id != opentelemetry::trace::TraceId::INVALID {
        Span::current().record("trace_id", field::display(&trace_id));
    }
    let _mes = inst.count_and_measure_metrics(&ctx, &trace_id);
    ctx.diagnostics.write().await.last_event = Utc::now();
    let ns = inst.namespace().unwrap_or_default();
    let insts: Api<T> = Api::namespaced(ctx.client.clone(), &ns);

    let fin_result = finalizer(&insts, T::finalizer_name(), inst, |event| async {
        match event {
            Finalizer::Apply(inst) => inst.reconcile(ctx.clone()).await,
            Finalizer::Cleanup(inst) => inst.cleanup(ctx.clone()).await,
        }
    })
    .await;
    fin_result.map_err(|e| Error::FinalizerError(Box::new(e)))
}

// ── Generic reconcile (Apply) ─────────────────────────────────────────────────

/// Shared reconcile body for the three instance kinds.
///
/// # Errors
///
/// Propagates rendering, serialization, script-evaluation and [`Error::KubeError`] errors
/// raised while preparing and applying the install job.
pub async fn do_reconcile<T: InstanceKind>(inst: &T, ctx: Arc<Context>) -> Result<Action> {
    tracing::debug!(
        "Reconcilling {}Instance {}/{}",
        T::type_name(),
        ns(inst),
        inst.name_any()
    );
    ctx.diagnostics.write().await.last_event = Utc::now();

    // ── Suspend annotation ────────────────────────────────────────────────
    if inst
        .annotations()
        .get("vynil.solidite.fr/suspend")
        .is_some_and(|v| v == "true")
    {
        tracing::info!(
            "{}Instance {}/{} is suspended, skipping reconciliation",
            T::type_name(),
            ns(inst),
            inst.name_any()
        );
        return Ok(Action::requeue(Duration::from_mins(15)));
    }

    let mut hbs = ctx.renderer.clone();
    let client = ctx.client.clone();
    let my_ns = ctx.client.default_namespace();
    let ns = ns(inst);
    let job_name = format!("{}--{}--{}", T::type_name(), ns, inst.name_any());
    let current_version = inst.current_tag();

    let mut context = ctx.base_context.clone();
    insert_base_context(&mut context, inst, "install", &job_name);

    // ── Package lookup ────────────────────────────────────────────────────
    let Some((pck_opt, pull_secret, cached_packages)) =
        lookup_cached_package(inst, &ctx, &current_version, true).await
    else {
        inst.clone()
            .set_missing_box(inst.spec_jukebox().to_string())
            .await?;
        return Ok(Action::requeue(Duration::from_mins(15)));
    };

    let Some(pck) = pck_opt else {
        inst.clone()
            .set_missing_package(inst.spec_category().to_string(), inst.spec_package().to_string())
            .await?;
        return Ok(Action::requeue(Duration::from_mins(15)));
    };

    // The package is found now: drop stale missing-lookup conditions left by a
    // cache that was not seeded yet (an unchanged job never relaunches the agent).
    inst.clone().clear_missing_lookup().await?;

    // ── Pull secret ───────────────────────────────────────────────────────
    apply_pull_secret(&mut context, pull_secret.as_ref());

    // ── initFrom version resolution ───────────────────────────────────────
    let effective_tag =
        match resolve_init_version(inst, &pck, &cached_packages, &pull_secret, client.clone(), my_ns).await {
            Ok(Some(v)) => v,
            Ok(None) => pck.tag.clone(),
            Err(e) => return Err(e),
        };
    if let Some(obj) = context.as_object_mut() {
        obj.insert("tag".to_string(), effective_tag.into());
        obj.insert("image".to_string(), pck.image.clone().into());
        obj.insert("registry".to_string(), pck.registry.clone().into());
    }

    // Services d'exports déclarés (#361-T4) : calculés ici car les stages
    // requirements et recommandations consomment ces champs ; les lectures
    // cluster déclenchées ont lieu plus bas, après les recommandations.
    let declared =
        common::exports::declared_services(&pck.requirements, pck.recommandations.as_deref().unwrap_or(&[]));

    // ── Requirements ──────────────────────────────────────────────────────
    if let Some(action) = inst.check_requirements(pck.requirements, client.clone()).await? {
        return Ok(action);
    }

    // ── Recommendations ───────────────────────────────────────────────────
    let recos = inst
        .build_recommendations(pck.recommandations, client.clone())
        .await?;
    insert_recommendations(&mut context, &recos);

    // ── Exports consommés (#361-T4) ──────────────────────────────────────
    apply_exports_hash(inst, &declared, &mut context, &client).await?;

    // ── Value script ──────────────────────────────────────────────────────
    apply_value_script(inst, pck.value_script, &mut context)?;

    // ── Force-reinstall annotation ────────────────────────────────────────
    let job_api: Api<Job> = Api::namespaced(client.clone(), my_ns);
    if inst
        .annotations()
        .contains_key("vynil.solidite.fr/force-reinstall")
    {
        let api = Api::<T>::namespaced(client.clone(), &ns);
        let patch = Patch::Json::<()>(
            serde_json::from_value(serde_json::json!([
                {"op": "remove", "path": "/metadata/annotations/vynil.solidite.fr~1force-reinstall"}
            ]))
            .map_err(Error::SerializationError)?,
        );
        api.patch(&inst.name_any(), &PatchParams::default(), &patch)
            .await
            .map_err(Error::from)?;
        let job = job_api.get_metadata_opt(&job_name).await;
        if matches!(job, Ok(Some(_))) {
            Box::pin(delete_job_and_wait(&job_api, &job_name)).await?;
        }
    }

    // ── Create/update the install job ─────────────────────────────────────
    let job_def_str = hbs.render("{{> package.yaml }}", &context)?;
    let job_def: Value = common::yamlhandler::yaml_str_to_json(&job_def_str)?;
    Box::pin(upsert_job(&job_api, &job_name, job_def)).await?;

    Ok(Action::requeue(Duration::from_mins(15)))
}

// ── Generic cleanup (Cleanup / finalizer deletion) ────────────────────────────

/// Shared cleanup body for the three instance kinds.
///
/// # Errors
///
/// Propagates [`Error::Other`] when children still exist, the rendering and serialization
/// errors of the cleanup job, and any [`Error::KubeError`] waiting for its terminal state.
pub async fn do_cleanup<T: InstanceKind>(inst: &T, ctx: Arc<Context>) -> Result<Action> {
    ctx.diagnostics.write().await.last_event = Utc::now();
    let mut hbs = ctx.renderer.clone();
    let client = ctx.client.clone();
    let my_ns = ctx.client.default_namespace();
    let ns = ns(inst);
    let job_name = format!("{}--{}--{}", T::type_name(), ns, inst.name_any());
    let current_version = inst.current_tag();

    let mut context = ctx.base_context.clone();
    insert_base_context(&mut context, inst, "delete", &job_name);

    // ── Package lookup ────────────────────────────────────────────────────
    let Some((pck_opt, pull_secret, _unused)) =
        lookup_cached_package(inst, &ctx, &current_version, false).await
    else {
        return Ok(Action::await_change());
    };

    let Some(pck) = pck_opt else {
        if inst.have_child() {
            return Err(Error::Other(String::from(
                "This install have child but the package cannot be found",
            )));
        }
        return Ok(Action::await_change());
    };

    // ── Pull secret ───────────────────────────────────────────────────────
    apply_pull_secret(&mut context, pull_secret.as_ref());

    if let Some(obj) = context.as_object_mut() {
        obj.insert("tag".to_string(), pck.tag.clone().into());
        obj.insert("image".to_string(), pck.image.clone().into());
        obj.insert("registry".to_string(), pck.registry.clone().into());
        // recommendations are not needed for cleanup
        obj.insert("rec_crds".to_string(), "".into());
        obj.insert("rec_system_services".to_string(), "".into());
        obj.insert("rec_tenant_services".to_string(), "".into());
    }

    // ── Value script ──────────────────────────────────────────────────────
    apply_value_script(inst, pck.value_script, &mut context)?;

    // ── Delete the install job ────────────────────────────────────────────
    let job_api: Api<Job> = Api::namespaced(client.clone(), my_ns);
    let job = job_api.get_metadata_opt(&job_name).await;
    if matches!(job, Ok(Some(_))) {
        Box::pin(delete_job_and_wait(&job_api, &job_name)).await?;
    }

    // ── Create and run the delete job ─────────────────────────────────────
    tracing::info!("Deleting with: {:?}", &context);
    let job_def_str = hbs.render("{{> package.yaml }}", &context)?;
    let job_def: Value = common::yamlhandler::yaml_str_to_json(&job_def_str)?;
    job_api
        .create(
            &PostParams::default(),
            &serde_json::from_value(job_def).map_err(Error::SerializationError)?,
        )
        .await
        .map_err(Error::from)?;

    // Wait for the delete job to reach a terminal state (Complete or Failed).
    let cond = await_condition(job_api.clone(), &job_name, is_job_terminal_cond());
    match tokio::time::timeout(std::time::Duration::from_mins(3), cond).await {
        Ok(res) => {
            res.map_err(Error::from)?;
            let failed = job_api
                .get_opt(&job_name)
                .await
                .map_err(Error::from)?
                .as_ref()
                .is_some_and(is_job_failed);
            // Purge the delete job in every terminal case (success or failure).
            if let Err(e) = job_api.delete(&job_name, &DeleteParams::foreground()).await {
                tracing::warn!("Deleting Job {} failed with: {e}", &job_name);
            }
            if failed {
                // Keep the finalizer (return Err) so the uninstall is retried, but fail
                // fast with a clear message instead of waiting out the full timeout.
                return Err(Error::CleanupJobFailed(job_name));
            }
        }
        Err(_elapsed) => {
            // Still Active past the window: expected for slow uninstalls. Keep the
            // finalizer, but error_policy treats this as transient (short requeue,
            // no failure metric).
            tracing::info!(
                "CLEANUP-JOB-002 delete job {} still running, will re-check",
                &job_name
            );
            return Err(Error::CleanupInProgress(job_name));
        }
    }

    Ok(Action::await_change())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ServiceInstance, SystemInstance, TenantInstance,
        manager::{Diagnostics, JukeCacheItem},
    };
    use common::{
        handlebarshandler::HandleBars,
        instanceservice::ServiceInstanceSpec,
        instancesystem::SystemInstanceSpec,
        instancetenant::{InitFrom, TenantInstanceSpec, TenantInstanceStatus},
        vynilpackage::{VynilPackage, VynilPackageMeta, VynilPackageType},
    };
    use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
    use serde_json::json;
    use std::collections::BTreeMap;
    use tokio::sync::RwLock;

    fn make_tenant(version: Option<&str>, installed_tag: Option<&str>) -> TenantInstance {
        TenantInstance {
            metadata: kube::api::ObjectMeta {
                name: Some("test".to_string()),
                namespace: Some("default".to_string()),
                ..Default::default()
            },
            spec: TenantInstanceSpec {
                jukebox: "jb".to_string(),
                category: "cat".to_string(),
                package: "pkg".to_string(),
                init_from: version.map(|v| InitFrom {
                    secret_name: None,
                    sub_path: None,
                    snapshot: "snap1".to_string(),
                    version: Some(v.to_string()),
                }),
                options: None,
            },
            status: installed_tag.map(|t| TenantInstanceStatus {
                tag: Some(t.to_string()),
                conditions: vec![],
                digest: None,
                tfstate: None,
                rhaistate: None,
                befores: None,
                vitals: None,
                scalables: None,
                others: None,
                posts: None,
                services: None,
                exports: None,
            }),
        }
    }

    fn make_package(name: &str, category: &str, tag: &str, usage: VynilPackageType) -> VynilPackage {
        VynilPackage {
            registry: "docker.io".to_string(),
            image: "test/image".to_string(),
            tag: tag.to_string(),
            metadata: VynilPackageMeta {
                name: name.to_string(),
                category: category.to_string(),
                description: String::new(),
                app_version: None,
                usage,
                features: vec![],
                backup_affinity: None,
            },
            requirements: vec![],
            recommandations: None,
            options: None,
            value_script: None,
        }
    }

    fn fake_client() -> kube::Client {
        // kube construit sa ClientConfig TLS dès la création du client ; sans CryptoProvider
        // installé, rustls 0.23.41 panique. Idempotent : .ok() ignore les appels suivants.
        rustls::crypto::ring::default_provider().install_default().ok();
        let config = kube::Config::new("http://localhost:9999".parse().unwrap());
        kube::Client::try_from(config).unwrap()
    }

    fn make_job_with_conditions(conds: &[(&str, &str)]) -> Job {
        Job {
            status: Some(JobStatus {
                conditions: Some(
                    conds
                        .iter()
                        .map(|(type_, status)| JobCondition {
                            type_: (*type_).to_string(),
                            status: (*status).to_string(),
                            ..Default::default()
                        })
                        .collect(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    // ── Tests is_job_terminal() and is_job_failed() ───────────────────────

    #[test]
    fn test_is_job_terminal_complete() {
        let job = make_job_with_conditions(&[("Complete", "True")]);
        assert!(is_job_terminal(&job));
    }

    #[test]
    fn test_is_job_terminal_failed() {
        let job = make_job_with_conditions(&[("Failed", "True")]);
        assert!(is_job_terminal(&job));
    }

    #[test]
    fn test_is_job_terminal_active() {
        let job = make_job_with_conditions(&[]);
        assert!(!is_job_terminal(&job));
    }

    #[test]
    fn test_is_job_terminal_no_status() {
        let job = Job::default();
        assert!(!is_job_terminal(&job));
    }

    #[test]
    fn test_is_job_terminal_failed_not_yet_true() {
        let job = make_job_with_conditions(&[("Failed", "False")]);
        assert!(!is_job_terminal(&job));
    }

    #[test]
    fn test_is_job_failed_true() {
        let job = make_job_with_conditions(&[("Failed", "True")]);
        assert!(is_job_failed(&job));
    }

    #[test]
    fn test_is_job_failed_complete() {
        let job = make_job_with_conditions(&[("Complete", "True")]);
        assert!(!is_job_failed(&job));
    }

    #[test]
    fn test_is_job_failed_active() {
        let job = make_job_with_conditions(&[]);
        assert!(!is_job_failed(&job));
    }

    #[test]
    fn test_is_job_failed_no_status() {
        let job = Job::default();
        assert!(!is_job_failed(&job));
    }

    #[test]
    fn test_is_job_failed_not_yet_true() {
        let job = make_job_with_conditions(&[("Failed", "False")]);
        assert!(!is_job_failed(&job));
    }

    // ── Tests init_from_version() ─────────────────────────────────────────

    #[test]
    fn test_init_from_version_tenant_with_version() {
        let inst = make_tenant(Some("1.5.0"), None);
        assert_eq!(inst.init_from_version(), Some("1.5.0"));
    }

    #[test]
    fn test_init_from_version_tenant_no_init_from() {
        let inst = make_tenant(None, None);
        assert_eq!(inst.init_from_version(), None);
    }

    #[test]
    fn test_init_from_version_system_default() {
        let inst = SystemInstance {
            metadata: kube::api::ObjectMeta::default(),
            spec: SystemInstanceSpec {
                jukebox: "jb".to_string(),
                category: "cat".to_string(),
                package: "pkg".to_string(),
                options: None,
            },
            status: None,
        };
        assert_eq!(inst.init_from_version(), None);
    }

    // ── Tests resolve_init_version() ─────────────────────────────────────

    #[tokio::test]
    async fn test_resolve_init_version_no_version() {
        let inst = make_tenant(None, None);
        let pck = make_package("pkg", "cat", "1.0.0", VynilPackageType::Tenant);
        let result = resolve_init_version(&inst, &pck, &[], &None, fake_client(), "default").await;
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn test_resolve_init_version_already_installed() {
        let inst = make_tenant(Some("1.5.0"), Some("2.0.0"));
        let pck = make_package("pkg", "cat", "1.0.0", VynilPackageType::Tenant);
        let result = resolve_init_version(&inst, &pck, &[], &None, fake_client(), "default").await;
        assert!(matches!(result, Ok(None)));
    }

    #[tokio::test]
    async fn test_resolve_init_version_found_in_cache() {
        let inst = make_tenant(Some("1.5.0"), None);
        let pck = make_package("pkg", "cat", "1.0.0", VynilPackageType::Tenant);
        let cached = make_package("pkg", "cat", "1.5.0", VynilPackageType::Tenant);
        let result = resolve_init_version(&inst, &pck, &[cached], &None, fake_client(), "default").await;
        assert!(matches!(result, Ok(Some(ref v)) if v == "1.5.0"));
    }

    #[tokio::test]
    #[ignore = "requires a real OCI registry"]
    async fn test_resolve_init_version_missing_in_registry() {
        // Covered by integration tests — requires a running OCI registry.
    }

    // ── Tests do_reconcile effective_tag selection ────────────────────────
    // These tests document the integration behavior: resolve_init_version()
    // return value determines the tag inserted into the Handlebars context.

    /// `do_reconcile` scenario 1: no initFrom → resolve returns None → use pck.tag
    #[tokio::test]
    async fn test_do_reconcile_tag_no_init_from() {
        let inst = make_tenant(None, None);
        let pck = make_package("pkg", "cat", "2.0.0", VynilPackageType::Tenant);
        let result = resolve_init_version(&inst, &pck, &[], &None, fake_client(), "default").await;
        assert!(matches!(result, Ok(None)));
        // Ok(None) → do_reconcile uses pck.tag ("2.0.0")
    }

    /// `do_reconcile` scenario 2: first install with valid version in cache → tag overridden
    #[tokio::test]
    async fn test_do_reconcile_tag_init_from_version_in_cache() {
        let inst = make_tenant(Some("1.5.0"), None);
        let pck = make_package("pkg", "cat", "2.0.0", VynilPackageType::Tenant);
        let cached = make_package("pkg", "cat", "1.5.0", VynilPackageType::Tenant);
        let result = resolve_init_version(&inst, &pck, &[cached], &None, fake_client(), "default").await;
        // Ok(Some("1.5.0")) → do_reconcile uses "1.5.0" instead of "2.0.0"
        assert!(matches!(result, Ok(Some(ref v)) if v == "1.5.0"));
    }

    /// `do_reconcile` scenario 3: version not in cache → OCI check required (ignored, needs registry)
    #[tokio::test]
    #[ignore = "requires a real OCI registry"]
    async fn test_do_reconcile_tag_init_from_version_missing() {
        // Instance with initFrom.version = "0.0.1", tag not in cache, not in registry.
        // Expected: Err(MissingInitVersion), no job created.
    }

    /// `do_reconcile` scenario 4: already installed (status.tag non-empty) → resolve returns None → upgrade path
    #[tokio::test]
    async fn test_do_reconcile_tag_already_installed_ignores_init_from() {
        let inst = make_tenant(Some("1.5.0"), Some("1.5.0"));
        let pck = make_package("pkg", "cat", "2.0.0", VynilPackageType::Tenant);
        let result = resolve_init_version(&inst, &pck, &[], &None, fake_client(), "default").await;
        // Ok(None) → do_reconcile uses pck.tag ("2.0.0") for normal upgrade
        assert!(matches!(result, Ok(None)));
    }

    // ── #361-T4 : le Job d'install porte le hash des exports consommés ─────

    /// Une requête reçue par le faux API server.
    #[derive(Clone, Debug)]
    struct Recorded {
        method: String,
        path: String,
        body: String,
    }

    /// Lit une requête HTTP/1.1 : en-têtes puis `content-length` octets de corps.
    fn read_request(stream: &mut std::net::TcpStream) -> Option<(String, String, String)> {
        use std::io::Read as _;
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0_u8; 4096];
        let head_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(read) => buf.extend_from_slice(chunk.get(..read).unwrap_or(&[])),
            }
        };
        let headers = std::str::from_utf8(buf.get(..head_end).unwrap_or(&[])).unwrap_or_default();
        let mut request_line = headers.lines().next()?.split(' ');
        let method = request_line.next()?.to_string();
        let path = request_line.next().unwrap_or_default().to_string();
        let length: usize = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < head_end.saturating_add(length) {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(read) => buf.extend_from_slice(chunk.get(..read).unwrap_or(&[])),
            }
        }
        let start = head_end.saturating_add(length);
        let body = std::str::from_utf8(buf.get(head_end..start).unwrap_or(&[]))
            .unwrap_or_default()
            .to_string();
        Some((method, path, body))
    }

    /// Réponse canned d'une route : le corps JSON de la première route dont le
    /// motif figure dans le chemin, sinon un 404.
    fn canned_response(path: &str, routes: &[(&str, Value)]) -> String {
        let (line, body) = routes
            .iter()
            .find(|(needle, _)| path.contains(needle))
            .map_or_else(
                || {
                    (
                        "HTTP/1.1 404 Not Found",
                        json!({
                            "kind": "Status",
                            "apiVersion": "v1",
                            "status": "Failure",
                            "message": "not found",
                            "reason": "NotFound",
                            "code": 404,
                        })
                        .to_string(),
                    )
                },
                |(_, value)| ("HTTP/1.1 200 OK", value.to_string()),
            );
        format!(
            "{line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Démarre un faux API server HTTP/1.1 : chaque requête est mémorisée avec
    /// son corps puis répondue par sa route. Rend l'URL de base du client kube et
    /// le journal des requêtes. Un thread par connexion, `std` seul : le corps
    /// d'une requête — donc le Job rendu — est lisible sans dépendance de plus.
    fn spawn_fake_api(routes: Vec<(&'static str, Value)>) -> (String, Arc<std::sync::Mutex<Vec<Recorded>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded: Arc<std::sync::Mutex<Vec<Recorded>>> = Arc::default();
        let journal = Arc::clone(&recorded);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(60)));
                let log = Arc::clone(&recorded);
                let routes = routes.clone();
                std::thread::spawn(move || {
                    use std::io::Write as _;
                    let Some((method, path, body)) = read_request(&mut stream) else {
                        return;
                    };
                    if let Ok(mut journal) = log.lock() {
                        journal.push(Recorded {
                            method,
                            path: path.clone(),
                            body,
                        });
                    }
                    let response = canned_response(&path, &routes);
                    let _ = std::io::Write::write_all(&mut stream, response.as_bytes());
                    let _ = stream.flush();
                });
            }
        });
        (format!("http://{addr}"), journal)
    }

    /// Réponse canned d'un Job : le corps que l'API server rend au patch SSA.
    fn job_response() -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": { "name": "service--apps--consumer", "namespace": "vynil-system" },
            "spec": { "template": { "metadata": {}, "spec": { "containers": [] } } },
        })
    }

    /// Client kube pointé sur le faux API server.
    fn client_at(url: &str) -> kube::Client {
        // kube construit sa ClientConfig TLS dès la création du client ; sans
        // CryptoProvider installé, rustls panique. Idempotent.
        rustls::crypto::ring::default_provider().install_default().ok();
        let config = kube::Config::new(url.parse().unwrap());
        kube::Client::try_from(config).unwrap()
    }

    /// Renderer portant le partial réel `operator/templates/package.yaml.hbs`.
    fn package_renderer() -> HandleBars<'static> {
        let mut hbs = HandleBars::new();
        hbs.register_partial_dir(std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/templates"
        )))
        .unwrap();
        hbs
    }

    /// `ServiceInstance` consommateur d'exports, jamais installé.
    fn make_consumer() -> ServiceInstance {
        ServiceInstance {
            metadata: kube::api::ObjectMeta {
                name: Some("consumer".to_string()),
                namespace: Some("apps".to_string()),
                ..Default::default()
            },
            spec: ServiceInstanceSpec {
                jukebox: "jb".to_string(),
                category: "cat".to_string(),
                package: "pkg".to_string(),
                init_from: None,
                options: None,
            },
            status: None,
        }
    }

    /// Paquet du consommateur : `declare` ajoute la requirement qui déclare le
    /// service d'exports `auth`, donc la clé d'exports.
    fn consumer_package(declare: bool) -> VynilPackage {
        VynilPackage {
            registry: "docker.io".to_string(),
            image: "test/image".to_string(),
            tag: "1.0.0".to_string(),
            metadata: VynilPackageMeta {
                name: "pkg".to_string(),
                category: "cat".to_string(),
                description: String::new(),
                app_version: None,
                usage: VynilPackageType::Service,
                features: vec![],
                backup_affinity: None,
            },
            requirements: if declare {
                vec![VynilPackageRequirement::SystemService("auth".to_string())]
            } else {
                vec![]
            },
            recommandations: None,
            options: None,
            value_script: None,
        }
    }

    /// `ServiceInstance` fournisseur : porte le service `auth` et publie
    /// `status.exports` seulement quand `hash` est fourni.
    fn provider(hash: Option<&str>) -> Value {
        let mut status = json!({
            "conditions": [],
            "services": [{ "key": "auth" }],
        });
        if let Some(hash) = hash {
            status["exports"] = json!({ "key": "auth", "hash": hash, "content": "contenu" });
        }
        json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "ServiceInstance",
            "metadata": { "name": "idp", "namespace": "vynil-system" },
            "spec": { "jukebox": "jb", "category": "cat", "package": "idp" },
            "status": status,
        })
    }

    /// Réponse de listage des `ServiceInstance`.
    fn service_list(items: &[Value]) -> Value {
        json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "ServiceInstanceList",
            "metadata": {},
            "items": items.to_vec(),
        })
    }

    /// Contexte de rendu complet du partial `package.yaml`, hors exports.
    fn render_context() -> Value {
        json!({
            "name": "consumer",
            "namespace": "apps",
            "package_type": "service",
            "package_action": "install",
            "job_name": "service--apps--consumer",
            "digest": "digest-1",
            "oci_mount": false,
            "use_secret": false,
            "tag": "1.0.0",
            "image": "test/image",
            "registry": "docker.io",
            "rec_crds": "",
            "rec_system_services": "",
            "rec_tenant_services": "",
            "ctrl_values": "\"{}\"",
            "log_level": "info",
            "agent_image": "agent:test",
            "label_key": "vynil.solidite.fr/tenant",
        })
    }

    /// Job rendu depuis le partial réel `operator/templates/package.yaml.hbs`.
    fn render_job(context: &Value) -> Value {
        let rendered = package_renderer().render("{{> package.yaml }}", context).unwrap();
        common::yamlhandler::yaml_str_to_json(&rendered).unwrap()
    }

    // Scenario: le Job d'agent se laisse évincer (#358)
    #[test]
    fn agent_job_pod_declares_its_disposable_volumes() {
        for oci_mount in [false, true] {
            let mut context = render_context();
            context["oci_mount"] = json!(oci_mount);
            let job = render_job(&context);
            assert_eq!(
                job.pointer("/spec/template/metadata/annotations/cluster-autoscaler.kubernetes.io~1safe-to-evict-local-volumes"),
                Some(&json!("package,cache")),
                "oci_mount={oci_mount}"
            );
        }
    }

    /// Variable `EXPORTS_HASH` du conteneur principal, `None` quand le Job ne la
    /// porte pas.
    fn exports_hash_of(job: &Value) -> Option<String> {
        job.pointer("/spec/template/spec/containers/0/env")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|entry| {
                (entry.get("name").and_then(Value::as_str) == Some("EXPORTS_HASH"))
                    .then(|| entry.get("value").and_then(Value::as_str).map(str::to_string))?
            })
    }

    /// Le Job privé de sa variable `EXPORTS_HASH` : deux rendus qui ne diffèrent
    /// que par ce hash sont égaux une fois celle-ci retirée.
    fn job_without_exports_hash(job: &Value) -> Value {
        let mut job = job.clone();
        if let Some(env) = job
            .pointer_mut("/spec/template/spec/containers/0/env")
            .and_then(Value::as_array_mut)
        {
            env.retain(|entry| entry.get("name").and_then(Value::as_str) != Some("EXPORTS_HASH"));
        }
        job
    }

    /// Job rendu pour un consommateur du service `auth` devant un cluster dont
    /// le listage des `ServiceInstance` répond `providers`, avec le journal des
    /// requêtes. Seul le pipeline d'exports est conduit ici, en direct : les
    /// lectures qui passent par le client global — `get_all_services_names`,
    /// namespaces du tenant — exigent un KUBECONFIG de process ; elles sont
    /// couvertes à part par `full_path_job`, qui relance le test en
    /// sous-processus, pas hors de portée d'un cluster simulé.
    async fn exports_job(providers: Vec<Value>, declare: bool) -> (Value, Vec<Recorded>) {
        let (url, recorded) = spawn_fake_api(vec![
            ("/serviceinstances", service_list(&providers)),
            ("/jobs/", job_response()),
        ]);
        let client = client_at(&url);
        let inst = make_consumer();
        let package = consumer_package(declare);
        let declared = common::exports::declared_services(&package.requirements, &[]);
        let mut context = render_context();
        apply_exports_hash(&inst, &declared, &mut context, &client)
            .await
            .unwrap();
        let journal = recorded.lock().unwrap().clone();
        (render_job(&context), journal)
    }

    /// Scenario « consumer job changes when the provider exports change » : un
    /// consommateur d'une clé dont le fournisseur publie `h1` puis `h2` porte
    /// des `EXPORTS_HASH` différents, et rien d'autre ne bouge.
    #[tokio::test]
    async fn consumer_job_changes_when_the_provider_exports_change() {
        let (job_h1, read_h1) = exports_job(vec![provider(Some("hash-h1"))], true).await;
        let (job_h2, _) = exports_job(vec![provider(Some("hash-h2"))], true).await;

        assert!(
            read_h1
                .iter()
                .any(|r| r.method == "GET" && r.path.contains("/serviceinstances")),
            "le consommateur doit lister les ServiceInstance : {read_h1:?}"
        );
        // sha256 de `auth=hash-h1\n`, puis `auth=hash-h2\n` (./exports.sdd).
        assert_eq!(
            exports_hash_of(&job_h1).as_deref(),
            Some("6eaa38d8c6c2b201f99d3ac808cfdf60329336385edf564f31fb0400830e58c9"),
            "les deux rendus portent un EXPORTS_HASH : {:?}",
            exports_hash_of(&job_h1)
        );
        assert_eq!(
            exports_hash_of(&job_h2).as_deref(),
            Some("84a0f1e95d9ad54a4769d81c9b895b255a67e5c4f274e6bb948da6df9b7d0e2f")
        );
        assert_ne!(job_h1, job_h2, "deux hashes différents changent le Job");
        assert_eq!(
            job_without_exports_hash(&job_h1),
            job_without_exports_hash(&job_h2),
            "seul EXPORTS_HASH change"
        );
    }

    /// Scenario « non consumer job is unchanged » : un paquet sans
    /// `system_service` ni `tenant_service`, ou sans fournisseur exportant, ne
    /// porte pas `EXPORTS_HASH` — et un paquet sans déclaration ne touche jamais
    /// au cluster.
    #[tokio::test]
    async fn non_consumer_job_is_unchanged() {
        // (a) Paquet sans aucune déclaration de service : pipeline complet, donc
        // aucun appel API d'exports et un Job rendu sans `EXPORTS_HASH`.
        let (url, recorded) = spawn_fake_api(vec![("/jobs/", job_response())]);
        let mut cache = BTreeMap::new();
        cache.insert("jb".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![consumer_package(false)],
        });
        let ctx = Arc::new(Context {
            client: client_at(&url),
            diagnostics: Arc::new(RwLock::new(Diagnostics::default())),
            metrics: Arc::new(crate::Metrics::default()),
            renderer: package_renderer(),
            base_context: json!({
                "agent_image": "agent:test",
                "log_level": "info",
                "label_key": "vynil.solidite.fr/tenant",
                "vynil_namespace": "vynil-system",
                "service_account": "vynil-agent",
            }),
            packages: Arc::new(RwLock::new(cache)),
        });
        let inst = make_consumer();
        let action = do_reconcile(&inst, ctx).await.unwrap();
        assert_eq!(action, Action::requeue(Duration::from_mins(15)));
        assert!(
            !recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path.contains("/serviceinstances")),
            "un paquet sans service déclaré ne liste jamais les ServiceInstance"
        );
        let applied = recorded
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.path.contains("/jobs/"))
            .expect("le Job d'install est appliqué")
            .clone();
        let job: Value = serde_json::from_str(&applied.body).unwrap();
        assert!(
            exports_hash_of(&job).is_none(),
            "le Job d'install d'un non consommateur ne porte pas EXPORTS_HASH : {job}"
        );

        // (b) Paquet qui déclare `auth` sans fournisseur exportant : rien ne se
        // résout, donc toujours pas de `EXPORTS_HASH`.
        let (job, _) = exports_job(vec![provider(None)], true).await;
        assert!(
            exports_hash_of(&job).is_none(),
            "sans fournisseur exportant, le Job ne porte pas EXPORTS_HASH : {job}"
        );
    }

    // ── #361-T4b : chemin complet de do_reconcile face au faux API server ────

    /// Contexte de base partagé par le pipeline enfant et les tests in-process.
    fn render_base_context() -> Value {
        json!({
            "agent_image": "agent:test",
            "log_level": "info",
            "label_key": "vynil.solidite.fr/tenant",
            "vynil_namespace": "vynil-system",
            "service_account": "vynil-agent",
        })
    }

    /// Paquet consommateur déclarant ses services d'exports par requirements.
    fn declaring_package(usage: VynilPackageType, declared: Vec<VynilPackageRequirement>) -> VynilPackage {
        VynilPackage {
            registry: "docker.io".to_string(),
            image: "test/image".to_string(),
            tag: "1.0.0".to_string(),
            metadata: VynilPackageMeta {
                name: "pkg".to_string(),
                category: "cat".to_string(),
                description: String::new(),
                app_version: None,
                usage,
                features: vec![],
                backup_affinity: None,
            },
            requirements: declared,
            recommandations: None,
            options: None,
            value_script: None,
        }
    }

    /// `SystemInstance` consommateur d'exports, jamais installé.
    fn make_system_consumer() -> SystemInstance {
        SystemInstance {
            metadata: kube::api::ObjectMeta {
                name: Some("consumer".to_string()),
                namespace: Some("apps".to_string()),
                ..Default::default()
            },
            spec: SystemInstanceSpec {
                jukebox: "jb".to_string(),
                category: "cat".to_string(),
                package: "pkg".to_string(),
                options: None,
            },
            status: None,
        }
    }

    /// `TenantInstance` consommateur d'exports dans le namespace `apps`,
    /// jamais installé.
    fn make_tenant_consumer() -> TenantInstance {
        TenantInstance {
            metadata: kube::api::ObjectMeta {
                name: Some("consumer".to_string()),
                namespace: Some("apps".to_string()),
                ..Default::default()
            },
            spec: TenantInstanceSpec {
                jukebox: "jb".to_string(),
                category: "cat".to_string(),
                package: "pkg".to_string(),
                init_from: None,
                options: None,
            },
            status: None,
        }
    }

    /// Le namespace `apps`, porteur du label tenant `tenant-a`.
    fn tenant_namespace() -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "PartialObjectMetadata",
            "metadata": {
                "name": "apps",
                "labels": { "vynil.solidite.fr/tenant": "tenant-a" },
            },
        })
    }

    /// Listage des namespaces du tenant `tenant-a` : `apps` et `other`.
    fn tenant_namespace_list() -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "PartialObjectMetadataList",
            "metadata": {},
            "items": [
                tenant_namespace(),
                {
                    "apiVersion": "v1",
                    "kind": "PartialObjectMetadata",
                    "metadata": { "name": "other" },
                },
            ],
        })
    }

    /// `TenantInstance` fournisseur de la clé `auth` dans le namespace `apps`.
    fn tenant_provider() -> Value {
        json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "TenantInstance",
            "metadata": { "name": "tproof", "namespace": "apps" },
            "spec": { "jukebox": "jb", "category": "cat", "package": "tproof" },
            "status": {
                "conditions": [],
                "services": [{ "key": "auth" }],
                "exports": { "key": "auth", "hash": "tenant-hash", "content": "contenu" },
            },
        })
    }

    /// Réponse de listage des `TenantInstance`.
    fn tenant_instance_list(items: &[Value]) -> Value {
        json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "TenantInstanceList",
            "metadata": {},
            "items": items.to_vec(),
        })
    }

    /// Kubeconfig pointant sur le serveur factice, namespace contrôleur
    /// `vynil-system` : c'est par lui que `common::context::get_client_async`
    /// (`Client::try_default()`) atteint le faux API server dans le sous-processus.
    fn kubeconfig_for(url: &str) -> String {
        format!(
            r"apiVersion: v1
kind: Config
clusters:
- name: fake
  cluster:
    server: {url}
contexts:
- name: fake
  context:
    cluster: fake
    user: fake
    namespace: vynil-system
current-context: fake
users:
- name: fake
  user: {{}}
"
        )
    }

    /// Branche sous-processus de [`full_path_job`] : `VYNIL_T4_FULL_PATH` nomme
    /// le kind à reconcilier. Elle conduit `do_reconcile` en entier face au
    /// serveur factice du parent — les lectures hors paramètre `client`
    /// (client global de `ServiceInstance::get_all_services_names`, namespaces
    /// et `TenantInstance` du tenant) passent par le KUBECONFIG que le parent a
    /// posé — puis répond. Vrai quand le test tourne en sous-processus.
    async fn full_path_child() -> bool {
        let Some(which) = std::env::var("VYNIL_T4_FULL_PATH").ok() else {
            return false;
        };
        rustls::crypto::ring::default_provider().install_default().ok();
        let client = common::context::get_client_async().await;
        let pck = match which.as_str() {
            "service" => declaring_package(VynilPackageType::Service, vec![
                VynilPackageRequirement::SystemService("auth".to_string()),
            ]),
            "system" => declaring_package(VynilPackageType::System, vec![
                VynilPackageRequirement::SystemService("auth".to_string()),
            ]),
            "tenant" => declaring_package(VynilPackageType::Tenant, vec![
                VynilPackageRequirement::TenantService("auth".to_string()),
                VynilPackageRequirement::SystemService("auth".to_string()),
            ]),
            other => panic!("VYNIL_T4_FULL_PATH inconnu : {other:?}"),
        };
        let mut cache = BTreeMap::new();
        cache.insert("jb".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![pck],
        });
        let ctx = Arc::new(Context {
            client,
            diagnostics: Arc::new(RwLock::new(Diagnostics::default())),
            metrics: Arc::new(crate::Metrics::default()),
            renderer: package_renderer(),
            base_context: render_base_context(),
            packages: Arc::new(RwLock::new(cache)),
        });
        let action = match which.as_str() {
            "service" => do_reconcile(&make_consumer(), ctx).await.unwrap(),
            "system" => do_reconcile(&make_system_consumer(), ctx).await.unwrap(),
            "tenant" => do_reconcile(&make_tenant_consumer(), ctx).await.unwrap(),
            other => panic!("VYNIL_T4_FULL_PATH inconnu : {other:?}"),
        };
        assert_eq!(
            action,
            Action::requeue(tokio::time::Duration::from_mins(15)),
            "la passe d'install se termine par un requeue de 15 minutes"
        );
        true
    }

    /// Chemin complet #361-T4 : serveur factice, KUBECONFIG temporaire, puis un
    /// sous-processus qui relance ce test (`--exact`) pour conduire `do_reconcile`
    /// en entier. Rend le Job appliqué (lu du journal) et le journal. Le parent
    /// doit voir « 1 passed » dans la sortie de l'enfant : un filtre `--exact`
    /// qui ne matche rien tourne 0 test et réussit quand même.
    fn full_path_job(
        which: &str,
        test_name: &str,
        routes: Vec<(&'static str, Value)>,
    ) -> (Value, Vec<Recorded>) {
        let (url, recorded) = spawn_fake_api(routes);
        let kubeconfig =
            std::env::temp_dir().join(format!("vynil-t4-full-path-{which}-{}.yaml", std::process::id()));
        std::fs::write(&kubeconfig, kubeconfig_for(&url)).unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("instance_common::tests::{test_name}")])
            .env("KUBECONFIG", &kubeconfig)
            // sans repli in-cluster : un kubeconfig illisible ne doit jamais
            // envoyer le test sur un vrai cluster
            .env_remove("KUBERNETES_SERVICE_HOST")
            .env("VYNIL_T4_FULL_PATH", which)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&kubeconfig);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let journal = recorded.lock().unwrap().clone();
        let seen = journal
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect::<Vec<_>>();
        assert!(
            out.status.success(),
            "le do_reconcile du sous-processus doit réussir : {stdout}{stderr} requêtes vues : {seen:?}"
        );
        assert!(
            stdout.contains("1 passed"),
            "le sous-processus doit exécuter exactement ce test, pas 0 test : {stdout}"
        );
        let applied = journal
            .iter()
            .find(|r| r.path.contains("/jobs/"))
            .expect("le Job d'install est appliqué")
            .clone();
        let job: Value = serde_json::from_str(&applied.body).unwrap();
        (job, journal)
    }

    /// Scenario « le pipeline complet pose `EXPORTS_HASH` côté service » : un
    /// consommateur `ServiceInstance`, `do_reconcile` en entier en
    /// sous-processus, obtient un Job appliqué portant l'`EXPORTS_HASH` du
    /// fournisseur résolu depuis le cluster.
    #[tokio::test]
    async fn reconcile_full_path_stamps_the_service_consumer_job() {
        if full_path_child().await {
            return;
        }
        let (job, journal) = full_path_job(
            "service",
            "reconcile_full_path_stamps_the_service_consumer_job",
            vec![
                ("/serviceinstances", service_list(&[provider(Some("svc-hash"))])),
                ("/jobs/", job_response()),
            ],
        );
        assert!(
            journal
                .iter()
                .any(|r| r.method == "GET" && r.path.contains("/serviceinstances")),
            "le consommateur doit lister les ServiceInstance : {journal:?}"
        );
        // sha256 de `auth=svc-hash\n` (./exports.sdd).
        assert_eq!(
            exports_hash_of(&job).as_deref(),
            Some("ca859f38207d932fd0cfdd4ca7538e4c5a27252c835f2f7655e5416ca9945618"),
            "le Job appliqué par do_reconcile porte EXPORTS_HASH : {job}"
        );
    }

    /// Scenario « le pipeline complet pose `EXPORTS_HASH` côté system » : même
    /// chemin complet pour un consommateur `SystemInstance`.
    #[tokio::test]
    async fn reconcile_full_path_stamps_the_system_consumer_job() {
        if full_path_child().await {
            return;
        }
        let (job, journal) = full_path_job(
            "system",
            "reconcile_full_path_stamps_the_system_consumer_job",
            vec![
                ("/serviceinstances", service_list(&[provider(Some("sys-hash"))])),
                ("/jobs/", job_response()),
            ],
        );
        assert!(
            journal
                .iter()
                .any(|r| r.method == "GET" && r.path.contains("/serviceinstances")),
            "le consommateur doit lister les ServiceInstance : {journal:?}"
        );
        // sha256 de `auth=sys-hash\n` (./exports.sdd).
        assert_eq!(
            exports_hash_of(&job).as_deref(),
            Some("a7387664fe3684e4631bf6f6d4f50b250ea024418838a454734b8edbbc487863"),
            "le Job appliqué par do_reconcile porte EXPORTS_HASH : {job}"
        );
    }

    /// Scenario « le fournisseur tenant bat le fournisseur system » : un
    /// consommateur `TenantInstance` qui déclare `auth` dans les deux scopes —
    /// `do_reconcile` en entier en sous-processus — résout le `TenantInstance`
    /// de son tenant alors qu'un `ServiceInstance` porte aussi la clé ; le Job
    /// appliqué porte le hash du fournisseur tenant.
    #[tokio::test]
    async fn reconcile_full_path_lets_the_tenant_provider_win() {
        if full_path_child().await {
            return;
        }
        let (job, journal) = full_path_job(
            "tenant",
            "reconcile_full_path_lets_the_tenant_provider_win",
            vec![
                ("/api/v1/namespaces/apps", tenant_namespace()),
                ("/api/v1/namespaces?", tenant_namespace_list()),
                (
                    "/namespaces/apps/tenantinstances",
                    tenant_instance_list(&[tenant_provider()]),
                ),
                ("/namespaces/other/tenantinstances", tenant_instance_list(&[])),
                // Le fournisseur system porte lui aussi `auth`, avec un autre
                // hash : si le côté tenant ne gagnait pas, le Job porterait sa
                // valeur (`auth=svc-hash`) à la place.
                ("/serviceinstances", service_list(&[provider(Some("svc-hash"))])),
                ("/jobs/", job_response()),
            ],
        );
        assert!(
            journal
                .iter()
                .any(|r| r.path.contains("/namespaces/apps/tenantinstances"))
                && journal
                    .iter()
                    .any(|r| r.path.contains("/namespaces/other/tenantinstances")),
            "le consommateur doit lister les TenantInstance de chaque namespace du tenant : {journal:?}"
        );
        // sha256 de `auth=tenant-hash\n`, et non celui de `auth=svc-hash\n`.
        assert_eq!(
            exports_hash_of(&job).as_deref(),
            Some("bcc870e004ddb3c622aeae2ba572d8137ee254e3735b4187b05724970e63efaa"),
            "le fournisseur tenant bat le fournisseur system : {job}"
        );
    }
}
