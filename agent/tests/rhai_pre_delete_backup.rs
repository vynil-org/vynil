//! Tests de `agent/scripts/lib/pre_delete_backup.rhai` (`pre_delete_backup.sdd`),
//! un test par Scenario (#206).
//!
//! Deux harnais :
//! - le mock officiel (`Script::new_mock` + `k8s_mocks` semés), pour les scenarios
//!   qui n'observent que l'état existant (gates, Job déjà terminé, annotation) ;
//! - un faux module `k8s` natif (structs Rust enregistrés comme types rhai, le
//!   module statique remplace celui du mock), pour les scenarios que le mock
//!   officiel ne peut pas exprimer : erreur de forme `NotFound`, Job créé par le
//!   script observé comme terminé, ou Job actif qui se termine pendant l'attente.
//!
//! Le statut `set_status_backup_failed` est un no-op dans `K8sInstanceMock` (comme
//! ses cousins) : les tests rhai vérifient la levée et son motif ; le corps du patch
//! est épinglé côté common par les tests wiremock de `instance_macros`.

use common::{
    k8smock::K8sInstanceMock,
    rhaihandler::{Map, Module, Script},
};
use rhai::{Dynamic, FnPtr, NativeCallContext};
use std::sync::{Arc, Mutex};

const NS: &str = "ns";
const INST: &str = "shop";
const UID: &str = "uid-shop";
const APPSLUG: &str = "shop";
const JOB_NAME: &str = "shop-pre-delete-backup";
const CRON_NAME: &str = "shop-backups";
const SKIP: &str = "vynil.solidite.fr/skip-backup-on-delete";
const COMPONENT: &str = "app.kubernetes.io/component";

// ── Fixtures JSON partagées ──────────────────────────────────────────────────

fn json(value: &serde_json::Value) -> Dynamic {
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}

fn to_json(dynamic: &Dynamic) -> serde_json::Value {
    rhai::serde::from_dynamic(dynamic).unwrap()
}

fn owner_ref(kind: &str, uid: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": kind,
        "name": INST,
        "uid": uid,
    })
}

/// Instance mockée : vitals posés (`true`) ou pas (`false`), annotation optionnelle.
fn instance_json(kind: &str, vitals: bool, annotation: Option<&str>) -> Dynamic {
    let mut metadata = serde_json::json!({ "name": INST, "namespace": NS, "uid": UID });
    if let Some(value) = annotation {
        metadata["annotations"] = serde_json::json!({ SKIP: value });
    }
    let status = if vitals {
        serde_json::json!({ "vitals": [{ "kind": "MariaDB", "name": "shop-db" }] })
    } else {
        serde_json::json!({})
    };
    json(&serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": kind,
        "metadata": metadata,
        "spec": {},
        "status": status,
    }))
}

fn secret_json() -> Dynamic {
    json(&serde_json::json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": { "name": "backup-settings", "namespace": NS },
        "data": { "restic-password": "c3VwZXItc2VjcmV0" },
    }))
}

fn cronjob_json(appslug: &str) -> Dynamic {
    json(&serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "CronJob",
        "metadata": { "name": format!("{appslug}-backups"), "namespace": NS },
        "spec": {
            "schedule": "0 2 * * *",
            "jobTemplate": {
                "spec": {
                    "template": {
                        "spec": {
                            "containers": [{ "name": "backup", "image": "restic/restic:0.16.4" }],
                            "restartPolicy": "Never",
                        }
                    }
                }
            },
        },
    }))
}

fn job_json(name: &str, owner_uid: &str, kind: &str, status: &serde_json::Value, component: &str) -> Dynamic {
    json(&serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": NS,
            "uid": format!("uid-{name}"),
            "labels": { COMPONENT: component },
            "ownerReferences": [owner_ref(kind, owner_uid)],
        },
        "spec": { "template": { "spec": { "containers": [] } } },
        "status": status,
    }))
}

/// Job d'un `CronJob` tel que Kubernetes le crée : propriétaire `CronJob`, labels de l'instance.
fn scheduled_job_json(name: &str, inst: &str, status: &serde_json::Value) -> Dynamic {
    json(&serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": NS,
            "labels": {
                COMPONENT: "backup",
                "app.kubernetes.io/instance": inst,
                "app.kubernetes.io/name": "shop-pkg",
            },
            "ownerReferences": [{
                "apiVersion": "batch/v1", "kind": "CronJob", "name": "shop-backups", "uid": "uid-cron"
            }],
        },
        "spec": { "template": { "spec": { "containers": [] } } },
        "status": status,
    }))
}

fn active() -> serde_json::Value {
    serde_json::json!({ "active": 1 })
}

fn complete() -> serde_json::Value {
    serde_json::json!({ "conditions": [{ "type": "Complete", "status": "True" }] })
}

fn failed() -> serde_json::Value {
    serde_json::json!({
        "conditions": [{ "type": "Failed", "status": "True", "reason": "BackoffLimitExceeded" }]
    })
}

fn kind_of(dynamic: &Dynamic) -> Option<String> {
    dynamic
        .as_map_ref()
        .ok()?
        .get("kind")
        .cloned()
        .and_then(|kind| kind.into_string().ok())
}

fn meta_str(dynamic: &Dynamic, key: &str) -> Option<String> {
    dynamic
        .as_map_ref()
        .ok()?
        .get("metadata")
        .and_then(|meta| meta.as_map_ref().ok())?
        .get(key)
        .cloned()
        .and_then(|value| value.into_string().ok())
}

// ── Harnais 1 : mock officiel ────────────────────────────────────────────────

fn official_script(k8s_mocks: Vec<Dynamic>) -> (Script, Arc<Mutex<Vec<Dynamic>>>) {
    let base = env!("CARGO_MANIFEST_DIR");
    let created = Arc::new(Mutex::new(vec![]));
    let script = Script::new_mock(
        vec![format!("{base}/scripts/lib")],
        vec![],
        k8s_mocks,
        created.clone(),
    );
    (script, created)
}

fn run_src(lane: &str, use_backup: bool, appslug: &str) -> String {
    let getter = if lane == "tenant" {
        "get_tenant_instance"
    } else {
        "get_service_instance"
    };
    format!(
        r#"
        import "pre_delete_backup" as pdb;
        let instance = {getter}("{NS}", "{INST}");
        pdb::run(instance, #{{
            namespace: #{{ use_backup: {use_backup} }},
            instance: #{{ appslug: "{appslug}", "package": #{{ name: "shop-pkg" }} }}
        }});
        "#
    )
}

/// Remplace le module `host` par un captureur de `log_warn` (les autres fonctions
/// `host` ne sont pas appelées par les chemins testés ici).
fn capturing_host(rhai: &mut Script) -> Arc<Mutex<Vec<String>>> {
    let warns = Arc::new(Mutex::new(vec![]));
    let mut module = Module::new();
    let captured = warns.clone();
    module.set_native_fn("log_warn", move |msg: String| {
        captured.lock().unwrap().push(msg);
        Ok(Dynamic::UNIT)
    });
    rhai.engine.register_static_module("host", module.into());
    warns
}

/// Le mock enregistre `K8sInstanceMock` en dernier sous « `TenantInstance` » : on
/// re-fixe le nom d'affichage « `ServiceInstance` » pour que la détection de kind du
/// script (`type_of`) retombe sur le kind des instances semées.
fn pin_service_instance_type(rhai: &mut Script) {
    rhai.engine
        .register_type_with_name::<K8sInstanceMock>("ServiceInstance");
}

// ── Harnais 2 : faux module `k8s` natif ──────────────────────────────────────

#[derive(Default)]
struct FakeState {
    /// Base vivante : Secrets, `CronJobs` et Jobs (créés, supprimés, complétés).
    objects: Vec<Dynamic>,
    /// Si posé, la lecture du Secret `backup-settings` lève cette erreur.
    secret_error: Option<String>,
    /// Si posé, la lecture du Namespace lève cette erreur.
    namespace_error: Option<String>,
    /// Si posé, la création d'un objet lève cette erreur (namespace en suppression).
    create_error: Option<String>,
    /// Noms des objets supprimés, dans l'ordre.
    deletions: Vec<String>,
    /// Si vrai, un `wait_for` termine le Job dans la base avant d'évaluer le
    /// prédicat : le Job « se termine pendant l'attente ».
    complete_on_wait: bool,
    /// Journal des effets observés (`wait:<nom>`, `create:<nom>`, `delete:<nom>`),
    /// pour épigner les ordres (attente avant création).
    timeline: Vec<String>,
    delete_error: Option<String>,
}

fn plural(kind: &str) -> String {
    format!("{}s", kind.to_lowercase())
}

fn find_object(state: &FakeState, kind: &str, ns: &str, name: &str) -> Option<Dynamic> {
    state
        .objects
        .iter()
        .find(|object| {
            kind_of(object).as_deref() == Some(kind)
                && meta_str(object, "name").as_deref() == Some(name)
                && meta_str(object, "namespace").as_deref() == Some(ns)
        })
        .cloned()
}

fn objects_of(state: &FakeState, kind: &str) -> Vec<Dynamic> {
    state
        .objects
        .iter()
        .filter(|object| kind_of(object).as_deref() == Some(kind))
        .cloned()
        .collect()
}

fn not_found(kind: &str, name: &str) -> rhai::EvalAltResult {
    format!("{} \"{}\" not found: NotFound", plural(kind), name).into()
}

fn has_failed_condition(dynamic: &Dynamic) -> bool {
    let Ok(map) = dynamic.as_map_ref() else {
        return false;
    };
    let Some(status) = map.get("status") else {
        return false;
    };
    let Ok(status) = status.as_map_ref() else {
        return false;
    };
    let Some(conditions) = status.get("conditions") else {
        return false;
    };
    let Ok(conditions) = conditions.as_array_ref() else {
        return false;
    };
    conditions.iter().any(|condition| {
        let Ok(condition) = condition.as_map_ref() else {
            return false;
        };
        condition
            .get("type")
            .cloned()
            .and_then(|kind| kind.into_string().ok())
            .as_deref()
            == Some("Failed")
    })
}

/// Pose `status.conditions = [Complete=True]` en place (le Job se termine).
fn mark_complete(dynamic: &mut Dynamic) {
    if let Ok(mut map) = dynamic.as_map_mut() {
        let mut condition = Map::new();
        condition.insert("type".into(), Dynamic::from("Complete"));
        condition.insert("status".into(), Dynamic::from("True"));
        let mut status = Map::new();
        status.insert(
            "conditions".into(),
            Dynamic::from_array(vec![Dynamic::from_map(condition)]),
        );
        map.insert("status".into(), Dynamic::from_map(status));
    }
}

#[derive(Clone)]
struct FakeApi {
    kind: String,
    ns: String,
    state: Arc<Mutex<FakeState>>,
}

impl FakeApi {
    fn get(&mut self, name: &str) -> common::RhaiRes<Dynamic> {
        {
            let state = self.state.lock().unwrap();
            if self.kind == "Secret"
                && let Some(error) = state.secret_error.clone()
            {
                return Err(error.into());
            }
        }
        if self.kind == "Namespace" {
            let error = self.state.lock().unwrap().namespace_error.clone();
            if let Some(error) = error {
                return Err(error.into());
            }
        }
        let state = self.state.lock().unwrap();
        find_object(&state, &self.kind, &self.ns, name).ok_or_else(|| Box::new(not_found(&self.kind, name)))
    }

    fn get_obj(&mut self, name: String) -> common::RhaiRes<FakeObj> {
        let state = self.state.lock().unwrap();
        let object = find_object(&state, &self.kind, &self.ns, &name)
            .ok_or_else(|| Box::new(not_found(&self.kind, &name)))?;
        drop(state);
        Ok(FakeObj {
            obj: object,
            kind: self.kind.clone(),
            ns: self.ns.clone(),
            name,
            state: self.state.clone(),
        })
    }

    /// Le faux ignore le sélecteur de labels (comme le mock officiel) : le script
    /// filtre côté client.
    // L'API réelle peut échouer ; le faux ne modélise pas cette panne, d'où le Result
    // toujours Ok.
    #[allow(clippy::unnecessary_wraps)]
    fn list(&mut self, _labels: String) -> common::RhaiRes<Dynamic> {
        let items: Vec<Dynamic> = {
            let state = self.state.lock().unwrap();
            state
                .objects
                .iter()
                .filter(|object| kind_of(object).as_deref() == Some(self.kind.as_str()))
                .cloned()
                .collect()
        };
        let mut list = Map::new();
        list.insert("items".into(), Dynamic::from_array(items));
        Ok(Dynamic::from_map(list))
    }

    /// Comme la vraie API : `replace` est sur la ressource et prend l'objet entier.
    /// Il n'y a ni `patch` partiel sur l'objet, ni suppression de champ implicite.
    #[allow(clippy::unnecessary_wraps, clippy::needless_pass_by_value)]
    fn replace(&mut self, name: String, body: Dynamic) -> common::RhaiRes<Dynamic> {
        let mut state = self.state.lock().unwrap();
        state.timeline.push(format!("replace:{name}:{}", to_json(&body)));
        drop(state);
        Ok(body)
    }

    fn create(&mut self, body: Dynamic) -> common::RhaiRes<Dynamic> {
        {
            let mut state = self.state.lock().unwrap();
            if let Some(error) = state.create_error.clone() {
                return Err(error.into());
            }
            state
                .timeline
                .push(format!("create:{}", meta_str(&body, "name").unwrap_or_default()));
            let target = meta_str(&body, "name");
            if let Some(name) = target
                && let Some(existing) = state.objects.iter_mut().find(|object| {
                    kind_of(object).as_deref() == Some(self.kind.as_str())
                        && meta_str(object, "name").as_deref() == Some(name.as_str())
                        && meta_str(object, "namespace").as_deref() == Some(self.ns.as_str())
                })
            {
                *existing = body.clone();
            } else {
                state.objects.push(body.clone());
            }
        }
        Ok(body)
    }
}

#[derive(Clone)]
struct FakeObj {
    obj: Dynamic,
    kind: String,
    ns: String,
    name: String,
    state: Arc<Mutex<FakeState>>,
}

impl FakeObj {
    fn get_metadata(&mut self) -> common::RhaiRes<Dynamic> {
        let map = self
            .obj
            .as_map_ref()
            .map_err(|error| -> Box<rhai::EvalAltResult> { error.to_string().into() })?;
        Ok(map.get("metadata").cloned().unwrap_or(Dynamic::UNIT))
    }

    // L'API réelle peut échouer ; le faux ne modélise pas cette panne, d'où le Result
    // toujours Ok.
    #[allow(clippy::unnecessary_wraps)]
    fn delete(&mut self) -> common::RhaiRes<()> {
        let mut state = self.state.lock().unwrap();
        if let Some(error) = state.delete_error.clone() {
            return Err(error.into());
        }
        state.deletions.push(self.name.clone());
        state.timeline.push(format!("delete:{}", self.name));
        state.objects.retain(|object| {
            !(kind_of(object).as_deref() == Some(self.kind.as_str())
                && meta_str(object, "name").as_deref() == Some(self.name.as_str()))
        });
        drop(state);
        Ok(())
    }

    #[allow(clippy::unnecessary_wraps)]
    fn wait_deleted(&mut self, _timeout: i64) -> common::RhaiRes<()> {
        self.state
            .lock()
            .unwrap()
            .timeline
            .push(format!("wait_deleted:{}", self.name));
        Ok(())
    }

    #[allow(clippy::needless_pass_by_value)] // signature imposée par l'API Rhai (FnPtr)
    fn wait_for(
        ctx: NativeCallContext,
        obj: &mut Self,
        predicate: FnPtr,
        _timeout: i64,
    ) -> common::RhaiRes<()> {
        {
            let mut state = obj.state.lock().unwrap();
            state.timeline.push(format!("wait:{}", obj.name));
            if state.complete_on_wait
                && let Some(object) = state.objects.iter_mut().find(|object| {
                    kind_of(object).as_deref() == Some(obj.kind.as_str())
                        && meta_str(object, "name").as_deref() == Some(obj.name.as_str())
                })
                && !has_failed_condition(object)
            {
                mark_complete(object);
            }
        }
        // Le prédicat est évalué sur l'état frais de la base : un Job terminé
        // pendant l'attente le voit déjà terminé.
        let fresh = {
            let state = obj.state.lock().unwrap();
            find_object(&state, &obj.kind, &obj.ns, &obj.name).unwrap_or_else(|| obj.obj.clone())
        };
        let matched = predicate.call_within_context::<Dynamic>(&ctx, (fresh,))?;
        if matched.as_bool().unwrap_or(false) {
            Ok(())
        } else {
            Err("wait_for: predicate returned false for the mocked job".into())
        }
    }
}

/// Poignées partagées par les tests : le script, l'état du faux `k8s`, les
/// objets créés (journal du mock officiel).
type FakeHandles = (Script, Arc<Mutex<FakeState>>, Arc<Mutex<Vec<Dynamic>>>);

fn fake_script(instance: Dynamic, state: FakeState) -> FakeHandles {
    let base = env!("CARGO_MANIFEST_DIR");
    let created = Arc::new(Mutex::new(vec![]));
    let fake_state = Arc::new(Mutex::new(state));
    let mut script = Script::new_mock(
        vec![format!("{base}/scripts/lib")],
        vec![],
        vec![instance],
        created.clone(),
    );
    let mut module = Module::new();
    let shared = fake_state.clone();
    module.set_native_fn("resource", move |kind: String, ns: String| {
        Ok(FakeApi {
            kind,
            ns,
            state: shared.clone(),
        })
    });
    let shared = fake_state.clone();
    module.set_native_fn("resource", move |kind: String| {
        Ok(FakeApi {
            kind,
            ns: String::new(),
            state: shared.clone(),
        })
    });
    script.engine.register_static_module("k8s", module.into());
    for (name, label) in [
        ("set_status_backup_pending", "pending"),
        ("set_status_backup_done", "done"),
    ] {
        let shared = fake_state.clone();
        script
            .engine
            .register_fn(name, move |_: &mut K8sInstanceMock, message: &str| {
                shared.lock().unwrap().timeline.push(format!("{label}:{message}"));
            });
    }
    script
        .engine
        .register_type_with_name::<FakeApi>("FakeApi")
        .register_fn("get", FakeApi::get)
        .register_fn("get_obj", FakeApi::get_obj)
        .register_fn("list", FakeApi::list)
        .register_fn("create", FakeApi::create)
        .register_fn("replace", FakeApi::replace);
    script
        .engine
        .register_type_with_name::<FakeObj>("FakeObj")
        .register_get("metadata", FakeObj::get_metadata)
        .register_fn("delete", FakeObj::delete)
        .register_fn("wait_deleted", FakeObj::wait_deleted)
        .register_fn("wait_for", FakeObj::wait_for);
    (script, fake_state, created)
}

// ── Scenario: aucune sauvegarde configurée ───────────────────────────────────

#[test]
fn no_vitals_returns_without_creating() {
    let (mut script, created) = official_script(vec![instance_json("ServiceInstance", false, None)]);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("sans vitals, la lane revient sans lever");
    assert!(created.lock().unwrap().is_empty(), "rien n'est créé sans vitals");
}

#[test]
fn backup_disabled_returns_without_creating() {
    // Ni annotation sur le namespace ni CronJob : rien n'a jamais été sauvegardé.
    let state = FakeState {
        objects: vec![secret_json()],
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", false, APPSLUG))
        .expect("use_backup faux et pas de CronJob, la lane revient sans lever");
    assert!(
        objects_of(&state.lock().unwrap(), "Job").is_empty(),
        "rien n'est créé quand les sauvegardes sont désactivées"
    );
}

#[test]
fn absent_backup_settings_secret_returns_without_creating() {
    // Le faux répond une erreur de forme NotFound, comme la vraie API : le script
    // doit la lire « aucune sauvegarde configurée », pas « panne d'API ».
    let (mut script, state, _created) =
        fake_script(instance_json("ServiceInstance", true, None), FakeState::default());
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("Secret backup-settings absent, la lane revient sans lever");
    assert!(
        objects_of(&state.lock().unwrap(), "Job").is_empty(),
        "aucun Job n'est créé sans Secret"
    );
}

// ── Scenario: sauvegarde réussie avant suppression ───────────────────────────

#[test]
fn successful_backup_reuses_the_cronjob_template_and_owns_the_instance() {
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(APPSLUG)],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("la sauvegarde réussit, la lane revient");

    let jobs = objects_of(&state.lock().unwrap(), "Job");
    assert_eq!(jobs.len(), 1, "un seul Job de pré-suppression");
    let job = to_json(&jobs[0]);
    assert_eq!(job["metadata"]["name"], JOB_NAME);
    assert_eq!(
        job["spec"],
        to_json(&cronjob_json(APPSLUG))["spec"]["jobTemplate"]["spec"],
        "le Job reprend le jobTemplate du CronJob sans le re-rendre"
    );
    assert_eq!(
        job["metadata"]["labels"][COMPONENT], "pre-delete-backup",
        "le Job survit au balayage backup/restore"
    );
    let references = job["metadata"]["ownerReferences"]
        .as_array()
        .expect("ownerReferences");
    assert_eq!(references.len(), 1);
    assert_eq!(references[0]["apiVersion"], "vynil.solidite.fr/v1");
    assert_eq!(references[0]["kind"], "ServiceInstance");
    assert_eq!(references[0]["name"], INST);
    assert_eq!(references[0]["uid"], UID);
    // Ni TTL ni annotation d'expiration posés sur le Job.
    assert!(job["spec"].get("ttlSecondsAfterFinished").is_none());
    assert!(
        job["metadata"]
            .get("annotations")
            .and_then(|annotations| annotations.get("batch.kubernetes.io/job-completion-index"))
            .is_none()
    );
}

#[test]
fn tenant_instance_owns_its_pre_delete_backup_job() {
    // Même flux sur la lane tenant : l'ownerReference porte le kind TenantInstance.
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(APPSLUG)],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("TenantInstance", true, None), state);
    let _ = script
        .eval(&run_src("tenant", true, APPSLUG))
        .expect("la sauvegarde tenant réussit");
    let jobs = objects_of(&state.lock().unwrap(), "Job");
    assert_eq!(jobs.len(), 1);
    let job = to_json(&jobs[0]);
    assert_eq!(job["metadata"]["ownerReferences"][0]["kind"], "TenantInstance");
    assert_eq!(job["metadata"]["ownerReferences"][0]["uid"], UID);
}

// ── Scenario: sauvegarde en échec ────────────────────────────────────────────

#[test]
fn failed_job_raises_with_a_motif_giving_both_escapes() {
    let (mut script, created) = official_script(vec![
        instance_json("ServiceInstance", true, None),
        secret_json(),
        job_json(JOB_NAME, UID, "ServiceInstance", &failed(), "pre-delete-backup"),
    ]);
    pin_service_instance_type(&mut script);
    let error = script
        .eval(&run_src("service", true, APPSLUG))
        .expect_err("un Job en échec lève");
    let message = error.to_string();
    assert!(message.contains(JOB_NAME), "le motif nomme le Job: {message}");
    assert!(
        message.contains(SKIP),
        "le motif donne les deux issues (supprimer le Job, ou l'annotation): {message}"
    );
    assert!(
        created.lock().unwrap().is_empty(),
        "le Job en échec est laissé en place, aucun nouveau n'est créé"
    );
}

// ── Scenario: lane rejouée après succès ──────────────────────────────────────

#[test]
fn replayed_lane_after_success_returns_without_creating() {
    // Pas de CronJob(semé) : delete_backup l'a déjà balayé — le Job terminé doit
    // quand même laisser passer la lane.
    let (mut script, created) = official_script(vec![
        instance_json("ServiceInstance", true, None),
        secret_json(),
        job_json(JOB_NAME, UID, "ServiceInstance", &complete(), "pre-delete-backup"),
    ]);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("rejeu après succès : la lane revient sans lever");
    assert!(
        created.lock().unwrap().is_empty(),
        "rien n'est recréé après un succès"
    );
}

// ── Scenario: lane rejouée pendant la sauvegarde ─────────────────────────────

#[test]
fn replayed_lane_during_backup_waits_and_does_not_duplicate() {
    let state = FakeState {
        objects: vec![
            secret_json(),
            cronjob_json(APPSLUG),
            job_json(JOB_NAME, UID, "ServiceInstance", &active(), "pre-delete-backup"),
        ],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("le Job actif se termine pendant l'attente, la lane revient");
    assert_eq!(
        objects_of(&state.lock().unwrap(), "Job").len(),
        1,
        "le Job actif est attendu, jamais doublé"
    );
    let timeline = state.lock().unwrap().timeline.clone();
    assert!(
        !timeline.iter().any(|event| event.starts_with("create:")),
        "aucune création pendant un rejeu: {timeline:?}"
    );
    assert!(
        !timeline.iter().any(|event| event.starts_with("delete:")),
        "le Job du même propriétaire est conservé: {timeline:?}"
    );
}

// ── Scenario: CronJob absent alors qu'une sauvegarde est configurée ──────────

#[test]
fn absent_cronjob_raises_and_names_the_cronjob() {
    // Vitals + Secret, ni CronJob ni Job : le cas « installation interrompue ».
    let (mut script, _state, _created) =
        fake_script(instance_json("ServiceInstance", true, None), FakeState {
            objects: vec![secret_json()],
            ..FakeState::default()
        });
    pin_service_instance_type(&mut script);
    let error = script
        .eval(&run_src("service", true, APPSLUG))
        .expect_err("un CronJob absent lève");
    let message = error.to_string();
    assert!(
        message.contains(CRON_NAME),
        "le motif nomme le CronJob absent: {message}"
    );
}

// ── Scenario: Secret illisible ───────────────────────────────────────────────

#[test]
fn unreadable_secret_raises() {
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(APPSLUG)],
        secret_error: Some("connection reset by peer".to_string()),
        ..FakeState::default()
    };
    let (mut script, _state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let error = script
        .eval(&run_src("service", true, APPSLUG))
        .expect_err("une erreur d'API autre que NotFound lève");
    assert!(
        error.to_string().contains("connection reset by peer"),
        "l'erreur d'API remonte au lieu d'être prise pour une absence: {error}"
    );
}

// ── Scenario: contournement demandé ──────────────────────────────────────────

#[test]
fn annotation_skips_with_a_warning() {
    let (mut script, created) = official_script(vec![
        instance_json("ServiceInstance", true, Some("true")),
        secret_json(),
        cronjob_json(APPSLUG),
    ]);
    let warns = capturing_host(&mut script);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("l'annotation de contournement laisse revenir la lane");
    let warns = warns.lock().unwrap().clone();
    assert_eq!(warns.len(), 1, "un seul warning: {warns:?}");
    assert!(
        warns[0].contains(INST),
        "le warning nomme l'instance: {}",
        warns[0]
    );
    assert!(warns[0].contains(SKIP));
    assert!(created.lock().unwrap().is_empty(), "rien n'est créé");
}

#[test]
fn annotation_other_than_true_does_not_skip() {
    // Seule la valeur "true" compte : "false" (ou toute autre valeur) ne contourne pas.
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(APPSLUG)],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) =
        fake_script(instance_json("ServiceInstance", true, Some("false")), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("l'annotation \"false\" ne contourne pas la sauvegarde");
    assert_eq!(
        objects_of(&state.lock().unwrap(), "Job").len(),
        1,
        "la sauvegarde est bien créée"
    );
}

// ── Scenario: sauvegarde planifiée déjà en cours ─────────────────────────────

#[test]
fn scheduled_backup_job_finishes_before_the_pre_delete_job_is_created() {
    let state = FakeState {
        objects: vec![
            secret_json(),
            cronjob_json(APPSLUG),
            scheduled_job_json("shop-backup-2789", INST, &active()),
            scheduled_job_json("other-backup-1", "other", &active()),
        ],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("la sauvegarde planifiée se termine, la pré-suppression suit");

    let jobs = objects_of(&state.lock().unwrap(), "Job");
    assert_eq!(
        jobs.len(),
        3,
        "le Job planifié a fini, le Job de pré-suppression a été créé"
    );
    let backup = jobs
        .iter()
        .find(|job| meta_str(job, "name").as_deref() == Some("shop-backup-2789"))
        .expect("le Job planifié");
    assert_eq!(
        to_json(backup)["status"]["conditions"][0]["type"],
        "Complete",
        "le Job planifié est attendu jusqu'à sa fin"
    );
    let timeline = state.lock().unwrap().timeline.clone();
    let waited = timeline
        .iter()
        .position(|event| event == "wait:shop-backup-2789")
        .expect("le Job planifié est attendu");
    let created = timeline
        .iter()
        .position(|event| *event == format!("create:{JOB_NAME}"))
        .expect("le Job de pré-suppression est créé");
    assert!(
        !timeline.iter().any(|event| event == "wait:other-backup-1"),
        "la sauvegarde d'une autre instance n'est pas attendue: {timeline:?}"
    );
    assert!(
        waited < created,
        "le Job de pré-suppression n'est créé qu'après la fin du planifié: {timeline:?}"
    );
}

// ── Must: Job d'un autre propriétaire supprimé puis recréé ───────────────────

#[test]
fn foreign_owned_job_is_deleted_and_recreated() {
    let state = FakeState {
        objects: vec![
            secret_json(),
            cronjob_json(APPSLUG),
            job_json(
                JOB_NAME,
                "uid-other",
                "ServiceInstance",
                &active(),
                "pre-delete-backup",
            ),
        ],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("le Job étranger est remplacé");
    let state = state.lock().unwrap();
    let after: Vec<&str> = state
        .timeline
        .iter()
        .map(String::as_str)
        .skip_while(|event| *event != format!("delete:{JOB_NAME}"))
        .collect();
    assert_eq!(
        after.get(1).copied(),
        Some(format!("wait_deleted:{JOB_NAME}").as_str()),
        "la disparition est attendue avant de recréer: {after:?}"
    );
    assert_eq!(
        state.deletions,
        vec![JOB_NAME.to_string()],
        "le Job d'un autre propriétaire est supprimé"
    );
    let jobs = objects_of(&state, "Job");
    drop(state);
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        to_json(&jobs[0])["metadata"]["ownerReferences"][0]["uid"],
        UID,
        "le Job recréé appartient à l'instance"
    );
}

// ── Must: nom du Job tronqué à 63 caractères, suffixe préservé ───────────────

#[test]
fn long_appslug_is_truncated_keeping_the_suffix() {
    let appslug = format!("{}-{}", "s".repeat(40), "x".repeat(15)); // 56 caractères
    assert!(format!("{appslug}-pre-delete-backup").len() > 63);
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(&appslug)],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, &appslug))
        .expect("le nom tronqué tient en 63 caractères");
    let jobs = objects_of(&state.lock().unwrap(), "Job");
    assert_eq!(jobs.len(), 1);
    let name = meta_str(&jobs[0], "name").expect("nom du Job");
    assert_eq!(name.len(), 63, "le nom tient en 63 caractères: {name}");
    assert!(
        name.ends_with("-pre-delete-backup"),
        "le suffixe est préservé: {name}"
    );
    assert_eq!(name, format!("{}-pre-delete-backup", &appslug[..45]));
}

// ── Raises: attente expirée = sauvegarde non acquise, avec le motif ──────────

#[test]
fn expired_wait_raises_with_the_job_name() {
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(APPSLUG)],
        complete_on_wait: false,
        ..FakeState::default()
    };
    let (mut script, _state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let error = script
        .eval(&run_src("service", true, APPSLUG))
        .expect_err("une attente qui échoue bloque la suppression")
        .to_string();
    assert!(
        error.contains("did not finish") && error.contains(JOB_NAME),
        "{error}"
    );
}

// ── Must: un Pod terminé retient le volume — il part avant la suppression ──────

/// Pod d'un Job, tel que Kubernetes l'étiquette.
fn job_pod_json(job: &str) -> Dynamic {
    json(&serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": format!("{job}-abcde"), "namespace": NS, "labels": { "job-name": job } },
        "status": { "phase": "Succeeded" },
    }))
}

fn run_with(objects: Vec<Dynamic>, skip: Option<&str>) -> Arc<Mutex<FakeState>> {
    let state = FakeState {
        objects,
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, skip), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("la lane revient");
    state
}

#[test]
fn successful_backup_removes_its_pods_and_keeps_the_job() {
    let state = run_with(
        vec![
            secret_json(),
            cronjob_json(APPSLUG),
            job_pod_json(JOB_NAME),
            job_pod_json("autre-job"),
        ],
        None,
    );
    let state = state.lock().unwrap();
    assert_eq!(state.deletions, vec![format!("{JOB_NAME}-abcde")]);
    assert!(
        state.timeline.contains(&format!("wait_deleted:{JOB_NAME}-abcde")),
        "la disparition du Pod est attendue: {:?}",
        state.timeline
    );
    assert_eq!(objects_of(&state, "Job").len(), 1, "le Job reste");
    drop(state);
}

#[test]
fn replay_after_success_still_removes_the_pods() {
    let state = run_with(
        vec![
            secret_json(),
            job_json(JOB_NAME, UID, "ServiceInstance", &complete(), "pre-delete-backup"),
            job_pod_json(JOB_NAME),
        ],
        None,
    );
    assert_eq!(state.lock().unwrap().deletions, vec![format!("{JOB_NAME}-abcde")]);
}

#[test]
fn skip_annotation_removes_the_failed_job() {
    let state = run_with(
        vec![
            secret_json(),
            job_json(JOB_NAME, UID, "ServiceInstance", &failed(), "pre-delete-backup"),
        ],
        Some("true"),
    );
    let state = state.lock().unwrap();
    assert_eq!(state.deletions, vec![JOB_NAME.to_string()]);
    assert!(state.timeline.contains(&format!("wait_deleted:{JOB_NAME}")));
    drop(state);
}

// ── Sauvegarde avant montée de version (pre_upgrade_backup.sdd) ──────────────

const UPGRADE_JOB: &str = "shop-pre-upgrade-backup";
const UPGRADE_SKIP: &str = "vynil.solidite.fr/skip-backup-on-upgrade";

fn upgrade_job_json(passage: &str, status: &serde_json::Value) -> Dynamic {
    json(&serde_json::json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": UPGRADE_JOB,
            "namespace": NS,
            "labels": { COMPONENT: "pre-upgrade-backup" },
            "annotations": { "vynil.solidite.fr/upgrade": passage },
            "ownerReferences": [owner_ref("ServiceInstance", UID)],
        },
        "spec": { "template": { "spec": { "containers": [] } } },
        "status": status,
    }))
}

struct Upgrade {
    current: &'static str,
    requested: &'static str,
    use_backup: bool,
    skip: Option<&'static str>,
    delete_error: Option<&'static str>,
    objects: Vec<Dynamic>,
}

impl Upgrade {
    const fn new(current: &'static str, requested: &'static str, objects: Vec<Dynamic>) -> Self {
        Self {
            current,
            requested,
            use_backup: true,
            skip: None,
            delete_error: None,
            objects,
        }
    }

    fn run(self) -> (Result<(), String>, Arc<Mutex<FakeState>>) {
        let mut metadata = serde_json::json!({ "name": INST, "namespace": NS, "uid": UID });
        if let Some(value) = self.skip {
            metadata["annotations"] = serde_json::json!({ UPGRADE_SKIP: value });
        }
        let instance = json(&serde_json::json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "ServiceInstance",
            "metadata": metadata,
            "spec": {},
            "status": { "vitals": [{ "kind": "PersistentVolumeClaim", "name": "shop-data" }] },
        }));
        let state = FakeState {
            objects: self.objects,
            delete_error: self.delete_error.map(str::to_string),
            complete_on_wait: true,
            ..FakeState::default()
        };
        let (mut script, state, _created) = fake_script(instance, state);
        pin_service_instance_type(&mut script);
        let src = format!(
            r#"
            import "pre_upgrade_backup" as pub_;
            let instance = get_service_instance("{NS}", "{INST}");
            pub_::run(instance, #{{
                namespace: #{{ use_backup: {} }},
                instance: #{{ appslug: "{APPSLUG}", "package": #{{ name: "shop-pkg" }},
                              current: "{}", requested: "{}" }}
            }});
            "#,
            self.use_backup, self.current, self.requested
        );
        let result = script.eval(&src).map(|_| ()).map_err(|e| e.to_string());
        (result, state)
    }
}

fn configured() -> Vec<Dynamic> {
    vec![secret_json(), cronjob_json(APPSLUG)]
}

fn passage_of(state: &FakeState) -> Vec<String> {
    objects_of(state, "Job")
        .iter()
        .map(|job| {
            to_json(job)["metadata"]["annotations"]["vynil.solidite.fr/upgrade"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

#[test]
fn first_install_and_same_version_back_up_nothing() {
    for (current, requested) in [("", "1.1.0"), ("1.1.0", "1.1.0")] {
        let (result, state) = Upgrade::new(current, requested, configured()).run();
        result.unwrap();
        assert!(
            objects_of(&state.lock().unwrap(), "Job").is_empty(),
            "{current} -> {requested}"
        );
    }
}

#[test]
fn going_back_removes_the_abandoned_backup_so_the_next_try_takes_a_new_one() {
    let mut objects = configured();
    objects.push(upgrade_job_json("1.0.0 -> 1.1.0", &complete()));
    objects.push(job_pod_json(UPGRADE_JOB));
    // Retour à la version installée après une installation en échec.
    let (result, state) = Upgrade::new("1.0.0", "1.0.0", objects).run();
    result.unwrap();
    let after_return = {
        let state = state.lock().unwrap();
        assert_eq!(state.deletions, [
            format!("{UPGRADE_JOB}-abcde"),
            UPGRADE_JOB.to_string()
        ]);
        state.objects.clone()
    };

    let (result, state) = Upgrade::new("1.0.0", "1.1.0", after_return).run();
    result.unwrap();
    let state = state.lock().unwrap();
    assert!(
        state.timeline.contains(&format!("create:{UPGRADE_JOB}")),
        "une nouvelle sauvegarde est prise: {:?}",
        state.timeline
    );
    drop(state);
}

#[test]
fn undeletable_abandoned_backup_blocks_the_lane() {
    let mut objects = configured();
    objects.push(upgrade_job_json("1.0.0 -> 1.1.0", &complete()));
    let mut upgrade = Upgrade::new("1.0.0", "1.0.0", objects);
    upgrade.delete_error = Some("connection reset by peer");
    let (result, _state) = upgrade.run();
    let error = result.expect_err("un Job périmé ne reste pas en silence");
    assert!(error.contains("connection reset by peer"), "{error}");
}

#[test]
fn upgrade_without_configured_backup_goes_on() {
    // Ni drapeau ni CronJob : rien n'a jamais été sauvegardé.
    let mut upgrade = Upgrade::new("1.0.0", "1.1.0", vec![secret_json()]);
    upgrade.use_backup = false;
    let (result, state) = upgrade.run();
    result.unwrap();
    assert!(objects_of(&state.lock().unwrap(), "Job").is_empty());
}

#[test]
fn upgrade_creates_a_job_marked_with_the_passage() {
    let (result, state) = Upgrade::new("1.0.0", "1.1.0", configured()).run();
    result.unwrap();
    let state = state.lock().unwrap();
    let jobs = objects_of(&state, "Job");
    assert_eq!(jobs.len(), 1);
    let job = to_json(&jobs[0]);
    assert_eq!(job["metadata"]["name"], UPGRADE_JOB);
    assert_eq!(job["metadata"]["labels"][COMPONENT], "pre-upgrade-backup");
    assert_eq!(job["metadata"]["ownerReferences"][0]["uid"], UID);
    assert_eq!(passage_of(&state), ["1.0.0 -> 1.1.0"]);
    drop(state);
}

#[test]
fn downgrade_is_backed_up_too() {
    let (result, state) = Upgrade::new("1.1.0", "1.0.0", configured()).run();
    result.unwrap();
    assert_eq!(passage_of(&state.lock().unwrap()), ["1.1.0 -> 1.0.0"]);
}

#[test]
fn failed_upgrade_backup_blocks_with_both_escapes() {
    let mut objects = configured();
    objects.push(upgrade_job_json("1.0.0 -> 1.1.0", &failed()));
    let (result, _state) = Upgrade::new("1.0.0", "1.1.0", objects).run();
    let error = result.expect_err("la montée de version est bloquée");
    assert!(
        error.contains(UPGRADE_JOB) && error.contains(UPGRADE_SKIP),
        "{error}"
    );
    assert!(error.contains("1.1.0"), "le motif dit la valeur à poser: {error}");
}

#[test]
fn replayed_upgrade_keeps_the_first_backup() {
    let mut objects = configured();
    objects.push(upgrade_job_json("1.0.0 -> 1.1.0", &complete()));
    let (result, state) = Upgrade::new("1.0.0", "1.1.0", objects).run();
    result.unwrap();
    let state = state.lock().unwrap();
    assert!(state.deletions.is_empty() && !state.timeline.iter().any(|e| e.starts_with("create:")));
    drop(state);
}

#[test]
fn new_target_version_replaces_the_previous_backup() {
    let mut objects = configured();
    objects.push(upgrade_job_json("1.0.0 -> 1.1.0", &complete()));
    let (result, state) = Upgrade::new("1.0.0", "1.2.0", objects).run();
    result.unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.deletions, [UPGRADE_JOB]);
    assert_eq!(passage_of(&state), ["1.0.0 -> 1.2.0"]);
    drop(state);
}

#[test]
fn skip_annotation_is_valid_for_the_named_version_only() {
    let mut objects = configured();
    objects.push(upgrade_job_json("1.0.0 -> 1.1.0", &failed()));
    let mut upgrade = Upgrade::new("1.0.0", "1.1.0", objects);
    upgrade.skip = Some("1.1.0");
    let (result, state) = upgrade.run();
    result.unwrap();
    assert_eq!(state.lock().unwrap().deletions, [UPGRADE_JOB]);

    let mut upgrade = Upgrade::new("1.1.0", "1.2.0", configured());
    upgrade.skip = Some("1.1.0");
    let (result, state) = upgrade.run();
    result.unwrap();
    assert_eq!(passage_of(&state.lock().unwrap()), ["1.1.0 -> 1.2.0"]);
}

#[test]
fn delete_removes_a_leftover_upgrade_job() {
    let state = run_with(
        vec![
            secret_json(),
            cronjob_json(APPSLUG),
            upgrade_job_json("1.0.0 -> 1.1.0", &failed()),
        ],
        None,
    );
    let state = state.lock().unwrap();
    assert!(
        state.deletions.contains(&UPGRADE_JOB.to_string()),
        "{:?}",
        state.deletions
    );
    drop(state);
}

// ── Scenario: namespace illisible ────────────────────────────────────────────

#[test]
fn unreadable_namespace_raises_when_the_context_says_no_backup() {
    let state = FakeState {
        objects: vec![secret_json()],
        namespace_error: Some("connection reset by peer".to_string()),
        ..FakeState::default()
    };
    let (mut script, _state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let error = script
        .eval(&run_src("service", false, APPSLUG))
        .expect_err("un namespace illisible ne vaut pas « pas de sauvegarde »");
    assert!(error.to_string().contains("connection reset by peer"), "{error}");
}

// ── Scenario: sauvegarde active que le contexte n'a pas vue ──────────────────

#[test]
fn existing_cronjob_is_backed_up_even_when_the_context_says_no_backup() {
    let state = FakeState {
        objects: vec![secret_json(), cronjob_json(APPSLUG)],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", false, APPSLUG))
        .expect("la sauvegarde est prise");
    assert_eq!(objects_of(&state.lock().unwrap(), "Job").len(), 1);
}

// ── Scenario: attente visible sur l'instance ─────────────────────────────────

#[test]
fn waiting_is_published_before_each_wait_and_the_cronjob_is_suspended() {
    let state = FakeState {
        objects: vec![
            secret_json(),
            cronjob_json(APPSLUG),
            scheduled_job_json("shop-backup-2789", INST, &active()),
        ],
        complete_on_wait: true,
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("la sauvegarde réussit");
    let timeline = state.lock().unwrap().timeline.clone();
    let at = |start: &str, part: &str| {
        timeline
            .iter()
            .position(|event| event.starts_with(start) && event.contains(part))
            .unwrap_or_else(|| panic!("{start} {part} absent de {timeline:?}"))
    };
    let suspended = at(&format!("replace:{CRON_NAME}:"), r#""suspend":true"#);
    // L'objet entier est renvoyé : un envoi partiel effacerait la planification.
    assert!(timeline[suspended].contains("jobTemplate"), "{timeline:?}");
    assert!(suspended < at("wait:", "shop-backup-2789"), "{timeline:?}");
    assert!(
        at("pending:", "shop-backup-2789") < at("wait:", "shop-backup-2789"),
        "{timeline:?}"
    );
    assert!(at("pending:", JOB_NAME) < at("wait:", JOB_NAME), "{timeline:?}");
    assert!(at("wait:", JOB_NAME) < at("done:", JOB_NAME), "{timeline:?}");
}

#[test]
fn replayed_lane_after_success_says_the_backup_is_done() {
    // Le passage précédent a publié « en attente » puis a été tué.
    let state = FakeState {
        objects: vec![
            secret_json(),
            job_json(JOB_NAME, UID, "ServiceInstance", &complete(), "pre-delete-backup"),
        ],
        ..FakeState::default()
    };
    let (mut script, state, _created) = fake_script(instance_json("ServiceInstance", true, None), state);
    pin_service_instance_type(&mut script);
    let _ = script
        .eval(&run_src("service", true, APPSLUG))
        .expect("le Job réussi laisse passer");
    let timeline = state.lock().unwrap().timeline.clone();
    assert!(
        timeline.iter().any(|event| event.starts_with("done:")),
        "{timeline:?}"
    );
}

// ── Montée de version : retours de revue de la suppression ───────────────────

#[test]
fn upgrade_is_backed_up_when_the_context_missed_the_backup() {
    let mut upgrade = Upgrade::new("1.0.0", "1.1.0", configured());
    upgrade.use_backup = false;
    let (result, state) = upgrade.run();
    result.unwrap();
    assert_eq!(passage_of(&state.lock().unwrap()), ["1.0.0 -> 1.1.0"]);
}

#[test]
fn upgrade_reports_the_wait_and_leaves_the_cronjob_running() {
    let (result, state) = Upgrade::new("1.0.0", "1.1.0", configured()).run();
    result.unwrap();
    let timeline = state.lock().unwrap().timeline.clone();
    for prefix in ["pending:", "done:"] {
        assert!(
            timeline.iter().any(|event| event.starts_with(prefix)),
            "{timeline:?}"
        );
    }
    assert!(
        !timeline.iter().any(|event| event.starts_with("replace:")),
        "le CronJob n'est pas suspendu : {timeline:?}"
    );
}
