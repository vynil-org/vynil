use crate::{Error, Published, Result, RhaiRes, context::get_client_async, rhai_err, ttl_cache::TtlCache};
use chrono::{DateTime, Utc};
use kube::{
    CustomResource, Resource, ResourceExt,
    api::{Api, ListParams},
};
use rhai::Engine;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// `InitFrom` contains the informations for the backup to use to initialize the installation
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct InitFrom {
    /// Name of the secret containing: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `BASE_REPO_URL` and `RESTIC_PASSWORD`. Default to "backup-settings"
    pub secret_name: Option<String>,
    /// Path within the bucket containing the backup to use for recovery. Default to "<namespace-name>/<app-slug>"
    pub sub_path: Option<String>,
    /// Snapshot id for restoration
    pub snapshot: String,
    /// Version du package à utiliser pour la restauration
    pub version: Option<String>,
}

/// Describe a source of vynil packages jukebox
#[derive(CustomResource, Deserialize, Serialize, Clone, Debug, JsonSchema)]
#[kube(
    kind = "ServiceInstance",
    status = "ServiceInstanceStatus",
    shortname = "vsvc",
    group = "vynil.solidite.fr",
    version = "v1",
    namespaced
)]
#[kube(
    doc = "Custom resource representing an Vynil service package installation",
    printcolumn = r#"{"name":"Juke",        "type":"string", "description":"JukeBox",          "jsonPath":".spec.jukebox"}"#,
    printcolumn = r#"{"name":"cat",         "type":"string", "description":"Category",          "jsonPath":".spec.category"}"#,
    printcolumn = r#"{"name":"pkg",         "type":"string", "description":"Package",           "jsonPath":".spec.package"}"#,
    printcolumn = r#"{"name":"tag",         "type":"string", "description":"Version",           "jsonPath":".status.tag"}"#,
    printcolumn = r#"{"name":"last_updated","type":"date",   "description":"Last update date",  "format":"date-time", "jsonPath":".status.conditions[?(@.type == 'Ready')].lastTransitionTime"}"#,
    printcolumn = r#"{"name":"stage",       "type":"string", "description":"Stage",             "jsonPath":".status.conditions[-1:].type"}"#,
    printcolumn = r#"{"name":"errors",      "type":"string", "description":"Errors",            "jsonPath":".status.conditions[?(@.status == 'False')].message"}"#
)]
#[serde(rename_all = "camelCase")]
pub struct ServiceInstanceSpec {
    /// The jukebox source name
    pub jukebox: String,
    /// The category name
    pub category: String,
    /// The package name
    pub package: String,
    /// Init from a previous backup
    pub init_from: Option<InitFrom>,
    /// Parameters
    pub options: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
pub enum ConditionsType {
    #[default]
    Ready,
    Installed,
    Backuped,
    Restored,
    AgentStarted,
    CrdApplied,
    TofuInstalled,
    BeforeApplied,
    VitalApplied,
    ScalableApplied,
    InitFrom,
    ScheduleBackup,
    OtherApplied,
    RhaiApplied,
    PostApplied,
}

#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema, Default)]
pub enum ConditionsStatus {
    #[default]
    True,
    False,
}

/// `ApplicationCondition` contains details about an application condition, which is usually an error or warning
#[derive(Serialize, Deserialize, Eq, PartialEq, Clone, Debug, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationCondition {
    /// `LastTransitionTime` is the time the condition was last observed
    pub last_transition_time: Option<DateTime<Utc>>,
    /// Message contains human-readable message indicating details about condition
    pub message: String,
    /// Type is an application condition type
    #[serde(rename = "type")]
    pub condition_type: ConditionsType,
    /// Status ("True" or "False") describe if the condition is enbled
    pub status: ConditionsStatus,
    /// Generation for that status
    pub generation: i64,
}

impl_condition_common!();
impl_condition_children!();
impl_condition_crds!();

/// The status object of `ServiceInstance`
#[derive(Deserialize, Serialize, Clone, Debug, JsonSchema)]
pub struct ServiceInstanceStatus {
    /// `ServiceInstance` Conditions
    pub conditions: Vec<ApplicationCondition>,
    /// Current tag
    pub tag: Option<String>,
    /// Options digests
    pub digest: Option<String>,
    /// Current terraform status (gzip+base64)
    pub tfstate: Option<String>,
    /// Current rhai status (gzip+base64) (for custom package information)
    pub rhaistate: Option<String>,
    /// List of before children
    pub befores: Option<Vec<crate::Children>>,
    /// List of vital children
    pub vitals: Option<Vec<crate::Children>>,
    /// List of scalable children
    pub scalables: Option<Vec<crate::Children>>,
    /// List of other children
    pub others: Option<Vec<crate::Children>>,
    /// List of post children
    pub posts: Option<Vec<crate::Children>>,
    /// List of crds children
    pub crds: Option<Vec<String>>,
    /// List of the services
    pub services: Option<Vec<Published>>,
    /// Exports published for inter-package consumption (#361); ignored by `have_child`
    pub exports: Option<crate::exports::PublishedExports>,
}

impl ServiceInstance {
    #[must_use]
    pub fn have_child(&self) -> bool {
        if let Some(status) = self.status.clone() {
            if status.rhaistate.is_some() {
                return true;
            }
            if status.tfstate.is_some() {
                return true;
            }
            if let Some(child) = status.befores.clone()
                && !child.is_empty()
            {
                return true;
            }
            if let Some(child) = status.vitals.clone()
                && !child.is_empty()
            {
                return true;
            }
            if let Some(child) = status.others.clone()
                && !child.is_empty()
            {
                return true;
            }
            if let Some(child) = status.scalables.clone()
                && !child.is_empty()
            {
                return true;
            }
            if let Some(child) = status.posts.clone()
                && !child.is_empty()
            {
                return true;
            }
            if let Some(child) = status.crds
                && !child.is_empty()
            {
                return true;
            }
        }
        false
    }

    ///
    /// # Errors
    ///
    /// Returns `Error::KubeError` when the Kubernetes API call fails.
    pub async fn get_all_services_names() -> Result<Vec<String>> {
        static CACHE: std::sync::LazyLock<TtlCache<Vec<String>>> =
            std::sync::LazyLock::new(|| TtlCache::new(std::time::Duration::from_secs(30)));
        CACHE
            .get_or_refresh(|| async {
                let client = get_client_async().await;
                let lp = ListParams::default();
                let all_instances = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    Api::<Self>::all(client).list(&lp),
                )
                .await
                .map_err(|_| {
                    Error::Other("E_LIST_SERVICES_TIMEOUT: get_all_services_names exceeded 30s".into())
                })?
                .map_err(Error::from)?;

                let mut list: Vec<String> = all_instances
                    .iter()
                    .flat_map(|i| i.get_services().iter().map(|s| s.key.clone()).collect::<Vec<_>>())
                    .collect();
                list.sort();
                Ok(list)
            })
            .await
    }

    ///
    /// # Errors
    ///
    /// Returns a Rhai error when the underlying operation fails.
    pub fn rhai_list_services_names() -> RhaiRes<Vec<String>> {
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async move { Self::get_all_services_names().await })
        })
        .map_err(rhai_err)
    }
}

impl_instance_common!(ServiceInstance, "ServiceInstance");
impl_instance_crds!(ServiceInstance);
impl_instance_befores!(ServiceInstance);

pub fn service_rhai_register(engine: &mut Engine) {
    engine
        .register_type_with_name::<ServiceInstance>("ServiceInstance")
        .register_fn("get_service_instance", ServiceInstance::rhai_get)
        .register_fn("list_service_instance", ServiceInstance::rhai_list)
        .register_fn("list_services_names", ServiceInstance::rhai_list_services_names)
        .register_fn("options_digest", ServiceInstance::get_options_digest)
        .register_fn("get_tfstate", ServiceInstance::rhai_get_tfstate)
        .register_fn("get_rhaistate", ServiceInstance::rhai_get_rhaistate)
        .register_fn("set_services", ServiceInstance::rhai_set_services)
        .register_fn("set_exports", ServiceInstance::rhai_set_exports)
        .register_fn("clear_exports", ServiceInstance::rhai_clear_exports)
        .register_fn("get_services", ServiceInstance::rhai_get_services)
        .register_fn("set_agent_started", ServiceInstance::rhai_set_agent_started)
        .register_fn("set_missing_box", ServiceInstance::rhai_set_missing_box)
        .register_fn("set_missing_package", ServiceInstance::rhai_set_missing_package)
        .register_fn(
            "set_missing_requirement",
            ServiceInstance::rhai_set_missing_requirement,
        )
        .register_fn(
            "set_missing_init_version",
            ServiceInstance::rhai_set_missing_init_version,
        )
        .register_fn("set_status_ready", ServiceInstance::rhai_set_status_ready)
        .register_fn("set_status_crds", ServiceInstance::rhai_set_status_crds)
        .register_fn(
            "set_status_crd_failed",
            ServiceInstance::rhai_set_status_crd_failed,
        )
        .register_fn("set_status_befores", ServiceInstance::rhai_set_status_befores)
        .register_fn(
            "set_status_before_failed",
            ServiceInstance::rhai_set_status_before_failed,
        )
        .register_fn("set_status_vitals", ServiceInstance::rhai_set_status_vitals)
        .register_fn(
            "set_status_vital_failed",
            ServiceInstance::rhai_set_status_vital_failed,
        )
        .register_fn("set_status_scalables", ServiceInstance::rhai_set_status_scalables)
        .register_fn(
            "set_status_scalable_failed",
            ServiceInstance::rhai_set_status_scalable_failed,
        )
        .register_fn("set_status_others", ServiceInstance::rhai_set_status_others)
        .register_fn(
            "set_status_other_failed",
            ServiceInstance::rhai_set_status_other_failed,
        )
        .register_fn("set_status_posts", ServiceInstance::rhai_set_status_posts)
        .register_fn(
            "set_status_post_failed",
            ServiceInstance::rhai_set_status_post_failed,
        )
        .register_fn("set_tfstate", ServiceInstance::rhai_set_tfstate)
        .register_fn(
            "set_status_tofu_failed",
            ServiceInstance::rhai_set_status_tofu_failed,
        )
        .register_fn("set_rhaistate", ServiceInstance::rhai_set_rhaistate)
        .register_fn(
            "set_status_rhai_failed",
            ServiceInstance::rhai_set_status_rhai_failed,
        )
        .register_fn(
            "set_status_schedule_backup_failed",
            ServiceInstance::rhai_set_status_schedule_backup_failed,
        )
        .register_fn(
            "set_status_backup_failed",
            ServiceInstance::rhai_set_status_backup_failed,
        )
        .register_fn(
            "set_status_backup_pending",
            ServiceInstance::rhai_set_status_backup_pending,
        )
        .register_fn(
            "set_status_backup_done",
            ServiceInstance::rhai_set_status_backup_done,
        )
        .register_fn(
            "set_status_init_failed",
            ServiceInstance::rhai_set_status_init_failed,
        )
        .register_get("metadata", ServiceInstance::get_metadata)
        .register_get("spec", ServiceInstance::get_spec)
        .register_get("status", ServiceInstance::get_status);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_service_instance(status: Option<ServiceInstanceStatus>) -> ServiceInstance {
        ServiceInstance {
            metadata: kube::api::ObjectMeta {
                name: Some("test".to_string()),
                namespace: Some("default".to_string()),
                generation: Some(1),
                ..Default::default()
            },
            spec: ServiceInstanceSpec {
                jukebox: "jb".to_string(),
                category: "cat".to_string(),
                package: "pkg".to_string(),
                init_from: None,
                options: None,
            },
            status,
        }
    }

    fn make_status(conditions: Vec<ApplicationCondition>) -> ServiceInstanceStatus {
        ServiceInstanceStatus {
            conditions,
            tag: None,
            digest: None,
            tfstate: None,
            rhaistate: None,
            befores: None,
            vitals: None,
            scalables: None,
            others: None,
            posts: None,
            crds: None,
            services: None,
            exports: None,
        }
    }

    #[test]
    fn a_stale_missing_box_condition_is_dropped() {
        let instance = make_service_instance(Some(make_status(vec![
            ApplicationCondition::installed_ok(1),
            ApplicationCondition::missing_box("my-box", 1),
        ])));
        let Some(conds) = instance.conditions_without_stale_lookup() else {
            panic!("should detect a stale missing box condition");
        };
        assert_eq!(conds.len(), 1, "only the Installed condition should survive");
        assert_eq!(conds[0].condition_type, ConditionsType::Installed);
    }

    #[test]
    fn a_stale_missing_package_condition_is_dropped() {
        let instance = make_service_instance(Some(make_status(vec![ApplicationCondition::missing_package(
            "apps", "gitea", 1,
        )])));
        let Some(conds) = instance.conditions_without_stale_lookup() else {
            panic!("should detect a stale missing package condition");
        };
        assert!(
            conds.is_empty(),
            "the stale condition should be the only one dropped"
        );
    }

    #[test]
    fn other_conditions_are_left_alone() {
        let agent_started =
            make_service_instance(Some(make_status(vec![ApplicationCondition::agent_started(1)])));
        assert_eq!(agent_started.conditions_without_stale_lookup(), None);

        let requirement = make_service_instance(Some(make_status(vec![
            ApplicationCondition::missing_requirement("some requirement is missing", 1),
        ])));
        assert_eq!(requirement.conditions_without_stale_lookup(), None);

        let no_status = make_service_instance(None);
        assert_eq!(no_status.conditions_without_stale_lookup(), None);
    }

    // ── Scenario (instanceservice.sdd): published exports do not count as children ──

    #[test]
    fn published_exports_do_not_count_as_children() {
        let mut status = make_status(vec![]);
        status.exports = Some(crate::exports::PublishedExports {
            key: "auth".to_string(),
            hash: "h".to_string(),
            content: "c".to_string(),
        });
        let instance = make_service_instance(Some(status));
        assert!(
            !instance.have_child(),
            "des exports publiés ne bloquent pas la désinstallation"
        );
    }

    // ── Scenario (instance_macros.sdd): clearing exports sends an explicit null ──
    //
    // `clear_exports` et `set_exports` prennent leur client via
    // `context::get_client_async`, qui exige un cluster. Leurs corps sont extraits
    // dans les fonctions privées `clear_exports_with_client` et
    // `set_exports_with_client` recevant le client ; ce test les pilote contre un
    // serveur wiremock et épingle le corps exact du patch, en JSON comme en YAML :
    // il échoue si le corps envoyé change.

    #[tokio::test]
    async fn clearing_exports_sends_an_explicit_null() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "apiVersion": "vynil.solidite.fr/v1",
                "kind": "ServiceInstance",
                "metadata": { "name": "web", "namespace": "default" },
                "spec": { "jukebox": "jb", "category": "cat", "package": "pkg" },
            })))
            .mount(&server)
            .await;

        // kube construit sa connectivité TLS dès la création du client ; sans
        // CryptoProvider installé, rustls panique (motif de operator/src/instance_common.rs).
        rustls::crypto::ring::default_provider().install_default().ok();
        let client =
            kube::Client::try_from(kube::Config::new(server.uri().as_str().parse().unwrap())).unwrap();

        let mut status = make_status(vec![]);
        status.exports = Some(crate::exports::PublishedExports {
            key: "auth".to_string(),
            hash: "h".to_string(),
            content: "c".to_string(),
        });
        let mut instance = make_service_instance(Some(status));

        instance.clear_exports_with_client(client.clone()).await.unwrap();
        instance
            .set_exports_with_client(client, crate::exports::PublishedExports {
                key: "auth".to_string(),
                hash: "h".to_string(),
                content: "c".to_string(),
            })
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "un patch par appel");

        // Le null explicite de clear_exports survit à la sérialisation du patch.
        let clear_body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        // Indexer rendrait aussi Null pour une clé absente : on exige la clé ET son null.
        assert_eq!(
            clear_body["status"].as_object().and_then(|s| s.get("exports")),
            Some(&serde_json::Value::Null),
            "le corps du patch de clear_exports doit porter un null explicite : {}",
            String::from_utf8_lossy(&requests[0].body)
        );

        // set_exports porte la carte publiée, sans autre champ de status.
        let set_body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            set_body["status"]["exports"],
            serde_json::json!({ "key": "auth", "hash": "h", "content": "c" }),
            "le corps du patch de set_exports doit porter la carte publiée : {}",
            String::from_utf8_lossy(&requests[1].body)
        );
    }

    #[tokio::test]
    async fn set_status_backup_progress_patches_backuped_without_touching_ready() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "apiVersion": "vynil.solidite.fr/v1",
                "kind": "ServiceInstance",
                "metadata": { "name": "web", "namespace": "default" },
                "spec": { "jukebox": "jb", "category": "cat", "package": "pkg" },
            })))
            .mount(&server)
            .await;
        rustls::crypto::ring::default_provider().install_default().ok();

        for (done, status) in [(false, "False"), (true, "True")] {
            let client =
                kube::Client::try_from(kube::Config::new(server.uri().as_str().parse().unwrap())).unwrap();
            let mut instance = make_service_instance(Some(make_status(vec![])));
            instance
                .set_status_backup_progress_with_client(client, "backup job x".to_string(), done)
                .await
                .unwrap();
            let requests = server.received_requests().await.unwrap();
            let patch = requests
                .iter()
                .rev()
                .find(|request| request.method.as_str() == "PATCH")
                .expect("un patch de status");
            let body: serde_json::Value = serde_json::from_slice(&patch.body).unwrap();
            let conditions = body["status"]["conditions"].as_array().expect("conditions");
            assert_eq!(conditions.len(), 1, "Ready n'est pas touché : {conditions:?}");
            assert_eq!(conditions[0]["type"], "Backuped");
            assert_eq!(conditions[0]["status"], status);
        }
    }

    // ── Scenario (#206, pre_delete_backup.sdd): set_status_backup_failed ──
    //
    // Condition `Backuped` à `False` (déjà dans le CRD, inutilisée) + événement
    // Warning. Le corps est épinglé contre wiremock comme pour `clear_exports` :
    // il échoue si le patch envoyé change.

    #[tokio::test]
    async fn set_status_backup_failed_patches_backuped_false_and_warns() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "apiVersion": "vynil.solidite.fr/v1",
                "kind": "ServiceInstance",
                "metadata": { "name": "web", "namespace": "default" },
                "spec": { "jukebox": "jb", "category": "cat", "package": "pkg" },
            })))
            .mount(&server)
            .await;

        // kube construit sa connectivité TLS dès la création du client ; sans
        // CryptoProvider installé, rustls panique (motif de operator/src/instance_common.rs).
        rustls::crypto::ring::default_provider().install_default().ok();
        let client =
            kube::Client::try_from(kube::Config::new(server.uri().as_str().parse().unwrap())).unwrap();

        let mut instance = make_service_instance(Some(make_status(vec![])));
        instance
            .set_status_backup_failed_with_client(client, "pre-delete backup job failed".to_string())
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let patch = requests
            .iter()
            .find(|request| request.method.as_str() == "PATCH")
            .expect("un patch de status");
        let body: serde_json::Value = serde_json::from_slice(&patch.body).unwrap();
        let conditions = body["status"]["conditions"]
            .as_array()
            .expect("des conditions patchées");
        let backuped = conditions
            .iter()
            .find(|condition| condition["type"] == "Backuped")
            .expect("la condition Backuped");
        assert_eq!(backuped["status"], "False");
        assert_eq!(backuped["message"], "pre-delete backup job failed");
        assert_eq!(backuped["generation"], 1);
        assert!(
            conditions
                .iter()
                .any(|condition| condition["type"] == "Ready" && condition["status"] == "False"),
            "Ready passe à False en l'absence de condition Ready : {conditions:?}"
        );

        // L'événement Warning accompagne le statut (motif tronqué à 1023).
        let event = requests
            .iter()
            .find(|request| request.method.as_str() == "POST")
            .expect("un événement Warning");
        let event_body = String::from_utf8_lossy(&event.body);
        assert!(
            event_body.contains("BackupFailed"),
            "l'événement porte le raison BackupFailed : {event_body}"
        );
    }
}
