//! Tests du script Rhai `agent/scripts/lib/backup_cleanup.rhai` (scénarios de
//! `agent/scripts/lib/backup_cleanup.sdd`) et de son appel par les deux lanes `backup.rhai`.
//!
//! Le module `k8s` est remplacé par un faux natif **avec état** (même motif que le faux natif
//! de `rhai_crd_ready.rs`) : Pods et Jobs sont des maps Rhai gardées dans un `Mutex` ;
//! `resource(kind, ns)` rend une poignée, `get`/`list` (qui ignore le sélecteur, comme le vrai
//! API côté mock) et `get_obj(...).delete()` opèrent sur cet état et tracent les suppressions.

use common::{
    RhaiRes,
    rhaihandler::{Module, Script},
};
use rhai::Dynamic;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// Noms tracés : warns, infos et suppressions, dans l'ordre.
type Recorded = Arc<Mutex<Vec<String>>>;

/// État partagé du faux API : les objets par kind, le refus de listage des Jobs (droit
/// manquant) et le journal des suppressions.
#[derive(Default)]
struct FakeState {
    objects: Vec<(String, Dynamic)>,
    deny_job_list: bool,
    /// Jobs encore listés mais déjà disparus au moment de les supprimer.
    vanished: Vec<String>,
    deleted: Recorded,
}

/// Poignée de ressource du faux `k8s`, comme `K8sGeneric`.
#[derive(Clone)]
struct FakeApi {
    kind: String,
    state: Arc<Mutex<FakeState>>,
}

/// Poignée d'objet du faux `k8s`, comme `K8sObject` : seule sa suppression compte.
#[derive(Clone)]
struct FakeObj {
    kind: String,
    name: String,
    state: Arc<Mutex<FakeState>>,
}

/// Nom `metadata.name` d'un objet Rhai.
fn obj_name(obj: &Dynamic) -> Option<String> {
    let map = obj.as_map_ref().ok()?;
    let meta = map.get("metadata")?.as_map_ref().ok()?;
    meta.get("name")?.clone().into_string().ok()
}

/// Remplace le module statique `k8s` du moteur par le faux décrit ci-dessus.
fn fake_k8s(rhai: &mut Script, state: &Arc<Mutex<FakeState>>) {
    rhai.engine.register_type_with_name::<FakeApi>("FakeApi");
    rhai.engine.register_type_with_name::<FakeObj>("FakeObj");
    let mut m = Module::new();
    let s = Arc::clone(state);
    m.set_native_fn("resource", move |kind: String, _ns: String| {
        Ok(FakeApi {
            kind,
            state: Arc::clone(&s),
        })
    });
    rhai.engine.register_static_module("k8s", m.into());
    rhai.engine
        .register_fn("get", |h: &mut FakeApi, name: String| -> RhaiRes<Dynamic> {
            let found = {
                let st = h.state.lock().unwrap();
                st.objects
                    .iter()
                    .find(|(kind, obj)| *kind == h.kind && obj_name(obj).as_deref() == Some(name.as_str()))
                    .map(|(_, obj)| obj.clone())
            };
            match found {
                Some(obj) => Ok(obj),
                None => Err(format!("not found: {} {}", h.kind, name).into()),
            }
        });
    rhai.engine
        .register_fn("list", |h: &mut FakeApi, _labels: String| -> RhaiRes<Dynamic> {
            let (denied, objs) = {
                let st = h.state.lock().unwrap();
                (
                    h.kind == "Job" && st.deny_job_list,
                    st.objects
                        .iter()
                        .filter(|(kind, _)| *kind == h.kind)
                        .map(|(_, obj)| obj.clone())
                        .collect::<Vec<_>>(),
                )
            };
            if denied {
                return Err("jobs is forbidden: User cannot list jobs".into());
            }
            // Le sélecteur est ignoré : le script filtre côté script.
            let mut items = rhai::Array::new();
            for obj in objs {
                items.push(obj);
            }
            let mut res = rhai::Map::new();
            res.insert("items".into(), Dynamic::from_array(items));
            Ok(Dynamic::from_map(res))
        });
    rhai.engine
        .register_fn("get_obj", |h: &mut FakeApi, name: String| -> RhaiRes<FakeObj> {
            let found = {
                let st = h.state.lock().unwrap();
                !st.vanished.contains(&name)
                    && st
                        .objects
                        .iter()
                        .any(|(k, o)| *k == h.kind && obj_name(o).as_deref() == Some(name.as_str()))
            };
            if !found {
                return Err(format!("not found: {} {}", h.kind, name).into());
            }
            Ok(FakeObj {
                kind: h.kind.clone(),
                name,
                state: Arc::clone(&h.state),
            })
        });
    rhai.engine.register_fn("delete", |o: &mut FakeObj| {
        {
            let mut st = o.state.lock().unwrap();
            st.objects
                .retain(|(k, obj)| !(*k == o.kind && obj_name(obj).as_deref() == Some(o.name.as_str())));
        }
        o.state
            .lock()
            .unwrap()
            .deleted
            .lock()
            .unwrap()
            .push(format!("{} {}", o.kind, o.name));
    });
}

/// Remplace le module statique `host` du moteur par un faux natif : `get_env` lit `envs`,
/// `shell_run` rend 0, `is_file` rend false, les logs tracent (warn et info) ou sont muets.
fn fake_host(
    rhai: &mut Script,
    envs: &[(&str, &str)],
    warns: Recorded,
    infos: Recorded,
    cmds: Recorded,
    backup_sh: bool,
) {
    let envs: HashMap<String, String> = envs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    let mut m = Module::new();
    m.set_native_fn("get_env", move |name: &str| {
        Ok(envs.get(name).cloned().unwrap_or_default())
    });
    let w = warns;
    m.set_native_fn("log_warn", move |msg: &str| {
        w.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    let i = infos;
    m.set_native_fn("log_info", move |msg: &str| {
        i.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    let c = cmds;
    m.set_native_fn("shell_run", move |cmd: &str| {
        c.lock().unwrap().push(cmd.to_string());
        Ok(0i64)
    });
    m.set_native_fn("is_file", move |p: &str| {
        Ok(backup_sh && p.ends_with("/scripts/backup.sh"))
    });
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("log_error", |_m: &str| Ok(()));
    rhai.engine.register_static_module("host", m.into());
}

/// Un Job `backup` de l'instance `instance`, paquets `pkg`, avec les conditions données et
/// horodaté `created`.
fn job(
    name: &str,
    component: &str,
    instance: &str,
    pkg: &str,
    conditions: &[(&str, &str)],
    created: &str,
) -> Dynamic {
    let mut labels = rhai::Map::new();
    labels.insert(
        "app.kubernetes.io/component".into(),
        Dynamic::from(component.to_string()),
    );
    labels.insert(
        "app.kubernetes.io/instance".into(),
        Dynamic::from(instance.to_string()),
    );
    labels.insert("app.kubernetes.io/name".into(), Dynamic::from(pkg.to_string()));
    let mut meta = rhai::Map::new();
    meta.insert("name".into(), Dynamic::from(name.to_string()));
    meta.insert("labels".into(), Dynamic::from_map(labels));
    meta.insert("creationTimestamp".into(), Dynamic::from(created.to_string()));
    let mut conds = rhai::Array::new();
    for (kind, status) in conditions {
        let mut c = rhai::Map::new();
        c.insert("type".into(), Dynamic::from(kind.to_string()));
        c.insert("status".into(), Dynamic::from(status.to_string()));
        conds.push(Dynamic::from_map(c));
    }
    let mut status = rhai::Map::new();
    status.insert("conditions".into(), Dynamic::from_array(conds));
    let mut obj = rhai::Map::new();
    obj.insert("metadata".into(), Dynamic::from_map(meta));
    obj.insert("status".into(), Dynamic::from_map(status));
    Dynamic::from_map(obj)
}

/// Un Pod `name` porté par l'owner `owner` (`None` : sans `ownerReferences`).
fn pod(name: &str, owner: Option<(&str, &str)>) -> Dynamic {
    let mut meta = rhai::Map::new();
    meta.insert("name".into(), Dynamic::from(name.to_string()));
    if let Some((kind, oname)) = owner {
        let mut o = rhai::Map::new();
        o.insert("kind".into(), Dynamic::from(kind.to_string()));
        o.insert("name".into(), Dynamic::from(oname.to_string()));
        meta.insert(
            "ownerReferences".into(),
            Dynamic::from(vec![Dynamic::from_map(o)]),
        );
    }
    let mut obj = rhai::Map::new();
    obj.insert("metadata".into(), Dynamic::from_map(meta));
    Dynamic::from_map(obj)
}

const FAILED: &[(&str, &str)] = &[("Failed", "True")];
const SUCCEEDED: &[(&str, &str)] = &[("Succeeded", "True")];
const ACTIVE: &[(&str, &str)] = &[("Running", "True")];

/// Script sur `scripts/lib` seul avec le faux `k8s` et le faux `host` (`POD_NAME` donné),
/// l'état partagé et les traces.
fn cleanup_script(pod_name: &str) -> (Script, Arc<Mutex<FakeState>>, Recorded, Recorded, Recorded) {
    let base = env!("CARGO_MANIFEST_DIR");
    let mut rhai = Script::new_mock(
        vec![format!("{base}/scripts/lib")],
        vec![],
        vec![],
        Arc::default(),
    );
    let state = Arc::new(Mutex::new(FakeState::default()));
    fake_k8s(&mut rhai, &state);
    let warns = Recorded::default();
    let infos = Recorded::default();
    let cmds = Recorded::default();
    fake_host(
        &mut rhai,
        &[("POD_NAME", pod_name)],
        warns.clone(),
        infos.clone(),
        cmds.clone(),
        false,
    );
    (rhai, state, warns, infos, cmds)
}

/// Injecte un objet dans l'état du faux API.
fn seed(state: &Arc<Mutex<FakeState>>, kind: &str, obj: Dynamic) {
    state.lock().unwrap().objects.push((kind.to_string(), obj));
}

/// Suppressions tracées, dans l'ordre.
fn deleted(state: &Arc<Mutex<FakeState>>) -> Vec<String> {
    state.lock().unwrap().deleted.lock().unwrap().clone()
}

/// Le Job courant réussi et son Pod, plus `extra` (les Jobs à tester), puis `run`.
fn with_current_pod(
    state: &Arc<Mutex<FakeState>>,
    pod_name: &str,
    current_job: &str,
    created: &str,
    extra: &[(&str, Dynamic)],
) {
    seed(state, "Pod", pod(pod_name, Some(("Job", current_job))));
    seed(
        state,
        "Job",
        job(current_job, "backup", "inst", "app", SUCCEEDED, created),
    );
    for (kind, obj) in extra {
        seed(state, kind, obj.clone());
    }
}

/// Appelle `backup_cleanup::run` sur le script donné.
fn run_cleanup(rhai: &mut Script) -> Result<(), String> {
    rhai.eval(r#"import "backup_cleanup" as bc; bc::run(#{ namespace: "ns" });"#)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// Handles: un Job déjà disparu est ignoré, les autres sont traités (backup_cleanup.sdd)
#[test]
fn un_job_disparu_n_arrete_pas_le_nettoyage() {
    let (mut rhai, state, warns, _infos, _cmds) = cleanup_script("backup-cur");
    let old = |name: &str| job(name, "backup", "inst", "app", FAILED, "2026-01-01T00:00:00Z");
    with_current_pod(&state, "backup-cur", "backup-cur", "2026-01-02T00:00:00Z", &[
        ("Job", old("backup-parti")),
        ("Job", old("backup-reste")),
    ]);
    state.lock().unwrap().vanished.push("backup-parti".to_string());
    run_cleanup(&mut rhai).unwrap();
    assert_eq!(deleted(&state), ["Job backup-reste"]);
    assert_eq!(warns.lock().unwrap().len(), 1, "le Job disparu est signalé");
}

// Scenario: un succès efface les échecs plus anciens (backup_cleanup.sdd)
#[test]
fn un_succes_efface_les_echecs_plus_anciens() {
    let (mut rhai, state, warns, _infos, _cmds) = cleanup_script("backup-cur");
    with_current_pod(&state, "backup-cur", "backup-cur", "2026-01-02T00:00:00Z", &[
        (
            "Job",
            job(
                "backup-old-1",
                "backup",
                "inst",
                "app",
                FAILED,
                "2026-01-01T00:00:00Z",
            ),
        ),
        (
            "Job",
            job(
                "backup-old-2",
                "backup",
                "inst",
                "app",
                FAILED,
                "2026-01-01T12:00:00Z",
            ),
        ),
    ]);
    run_cleanup(&mut rhai).unwrap();
    assert_eq!(
        deleted(&state),
        ["Job backup-old-1", "Job backup-old-2"],
        "les deux Jobs en échec plus anciens doivent être supprimés (leur Pod suit, suppression propagée)"
    );
    let warns = warns.lock().unwrap().clone();
    assert!(warns.is_empty(), "warns: {warns:?}");
}

// Scenario: un échec plus récent est conservé (backup_cleanup.sdd)
#[test]
fn un_echec_plus_recent_est_conserve() {
    let (mut rhai, state, warns, _infos, _cmds) = cleanup_script("backup-cur");
    with_current_pod(&state, "backup-cur", "backup-cur", "2026-01-02T00:00:00Z", &[(
        "Job",
        job(
            "backup-new",
            "backup",
            "inst",
            "app",
            FAILED,
            "2026-01-03T00:00:00Z",
        ),
    )]);
    run_cleanup(&mut rhai).unwrap();
    assert!(deleted(&state).is_empty(), "un échec plus récent doit rester");
    let warns = warns.lock().unwrap().clone();
    assert!(warns.is_empty(), "warns: {warns:?}");
}

// Scenario: seuls les échecs de sauvegarde sont visés (backup_cleanup.sdd)
#[test]
fn seuls_les_echecs_de_sauvegarde_sont_vises() {
    let (mut rhai, state, warns, _infos, _cmds) = cleanup_script("backup-cur");
    with_current_pod(&state, "backup-cur", "backup-cur", "2026-01-02T00:00:00Z", &[
        // Un réussi, plus ancien.
        (
            "Job",
            job(
                "backup-ok",
                "backup",
                "inst",
                "app",
                SUCCEEDED,
                "2026-01-01T00:00:00Z",
            ),
        ),
        // Un actif, plus ancien.
        (
            "Job",
            job(
                "backup-active",
                "backup",
                "inst",
                "app",
                ACTIVE,
                "2026-01-01T00:00:00Z",
            ),
        ),
        // Un restore en échec, plus ancien.
        (
            "Job",
            job(
                "restore-old",
                "restore",
                "inst",
                "app",
                FAILED,
                "2026-01-01T00:00:00Z",
            ),
        ),
        // Un backup en échec d'une autre instance, plus ancien.
        (
            "Job",
            job(
                "backup-other",
                "backup",
                "autre",
                "app",
                FAILED,
                "2026-01-01T00:00:00Z",
            ),
        ),
    ]);
    run_cleanup(&mut rhai).unwrap();
    assert!(
        deleted(&state).is_empty(),
        "aucun de ces Jobs ne doit être supprimé : {:?}",
        deleted(&state)
    );
    let warns = warns.lock().unwrap().clone();
    assert!(warns.is_empty(), "warns: {warns:?}");
}

// Scenario: droit manquant (backup_cleanup.sdd)
#[test]
fn droit_manquant() {
    let (mut rhai, state, warns, _infos, _cmds) = cleanup_script("backup-cur");
    with_current_pod(&state, "backup-cur", "backup-cur", "2026-01-02T00:00:00Z", &[(
        "Job",
        job(
            "backup-old",
            "backup",
            "inst",
            "app",
            FAILED,
            "2026-01-01T00:00:00Z",
        ),
    )]);
    state.lock().unwrap().deny_job_list = true;
    run_cleanup(&mut rhai).unwrap();
    let warns = warns.lock().unwrap().clone();
    assert!(
        warns.iter().any(|w| w.contains("forbidden")),
        "un warning doit tracer le refus : {warns:?}"
    );
    assert!(deleted(&state).is_empty(), "rien ne doit être supprimé");
}

// Scenario: Job courant introuvable (backup_cleanup.sdd)
#[test]
fn job_courant_introuvable() {
    // POD_NAME vide.
    let (mut rhai, state, _warns, _infos, _cmds) = cleanup_script("");
    seed(
        &state,
        "Job",
        job(
            "backup-old",
            "backup",
            "inst",
            "app",
            FAILED,
            "2026-01-01T00:00:00Z",
        ),
    );
    run_cleanup(&mut rhai).unwrap();
    assert!(deleted(&state).is_empty(), "POD_NAME vide : rien à supprimer");

    // Pod sans ownerReference de kind Job.
    for owner in [None, Some(("ReplicaSet", "backup-cur"))] {
        let (mut rhai, state, _warns, _infos, _cmds) = cleanup_script("backup-cur");
        seed(&state, "Pod", pod("backup-cur", owner));
        seed(
            &state,
            "Job",
            job(
                "backup-old",
                "backup",
                "inst",
                "app",
                FAILED,
                "2026-01-01T00:00:00Z",
            ),
        );
        run_cleanup(&mut rhai).unwrap();
        assert!(
            deleted(&state).is_empty(),
            "owner {owner:?} : rien ne doit être supprimé"
        );
    }

    // Pod inexistant : le get lève, l'erreur est avalée après un warning.
    let (mut rhai, state, warns, _infos, _cmds) = cleanup_script("backup-absent");
    seed(
        &state,
        "Job",
        job(
            "backup-old",
            "backup",
            "inst",
            "app",
            FAILED,
            "2026-01-01T00:00:00Z",
        ),
    );
    run_cleanup(&mut rhai).unwrap();
    assert!(deleted(&state).is_empty(), "le Job ne doit pas être supprimé");
    assert!(
        !warns.lock().unwrap().is_empty(),
        "une erreur avalée doit tracer un warning"
    );
}

// Done when: les deux lanes appellent le nettoyage (backup.rhai de service et tenant),
// y compris sur la sortie rapide par `backup.sh` réussi (backup.sdd des deux lanes).
#[test]
fn les_deux_lanes_appellent_le_nettoyage() {
    for lane in ["service", "tenant"] {
        for backup_sh in [false, true] {
            let base = env!("CARGO_MANIFEST_DIR");
            let mut rhai = Script::new_mock(
                vec![format!("{base}/scripts/{lane}"), format!("{base}/scripts/lib")],
                vec![],
                vec![],
                Arc::default(),
            );
            let state = Arc::new(Mutex::new(FakeState::default()));
            fake_k8s(&mut rhai, &state);
            let warns = Recorded::default();
            let infos = Recorded::default();
            let cmds = Recorded::default();
            fake_host(
                &mut rhai,
                &[("POD_NAME", "backup-cur"), ("NAMESPACE", "ns")],
                warns.clone(),
                infos.clone(),
                cmds,
                backup_sh,
            );
            with_current_pod(&state, "backup-cur", "backup-cur", "2026-01-02T00:00:00Z", &[(
                "Job",
                job(
                    "backup-old",
                    "backup",
                    "inst",
                    "app",
                    FAILED,
                    "2026-01-01T00:00:00Z",
                ),
            )]);
            let _ = rhai
                .eval(r#"import "backup" as b; b::run(#{ package_dir: "/nonexistent" });"#)
                .unwrap_or_else(|e| panic!("lane {lane} : backup doit réussir : {e}"));
            assert_eq!(
                deleted(&state),
                ["Job backup-old"],
                "lane {lane} (backup.sh={backup_sh}) : le nettoyage doit tourner après le succès"
            );
        }
    }
}
