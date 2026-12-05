use crate::{
    instanceservice::ServiceInstance, instancesystem::SystemInstance, instancetenant::TenantInstance,
    jukebox::JukeBox,
};
use kube::{client::Client, runtime::events::Reporter};
use tokio::sync::RwLock;

#[derive(Debug)]
pub enum VynilContext {
    JukeBox(JukeBox),
    ServiceInstance(ServiceInstance),
    TenantInstance(TenantInstance),
    SystemInstance(SystemInstance),
    None,
}

static CONTEXT: std::sync::LazyLock<RwLock<VynilContext>> =
    std::sync::LazyLock::new(|| RwLock::new(VynilContext::None));
pub fn set_tenant(i: TenantInstance) {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            *CONTEXT.write().await = VynilContext::TenantInstance(i);
        });
    });
}
pub fn set_service(i: ServiceInstance) {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            *CONTEXT.write().await = VynilContext::ServiceInstance(i);
        });
    });
}
pub fn set_system(i: SystemInstance) {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            *CONTEXT.write().await = VynilContext::SystemInstance(i);
        });
    });
}
pub fn set_box(jb: JukeBox) {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            *CONTEXT.write().await = VynilContext::JukeBox(jb);
        });
    });
}
#[must_use]
pub fn get_owner_ns() -> Option<String> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            match &*CONTEXT.read().await {
                VynilContext::TenantInstance(i) => Some(i.metadata.namespace.clone().unwrap_or_default()),
                VynilContext::SystemInstance(i) => Some(i.metadata.namespace.clone().unwrap_or_default()),
                VynilContext::ServiceInstance(i) => Some(i.metadata.namespace.clone().unwrap_or_default()),
                VynilContext::JukeBox(_j) => None,
                VynilContext::None => None,
            }
        })
    })
}
#[must_use]
pub fn get_owner() -> Option<serde_json::Value> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            match &*CONTEXT.read().await {
                VynilContext::TenantInstance(i) => Some(serde_json::json!({
                    "apiVersion": "vynil.solidite.fr/v1".to_string(),
                    "kind": "TenantInstance".to_string(),
                    "name": i.metadata.name.clone().unwrap_or_default(),
                    "uid": i.metadata.uid.clone().unwrap_or_default(),
                    "blockOwnerDeletion": true,
                    "controller": true,
                })),
                VynilContext::ServiceInstance(i) => Some(serde_json::json!({
                    "apiVersion": "vynil.solidite.fr/v1".to_string(),
                    "kind": "ServiceInstance".to_string(),
                    "name": i.metadata.name.clone().unwrap_or_default(),
                    "uid": i.metadata.uid.clone().unwrap_or_default(),
                    "blockOwnerDeletion": true,
                    "controller": true,
                })),
                VynilContext::SystemInstance(i) => Some(serde_json::json!({
                    "apiVersion": "vynil.solidite.fr/v1".to_string(),
                    "kind": "SystemInstance".to_string(),
                    "name": i.metadata.name.clone().unwrap_or_default(),
                    "uid": i.metadata.uid.clone().unwrap_or_default(),
                    "blockOwnerDeletion": true,
                    "controller": true,
                })),
                VynilContext::JukeBox(j) => Some(serde_json::json!({
                    "apiVersion": "vynil.solidite.fr/v1".to_string(),
                    "kind": "JukeBox".to_string(),
                    "name": j.metadata.name.clone().unwrap_or_default(),
                    "uid": j.metadata.uid.clone().unwrap_or_default(),
                    "blockOwnerDeletion": true,
                    "controller": true,
                })),
                VynilContext::None => None,
            }
        })
    })
}
/// Common labels of a given context.
///
/// The single source of the labels posed on applied objects. Pure: no lock, no tokio
/// runtime, no cluster read. The tenant name is read for [`VynilContext::TenantInstance`]
/// only and ignored by the other variants.
#[must_use]
pub fn labels_for(ctx: &VynilContext, tenant: &str) -> Option<serde_json::Value> {
    match ctx {
        VynilContext::TenantInstance(i) => Some(serde_json::json!({
            "app.kubernetes.io/managed-by": "vynil",
            "app.kubernetes.io/name": i.spec.package,
            "app.kubernetes.io/instance": i.metadata.name.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-namespace": i.metadata.namespace.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-category": i.spec.category,
            "vynil.solidite.fr/owner-type": "tenant",
            "vynil.solidite.fr/tenant": tenant
        })),
        VynilContext::SystemInstance(i) => Some(serde_json::json!({
            "app.kubernetes.io/managed-by": "vynil",
            "app.kubernetes.io/name": i.spec.package,
            "app.kubernetes.io/instance": i.metadata.name.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-namespace": i.metadata.namespace.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-category": i.spec.category,
            "vynil.solidite.fr/owner-type": "system"
        })),
        VynilContext::ServiceInstance(i) => Some(serde_json::json!({
            "app.kubernetes.io/managed-by": "vynil",
            "app.kubernetes.io/name": i.spec.package,
            "app.kubernetes.io/instance": i.metadata.name.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-namespace": i.metadata.namespace.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-category": i.spec.category,
            "vynil.solidite.fr/owner-type": "service"
        })),
        VynilContext::JukeBox(j) => Some(serde_json::json!({
            "app.kubernetes.io/managed-by": "vynil",
            "app.kubernetes.io/instance": j.metadata.name.clone().unwrap_or_default(),
            "vynil.solidite.fr/owner-type": "jukebox"
        })),
        VynilContext::None => None,
    }
}

#[must_use]
pub fn get_labels() -> Option<serde_json::Value> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            let ctx = CONTEXT.read().await;
            let tenant = match &*ctx {
                VynilContext::TenantInstance(i) => i.clone().rhai_get_tenant_name().unwrap_or_default(),
                _ => String::new(),
            };
            let labels = labels_for(&ctx, &tenant);
            // The read guard is held across the tenant resolution above (spec `context.sdd`
            // keeps that blocking cluster read inside the lock); drop it explicitly once
            // the labels are computed.
            drop(ctx);
            labels
        })
    })
}

fn get_prog_name() -> Option<String> {
    std::env::current_exe()
        .ok()?
        .file_name()?
        .to_str()?
        .to_owned()
        .into()
}

#[must_use]
pub fn get_client_name() -> String {
    get_prog_name().map_or_else(
        || "vynil.solidite.fr".to_string(),
        |p| match p.as_str() {
            "agent" => "agent.vynil.solidite.fr".to_string(),
            "operator" => "controller.vynil.solidite.fr".to_string(),
            _ => "vynil.solidite.fr".to_string(),
        },
    )
}
#[must_use]
pub fn get_short_name() -> String {
    let long = get_client_name();
    let lst = long.split('.').collect::<Vec<&str>>();
    match (lst.get(1), lst.first()) {
        (Some(second), Some(first)) if lst.len() > 3 => format!("{second}-{first}"),
        _ => "vynil".to_string(),
    }
}

pub const fn init_k8s() {}

/// Returns the shared Kubernetes client.
///
/// # Panics
///
/// Panics when the Kubernetes client cannot be created from the in-cluster or kubeconfig
/// settings.
#[must_use]
pub fn get_client() -> Client {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async move {
            match Client::try_default().await {
                Ok(client) => client,
                Err(e) => panic!("cannot create the Kubernetes client: {e}"),
            }
        })
    })
}
/// Returns the shared Kubernetes client.
///
/// # Panics
///
/// Panics when the Kubernetes client cannot be created from the in-cluster or kubeconfig
/// settings.
pub async fn get_client_async() -> Client {
    match Client::try_default().await {
        Ok(client) => client,
        Err(e) => panic!("cannot create the Kubernetes client: {e}"),
    }
}
#[must_use]
pub fn get_reporter() -> Reporter {
    Reporter {
        controller: get_short_name(),
        instance: Some(std::env::var("POD_NAME").unwrap_or_else(|_| "unknown".to_string())),
    }
}

/// Injects vynil context accessors into vynil-core (k8s module).
/// Idempotent (`OnceLock::set().ok()`). Call once at startup of every binary
/// that applies k8s objects, BEFORE the first reconcile.
pub fn wire_core_k8s() {
    vynil_core::k8s::set_get_client(Box::new(get_client));
    vynil_core::set_client_name(get_client_name);
    vynil_core::k8s::set_get_labels(Box::new(get_labels));
    vynil_core::k8s::set_get_owner(Box::new(get_owner));
    vynil_core::k8s::set_get_owner_ns(Box::new(get_owner_ns));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        instanceservice::{ServiceInstance, ServiceInstanceSpec},
        instancesystem::{SystemInstance, SystemInstanceSpec},
        instancetenant::{TenantInstance, TenantInstanceSpec},
    };
    use serde_json::json;

    #[test]
    fn wire_core_k8s_populates_all_onelocks() {
        wire_core_k8s();
        assert!(
            vynil_core::k8s::context_is_wired(),
            "injection k8s de core non câblée"
        );
    }

    #[test]
    fn common_labels_are_computed_without_a_cluster() {
        let ctx = VynilContext::SystemInstance(SystemInstance {
            metadata: kube::api::ObjectMeta {
                name: Some("cert".to_string()),
                namespace: Some("infra".to_string()),
                ..Default::default()
            },
            spec: SystemInstanceSpec {
                jukebox: "test".to_string(),
                category: "core".to_string(),
                package: "cert-manager".to_string(),
                options: None,
            },
            status: None,
        });
        let labels = labels_for(&ctx, "ignored").expect("labels d'une variante payload");
        assert_eq!(
            labels,
            json!({
                "app.kubernetes.io/managed-by": "vynil",
                "app.kubernetes.io/name": "cert-manager",
                "app.kubernetes.io/instance": "cert",
                "vynil.solidite.fr/owner-namespace": "infra",
                "vynil.solidite.fr/owner-category": "core",
                "vynil.solidite.fr/owner-type": "system",
            }),
            "le façonnage des labels communs ne dépend d'aucun runtime ni cluster"
        );
        assert_eq!(labels_for(&VynilContext::None, "ignored"), None);
    }

    #[test]
    fn the_tenant_name_only_labels_tenants() {
        let metadata = || kube::api::ObjectMeta {
            name: Some("inst".to_string()),
            namespace: Some("ns".to_string()),
            ..Default::default()
        };
        let tenant = VynilContext::TenantInstance(TenantInstance {
            metadata: metadata(),
            spec: TenantInstanceSpec {
                jukebox: "test".to_string(),
                category: "core".to_string(),
                package: "pkg".to_string(),
                init_from: None,
                options: None,
            },
            status: None,
        });
        let service = VynilContext::ServiceInstance(ServiceInstance {
            metadata: metadata(),
            spec: ServiceInstanceSpec {
                jukebox: "test".to_string(),
                category: "core".to_string(),
                package: "pkg".to_string(),
                init_from: None,
                options: None,
            },
            status: None,
        });
        let tenant_labels = labels_for(&tenant, "acme").expect("labels tenant");
        assert_eq!(
            tenant_labels.get("vynil.solidite.fr/tenant"),
            Some(&json!("acme")),
            "le nom de tenant ne labellise que la variante tenant"
        );
        let service_labels = labels_for(&service, "acme").expect("labels service");
        assert!(
            service_labels.get("vynil.solidite.fr/tenant").is_none(),
            "la variante service ignore le nom de tenant reçu"
        );
        let empty_tenant = labels_for(&tenant, "").expect("labels tenant");
        assert_eq!(
            empty_tenant.get("vynil.solidite.fr/tenant"),
            Some(&json!("")),
            "un tenant vide publie la chaîne vide sur la variante tenant"
        );
    }
}
