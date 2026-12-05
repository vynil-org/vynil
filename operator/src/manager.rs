use crate::{
    JukeBox, Metrics, ServiceInstance, SystemInstance, TenantInstance, instanceservice, instancesystem,
    instancetenant, jukebox,
};
use chrono::{DateTime, Utc};
use common::{handlebarshandler::HandleBars, vynilpackage::VynilPackage};
use futures::{FutureExt, StreamExt, future::BoxFuture};
use kube::{
    ResourceExt,
    api::{Api, ListParams, ObjectList},
    client::Client,
    runtime::{controller::Controller, events::Reporter, watcher::Config},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, future::Future, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::RwLock;

/// Calls `f` (receiving the 1-based attempt number) at most `attempts` times.
///
/// Sleeps `base * 2^(n-1)` between two failures and never after the last one.
/// Returns the first `Ok`, or the last `Err` when every attempt failed.
///
/// # Errors
///
/// Propagates the error returned by the failing attempts.
pub async fn retry_with_backoff<T, E, F, Fut>(attempts: u32, base: Duration, mut f: F) -> Result<T, E>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let attempts = attempts.max(1);
    let mut result = f(1).await;
    let mut factor = 1u32;
    for n in 2..=attempts {
        if result.is_ok() {
            break;
        }
        tokio::time::sleep(base.saturating_mul(factor)).await;
        factor = factor.saturating_mul(2);
        result = f(n).await;
    }
    result
}

#[derive(Debug)]
pub struct JukeCacheItem {
    pub pull_secret: Option<String>,
    pub packages: Vec<VynilPackage>,
}

// Context for our reconciler
#[derive(Clone)]
pub struct Context {
    /// Kubernetes client
    pub client: Client,
    /// Diagnostics read by the web server
    pub diagnostics: Arc<RwLock<Diagnostics>>,
    /// Prometheus metrics
    pub metrics: Arc<Metrics>,
    /// handlebars renderer
    pub renderer: HandleBars<'static>,
    /// Base context
    pub base_context: Value,
    /// Packages cache
    pub packages: Arc<RwLock<BTreeMap<String, JukeCacheItem>>>,
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("client", &"kube::Client")
            .field("diagnostics", &self.diagnostics)
            .field("metrics", &self.metrics)
            .field("renderer", &"handlebars::HandleBars")
            .field("base_context", &self.base_context)
            .field("packages", &self.packages)
            .finish()
    }
}
pub(crate) fn cache_entry_differs(cache: &BTreeMap<String, JukeCacheItem>, jukebox: &JukeBox) -> bool {
    let Some(status) = &jukebox.status else {
        return false;
    };
    cache.get(&jukebox.name_any()).is_none_or(|entry| {
        entry.packages != status.packages || entry.pull_secret != jukebox.spec.pull_secret
    })
}

pub(crate) fn upsert_cache_entry(cache: &mut BTreeMap<String, JukeCacheItem>, jukebox: &JukeBox) {
    let Some(status) = &jukebox.status else { return };
    cache.insert(jukebox.name_any(), JukeCacheItem {
        pull_secret: jukebox.spec.pull_secret.clone(),
        packages: status.packages.clone(),
    });
}

impl Context {
    pub async fn upsert_jukebox_cache(&self, jukebox: &JukeBox) {
        let mut cache = self.packages.write().await;
        upsert_cache_entry(&mut cache, jukebox);
    }

    pub async fn remove_jukebox_cache(&self, name: &str) {
        self.packages.write().await.remove(name);
    }

    pub async fn cache_needs_update(&self, jukebox: &JukeBox) -> bool {
        let cache = self.packages.read().await;
        cache_entry_differs(&cache, jukebox)
    }

    pub async fn set_package_cache(&self, list: &ObjectList<JukeBox>) {
        let mut cache = BTreeMap::new();
        for juke in list.items.clone() {
            if let Some(status) = juke.status.clone() {
                cache.insert(juke.name_any(), JukeCacheItem {
                    pull_secret: juke.spec.pull_secret.clone(),
                    packages: status.packages,
                });
            }
        }
        let jukes = list
            .items
            .clone()
            .iter()
            .map(kube::ResourceExt::name_any)
            .reduce(|j, r| format!("{j},{r}"))
            .unwrap_or(String::new());
        if cache.is_empty() {
            tracing::warn!("No packages found from the jukebox list ({jukes}) to update the cache");
        } else {
            let len = cache.len();
            let mut count = 0usize;
            for items in cache.values() {
                count = count.saturating_add(items.packages.len());
            }
            tracing::info!("Updating packages cache with {count} packages from {len} jukebox: {jukes}");
            *self.packages.write().await = cache;
            tracing::debug!("Updating packages cache done");
        }
    }
}

/// Diagnostics to be exposed by the web server
#[derive(Clone, Debug, Serialize)]
pub struct Diagnostics {
    #[serde(deserialize_with = "from_ts")]
    pub last_event: DateTime<Utc>,
    #[serde(skip)]
    pub reporter: Reporter,
}
impl Default for Diagnostics {
    fn default() -> Self {
        Self {
            last_event: Utc::now(),
            reporter: "vynil-controller".into(),
        }
    }
}

/// Data owned by the Manager
#[derive(Clone, Default, Debug)]
pub struct Manager {
    /// Diagnostics populated by the reconciler
    diagnostics: Arc<RwLock<Diagnostics>>,
    /// Metrics
    metrics: Arc<Metrics>,
}

/// Manager that owns a Controller for `JukeBox`, `SystemInstance`, and `TenantInstance`
impl Manager {
    /// # Panics
    ///
    /// Panics if the Kubernetes client cannot be created, or if one of the four CRDs is not
    /// installed in the cluster.
    pub async fn new() -> (
        Self,
        BoxFuture<'static, ()>,
        BoxFuture<'static, ()>,
        BoxFuture<'static, ()>,
        BoxFuture<'static, ()>,
    ) {
        let client = match Client::try_default().await {
            Ok(c) => c,
            Err(e) => panic!("cannot create the Kubernetes client: {e}"),
        };
        let manager = Self::default();
        let context = Self::build_context(&manager, &client).await;

        let jbs = Api::<JukeBox>::all(client.clone());
        let tnts = Api::<TenantInstance>::all(client.clone());
        let svcs = Api::<ServiceInstance>::all(client.clone());
        let stms = Api::<SystemInstance>::all(client);
        // Ensure CRD is installed before loop-watching
        let limit1 = ListParams::default().limit(1);
        if let Err(e) = jbs.list(&limit1).await {
            panic!("is a CRD installed? {e}");
        }
        if let Err(e) = tnts.list(&limit1).await {
            panic!("is a CRD installed? {e}");
        }
        if let Err(e) = stms.list(&limit1).await {
            panic!("is a CRD installed? {e}");
        }
        if let Err(e) = svcs.list(&limit1).await {
            panic!("is a CRD installed? {e}");
        }

        // All good. Start controller and return its future.
        let controller_jbs = Controller::new(jbs, Config::default().any_semantic())
            .run(jukebox::reconcile, jukebox::error_policy, context.clone())
            .filter_map(|x| async move { std::result::Result::ok(x) })
            .for_each(|_| futures::future::ready(()))
            .boxed();
        let controller_tnts = Controller::new(tnts, Config::default().any_semantic())
            .run(
                instancetenant::reconcile,
                instancetenant::error_policy,
                context.clone(),
            )
            .filter_map(|x| async move { std::result::Result::ok(x) })
            .for_each(|_| futures::future::ready(()))
            .boxed();
        let controller_stms = Controller::new(stms, Config::default().any_semantic())
            .run(
                instancesystem::reconcile,
                instancesystem::error_policy,
                context.clone(),
            )
            .filter_map(|x| async move { std::result::Result::ok(x) })
            .for_each(|_| futures::future::ready(()))
            .boxed();
        let controller_svcs = Controller::new(svcs, Config::default().any_semantic())
            .run(
                instanceservice::reconcile,
                instanceservice::error_policy,
                context.clone(),
            )
            .filter_map(|x| async move { std::result::Result::ok(x) })
            .for_each(|_| futures::future::ready(()))
            .boxed();
        (
            manager,
            controller_jbs,
            controller_tnts,
            controller_stms,
            controller_svcs,
        )
    }

    /// Build the shared reconciler context: renderer, base env, initial jukebox package cache.
    async fn build_context(manager: &Self, client: &Client) -> Arc<Context> {
        let controller_dir =
            std::env::var("CONTROLLER_BASE_DIR").unwrap_or_else(|_| "./operator".to_string());
        let mut hbs = HandleBars::new();
        match hbs.register_partial_dir(PathBuf::from(format!("{controller_dir}/templates"))) {
            Ok(()) => (),
            Err(e) => tracing::warn!("Registering template generated: {e}"),
        }
        let packages: Arc<RwLock<BTreeMap<String, JukeCacheItem>>> = Arc::default();
        let list = retry_with_backoff(5, Duration::from_secs(1), |n| async move {
            let r = JukeBox::list().await;
            if let Err(e) = &r {
                tracing::warn!("While listing jukebox (attempt {n}/5): {e:?}");
            }
            r
        })
        .await;
        match list {
            Ok(list) => {
                let mut cache = BTreeMap::new();
                for juke in list.items.clone() {
                    if let Some(status) = juke.status.clone() {
                        cache.insert(juke.name_any(), JukeCacheItem {
                            pull_secret: juke.spec.pull_secret.clone(),
                            packages: status.packages,
                        });
                    }
                }
                tracing::debug!("Initialize packages cache");
                *packages.write().await = cache;
                tracing::debug!("Initialize packages cache done");
            }
            Err(e) => tracing::warn!("Giving up listing jukebox after 5 attempts: {e:?}"),
        }

        Arc::new(Context {
            client: client.clone(),
            metrics: manager.metrics.clone(),
            diagnostics: manager.diagnostics.clone(),
            renderer: hbs,
            base_context: json!({
                "vynil_namespace": std::env::var("VYNIL_NAMESPACE").unwrap_or_else(|_| "vynil-system".to_string()),
                "agent_image": std::env::var("AGENT_IMAGE").unwrap_or_else(|_| common::DEFAULT_AGENT_IMAGE.to_string()),
                "service_account": std::env::var("AGENT_ACCOUNT").unwrap_or_else(|_| "vynil-agent".to_string()),
                "log_level": std::env::var("AGENT_LOG_LEVEL").unwrap_or_else(|_| "info".to_string()),
                "label_key": std::env::var("TENANT_LABEL").unwrap_or_else(|_| "vynil.solidite.fr/tenant".to_string()),
            }),
            packages,
        })
    }

    /// Metrics getter
    #[must_use]
    pub fn metrics(&self) -> String {
        let mut buffer = String::new();
        for reg in [
            &self.metrics.reg_box,
            &self.metrics.reg_sys,
            &self.metrics.reg_svc,
            &self.metrics.reg_tnt,
        ] {
            if let Err(e) = prometheus_client::encoding::text::encode_registry(&mut buffer, reg) {
                tracing::error!("encoding prometheus registry failed: {e}");
            }
        }
        if let Err(e) = prometheus_client::encoding::text::encode_eof(&mut buffer) {
            tracing::error!("encoding prometheus EOF failed: {e}");
        }
        buffer
    }

    /// State getter
    pub async fn diagnostics(&self) -> Diagnostics {
        self.diagnostics.read().await.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{
        jukebox::{JukeBoxSpec, JukeBoxStatus},
        vynilpackage::{VynilPackage, VynilPackageMeta, VynilPackageType},
    };
    use kube::api::ObjectMeta;

    fn make_pkg(category: &str, name: &str) -> VynilPackage {
        VynilPackage {
            registry: String::new(),
            image: String::new(),
            tag: String::new(),
            metadata: VynilPackageMeta {
                name: name.to_string(),
                category: category.to_string(),
                description: String::new(),
                app_version: None,
                usage: VynilPackageType::default(),
                features: vec![],
                backup_affinity: None,
            },
            requirements: vec![],
            recommandations: None,
            options: None,
            value_script: None,
        }
    }

    fn make_jukebox(name: &str, packages: Vec<VynilPackage>, pull_secret: Option<String>) -> JukeBox {
        JukeBox {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                ..Default::default()
            },
            spec: JukeBoxSpec {
                schedule: "0 * * * *".to_string(),
                pull_secret,
                source: None,
                maturity: None,
            },
            status: Some(JukeBoxStatus {
                conditions: vec![],
                packages,
            }),
        }
    }

    #[test]
    fn cache_entry_differs_when_not_in_cache() {
        let cache = BTreeMap::new();
        let jb = make_jukebox("box-a", vec![make_pkg("db", "pg")], None);
        assert!(cache_entry_differs(&cache, &jb));
    }

    #[test]
    fn cache_entry_differs_when_packages_changed() {
        let mut cache = BTreeMap::new();
        cache.insert("box-a".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![make_pkg("db", "old")],
        });
        let jb = make_jukebox("box-a", vec![make_pkg("db", "pg")], None);
        assert!(cache_entry_differs(&cache, &jb));
    }

    #[test]
    fn cache_entry_idempotent_when_status_unchanged() {
        let pkg = make_pkg("db", "pg");
        let mut cache = BTreeMap::new();
        cache.insert("box-a".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![pkg.clone()],
        });
        let jb = make_jukebox("box-a", vec![pkg], None);
        assert!(!cache_entry_differs(&cache, &jb));
    }

    #[test]
    fn cache_entry_differs_when_pull_secret_changed() {
        let pkg = make_pkg("db", "pg");
        let mut cache = BTreeMap::new();
        cache.insert("box-a".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![pkg.clone()],
        });
        let jb = make_jukebox("box-a", vec![pkg], Some("new-secret".to_string()));
        assert!(cache_entry_differs(&cache, &jb));
    }

    #[test]
    fn cache_entry_does_not_differ_when_no_status() {
        let cache = BTreeMap::new();
        let mut jb = make_jukebox("box-a", vec![], None);
        jb.status = None;
        assert!(!cache_entry_differs(&cache, &jb));
    }

    #[test]
    fn upsert_cache_entry_inserts_new() {
        let mut cache = BTreeMap::new();
        let jb = make_jukebox("box-a", vec![make_pkg("db", "pg")], None);
        upsert_cache_entry(&mut cache, &jb);
        assert!(cache.contains_key("box-a"));
        assert_eq!(cache["box-a"].packages.len(), 1);
    }

    #[test]
    fn upsert_cache_entry_updates_existing() {
        let mut cache = BTreeMap::new();
        cache.insert("box-a".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![make_pkg("db", "old")],
        });
        let jb = make_jukebox("box-a", vec![make_pkg("db", "new")], None);
        upsert_cache_entry(&mut cache, &jb);
        assert_eq!(cache["box-a"].packages[0].metadata.name, "new");
    }

    #[test]
    fn upsert_preserves_other_jukebox_entries() {
        let mut cache = BTreeMap::new();
        cache.insert("box-b".to_string(), JukeCacheItem {
            pull_secret: None,
            packages: vec![make_pkg("monitoring", "prom")],
        });
        let jb = make_jukebox("box-a", vec![make_pkg("db", "pg")], None);
        upsert_cache_entry(&mut cache, &jb);
        assert!(cache.contains_key("box-a"));
        assert!(cache.contains_key("box-b"));
    }

    #[test]
    fn upsert_no_op_when_no_status() {
        let mut cache = BTreeMap::new();
        let mut jb = make_jukebox("box-a", vec![], None);
        jb.status = None;
        upsert_cache_entry(&mut cache, &jb);
        assert!(!cache.contains_key("box-a"));
    }

    #[tokio::test]
    async fn a_failing_seed_listing_is_retried() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let result: Result<i32, String> = retry_with_backoff(5, Duration::ZERO, |n| {
            let counter = Arc::clone(&counter);
            async move {
                let attempt = counter.fetch_add(1, Ordering::SeqCst) + 1;
                assert_eq!(attempt, n, "attempts are passed 1-based");
                if n < 3 {
                    Err("storage is (re)initializing".to_string())
                } else {
                    Ok(42)
                }
            }
        })
        .await;
        assert_eq!(result, Ok(42));
        assert_eq!(calls.load(Ordering::SeqCst), 3, "exactly three calls");
    }

    #[tokio::test]
    async fn the_seed_gives_up_after_the_last_attempt() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&calls);
        let result: Result<i32, u32> = retry_with_backoff(3, Duration::ZERO, move |n| {
            let counter = Arc::clone(&counter);
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                Err(n)
            }
        })
        .await;
        assert_eq!(result, Err(3), "the last attempt's error is returned");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "exactly three calls");
    }
}
