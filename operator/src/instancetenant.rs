use crate::{
    Error, Reconciler, Result, TenantInstance,
    instance_common::{
        InstanceKind, RecoContext, build_base_recommendations, do_cleanup, do_reconcile, list_instances_json,
        run_with_finalizer,
    },
    manager::Context,
    metrics::ReconcileMeasurerInstance,
};
use async_trait::async_trait;
use common::{
    exports::ConsumerKind,
    rhaihandler::Script,
    vynilpackage::{VynilPackageRecommandation, VynilPackageRequirement, VynilPackageType},
};
use kube::{Client, api::Api, runtime::controller::Action};
use opentelemetry::trace::TraceId;
use std::sync::Arc;
use tokio::time::Duration;
use tracing::instrument;

// ── InstanceKind implementation ───────────────────────────────────────────────

#[async_trait]
impl InstanceKind for TenantInstance {
    fn type_name() -> &'static str {
        "tenant"
    }

    fn finalizer_name() -> &'static str {
        "tenantinstances.vynil.solidite.fr"
    }

    fn package_type() -> VynilPackageType {
        VynilPackageType::Tenant
    }

    fn spec_jukebox(&self) -> &str {
        &self.spec.jukebox
    }

    fn spec_category(&self) -> &str {
        &self.spec.category
    }

    fn spec_package(&self) -> &str {
        &self.spec.package
    }

    fn current_tag(&self) -> String {
        self.status
            .as_ref()
            .and_then(|s| s.tag.clone())
            .unwrap_or_default()
    }

    fn init_from_version(&self) -> Option<&str> {
        self.spec.init_from.as_ref()?.version.as_deref()
    }

    fn have_child(&self) -> bool {
        self.have_child()
    }

    fn get_options_digest(&mut self) -> String {
        self.get_options_digest()
    }

    fn consumer_kind() -> ConsumerKind {
        ConsumerKind::Tenant
    }

    /// Nom du tenant et `TenantInstance` de ses namespaces (#361-T4) : les mêmes
    /// lectures que `context.tenant.name` et `context.tenant.namespaces` côté
    /// agent, dans le même ordre.
    async fn exports_tenant(&self) -> Result<Option<(String, Vec<serde_json::Value>)>> {
        let tenant = self.get_tenant_name().await?;
        let client = common::context::get_client_async().await;
        let mut instances: Vec<serde_json::Value> = Vec::new();
        for namespace in self.get_tenant_namespaces().await? {
            let api = Api::<Self>::namespaced(client.clone(), &namespace);
            instances.extend(list_instances_json(&api).await?);
        }
        Ok(Some((tenant, instances)))
    }

    async fn set_missing_box(mut self, jukebox: String) -> Result<Self> {
        Self::set_missing_box(&mut self, jukebox).await
    }

    async fn set_missing_package(mut self, category: String, package: String) -> Result<Self> {
        Self::set_missing_package(&mut self, category, package).await
    }

    async fn set_missing_requirement(mut self, reason: String) -> Result<Self> {
        Self::set_missing_requirement(&mut self, reason).await
    }

    async fn clear_missing_lookup(mut self) -> Result<Self> {
        Self::clear_missing_lookup(&mut self).await
    }

    async fn set_missing_init_version(mut self, version: String) -> Result<Self> {
        Self::set_missing_init_version(&mut self, version).await
    }

    async fn check_requirements(
        &self,
        reqs: Vec<VynilPackageRequirement>,
        client: Client,
    ) -> Result<Option<Action>> {
        for req in reqs {
            let (outcome, message, requeue) = req.check_tenant(self, client.clone()).await?;
            if !outcome {
                self.clone().set_missing_requirement(message).await?;
                return Ok(Some(Action::requeue(Duration::from_secs(requeue))));
            }
        }
        Ok(None)
    }

    /// `TenantInstance` additionally handles the `TenantService` recommendation variant.
    async fn build_recommendations(
        &self,
        recos: Option<Vec<VynilPackageRecommandation>>,
        client: Client,
    ) -> Result<RecoContext> {
        let mut rec_tenant_services: Vec<String> = Vec::new();
        // Collect tenant service names before iterating over recos
        let current_tenant_services = self.get_tenant_services_names().await?;

        // Separate TenantService entries from the rest so that
        // build_base_recommendations can handle CRDs and SystemServices.
        let (tenant_recos, base_recos): (Vec<_>, Vec<_>) = recos
            .unwrap_or_default()
            .into_iter()
            .partition(|r| matches!(r, VynilPackageRecommandation::TenantService(_)));

        for reco in tenant_recos {
            if let VynilPackageRecommandation::TenantService(svc) = reco
                && current_tenant_services.contains(&svc)
            {
                rec_tenant_services.push(svc);
            }
        }
        rec_tenant_services.sort();

        let (crds, system_services) = build_base_recommendations(Some(base_recos), client).await?;
        Ok(RecoContext {
            crds,
            system_services,
            tenant_services: rec_tenant_services,
        })
    }

    fn set_rhai_instance(&self, rhai: &mut Script) {
        rhai.ctx.set_value("instance", self.clone());
    }

    fn count_and_measure_metrics(&self, ctx: &Context, trace_id: &TraceId) -> ReconcileMeasurerInstance {
        ctx.metrics.tenant_instance.count_and_measure(self, trace_id)
    }

    fn record_reconcile_failure(&self, ctx: &Context, error: &Error) {
        ctx.metrics.tenant_instance.reconcile_failure(self, error);
    }
}

// ── Reconciler implementation ─────────────────────────────────────────────────

#[async_trait]
impl Reconciler for TenantInstance {
    /// Runs the shared reconcile pipeline for this instance kind.
    ///
    /// # Errors
    ///
    /// Returns the [`common::Error`] raised by the shared reconcile pipeline.
    async fn reconcile(&self, ctx: Arc<Context>) -> Result<Action> {
        Box::pin(do_reconcile(self, ctx)).await
    }

    /// Runs the shared cleanup/finalizer pipeline for this instance kind.
    ///
    /// # Errors
    ///
    /// Returns the [`common::Error`] raised by the shared cleanup pipeline.
    async fn cleanup(&self, ctx: Arc<Context>) -> Result<Action> {
        Box::pin(do_cleanup(self, ctx)).await
    }
}

// ── Controller entry points ───────────────────────────────────────────────────

#[instrument(skip(ctx, inst), fields(trace_id))]
/// Reconcile entry point used by the controller runtime.
///
/// # Errors
///
/// Returns the [`common::Error`] raised by the reconcile/cleanup pipeline.
pub async fn reconcile(inst: Arc<TenantInstance>, ctx: Arc<Context>) -> Result<Action> {
    Box::pin(run_with_finalizer(inst, ctx)).await
}

#[must_use]
pub fn error_policy(inst: Arc<TenantInstance>, error: &Error, ctx: Arc<Context>) -> Action {
    // A still-running delete job is an expected transient state, not a failure:
    // requeue quickly without polluting failure metrics.
    if matches!(error, Error::CleanupInProgress(_)) {
        return Action::requeue(Duration::from_secs(30));
    }

    tracing::warn!(
        "reconcile failed for TenantInstance '{:?}.{:?}': {:?}",
        inst.metadata.namespace,
        inst.metadata.name,
        error
    );
    inst.record_reconcile_failure(&ctx, error);
    drop(inst);
    drop(ctx);
    Action::requeue(Duration::from_mins(5))
}
