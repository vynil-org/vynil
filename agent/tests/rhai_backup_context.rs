//! `agent/scripts/lib/backup_context.rhai` : métadonnées de pod venues de la clé `backup`
//! d'`agent.yaml` (#366), avec un `host` natif simulé, puis les noms d'env des moteurs de
//! base de données (#368) sur un cluster mocké.

use common::rhaihandler::{Module, Script};
use rhai::Dynamic;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const EXPIRE: &str = "mayfly.cloud.namecheap.com/expire";
const EVICT: &str = "cluster-autoscaler.kubernetes.io/safe-to-evict-local-volumes";

/// Exécute `backup_context::run` sur un contexte de package `service` dont `cluster.backup`
/// vaut `backup` et `extra` vaut `extra` (expressions rhai). Rend
/// `[pod_annotations, pod_labels]` ou l'erreur levée, et les warns enregistrés.
fn run(backup: Option<&str>, extra: &str, tenant: Option<&str>) -> (Result<Value, String>, Vec<String>) {
    run_context("[]", backup, extra, tenant)
}

/// Comme [`run`] sans configuration, avec les vitals rhai `vitals`.
fn run_with_vitals(vitals: &str) -> (Result<Value, String>, Vec<String>) {
    run_context(vitals, None, "()", None)
}

fn run_context(
    vitals: &str,
    backup: Option<&str>,
    extra: &str,
    tenant: Option<&str>,
) -> (Result<Value, String>, Vec<String>) {
    let mut rhai = Script::new_mock(
        vec![format!("{}/scripts/lib", env!("CARGO_MANIFEST_DIR"))],
        vec![],
        vec![],
        Arc::default(),
    );
    let warns = Arc::new(Mutex::new(Vec::new()));
    let mut m = Module::new();
    let w = warns.clone();
    m.set_native_fn("log_warn", move |msg: &str| {
        w.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    m.set_native_fn("log_info", |_m: &str| Ok(()));
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("is_dir", |_p: &str| Ok(false));
    rhai.engine.register_static_module("host", m.into());

    let backup = backup.map_or_else(String::new, |b| format!("context.cluster.backup = {b};"));
    let tenant = tenant.map_or_else(String::new, |t| format!("context.tenant = {t};"));
    let code = format!(
        r#"import "backup_context" as bctx;
        let instance = #{{ status: #{{ vitals: {vitals} }} }};
        let context = #{{
            instance: #{{
                name: "demo", namespace: "ns", appslug: "acme", requested: "1.0.0",
                selector: #{{ "app.kubernetes.io/name": "acme" }},
                "package": #{{ name: "app", type: "service", backup_affinity: false }},
            }},
            cluster: #{{ vynil_namespace: "vynil-system" }},
            namespace: #{{ ha: false, maintenance_start_hour: "0", maintenance_start_minut: "0" }},
            agent_image: "img:1",
            package_dir: "/nonexistent",
            extra: {extra},
        }};
        {backup}
        {tenant}
        let out = bctx::run(instance, context, false);
        [out.pod_annotations, out.pod_labels]"#
    );
    let result = rhai
        .eval(&code)
        .map(|v| serde_json::to_value(&v).unwrap())
        .map_err(|e| e.to_string());
    (result, warns.lock().unwrap().clone())
}

fn metadata(backup: &str, extra: &str, tenant: Option<&str>) -> Value {
    run(Some(backup), extra, tenant).0.unwrap()
}

// Scenario: métadonnées de pod venues d'agent.yaml (backup_context.sdd)
#[test]
fn les_entrees_sont_reprises_en_chaines_sans_les_cles_reservees() {
    let backup = format!(
        r#"#{{
            podAnnotations: #{{ "a/flag": true, "a/num": 3, "{EXPIRE}": "1h", "{EVICT}": "{{{{missing}}}}" }},
            podLabels: #{{ team: "ops", "app.kubernetes.io/component": "x", "app.kubernetes.io/name": "y" }},
        }}"#
    );
    assert_eq!(
        metadata(&backup, "()", None),
        json!([{"a/flag": "true", "a/num": "3"}, {"team": "ops"}])
    );
}

// Scenario: valeurs interprétées avec le contexte de l'instance (backup_context.sdd)
#[test]
fn les_valeurs_sont_rendues_avec_le_contexte_de_l_instance() {
    let backup = r#"#{
        podAnnotations: #{
            "vault-role": "{{extra.vault_role}}",
            "vault-ca": "{{#if tenant}}{{tenant.name}}{{else}}{{instance.namespace}}{{/if}}-vault-ca",
        },
        podLabels: #{ "{{instance.appslug}}": "{{instance.appslug}}" },
    }"#;
    let extra = r#"#{ vault_role: "{{instance.name}}" }"#;
    // La clé reste littérale et le résultat n'est pas ré-interprété.
    assert_eq!(
        metadata(backup, extra, None),
        json!([
            {"vault-role": "{{instance.name}}", "vault-ca": "ns-vault-ca"},
            {"{{instance.appslug}}": "acme"},
        ])
    );
    assert_eq!(
        metadata(backup, extra, Some(r#"#{ name: "cust" }"#))[0]["vault-ca"],
        json!("cust-vault-ca")
    );
}

// Scenario: valeur rendue vide omise (backup_context.sdd)
#[test]
fn une_valeur_rendue_vide_est_omise() {
    let backup =
        r#"#{ podAnnotations: #{ "vault-role": "{{#if extra.vault_role}}{{extra.vault_role}}{{/if}}" } }"#;
    for extra in ["#{}", "()"] {
        assert_eq!(metadata(backup, extra, None), json!([{}, {}]), "extra: {extra}");
    }
}

// Scenario: variable absente sans repli (backup_context.sdd)
#[test]
fn une_variable_absente_leve_une_erreur_qui_nomme_la_section_et_la_cle() {
    for section in ["podAnnotations", "podLabels"] {
        let backup = format!(r#"#{{ {section}: #{{ "vault-addr": "{{{{extra.vault_addr}}}}" }} }}"#);
        let err = run(Some(&backup), "()", None).0.unwrap_err();
        assert!(
            err.contains(section) && err.contains("vault-addr"),
            "unexpected error: {err}"
        );
    }
}

// Scenario: aucune configuration de métadonnées de pod (backup_context.sdd)
#[test]
fn sans_configuration_les_cartes_sont_vides_et_sans_warn() {
    let (result, warns) = run(None, "()", None);
    assert_eq!(result.unwrap(), json!([{}, {}]));
    assert!(warns.is_empty(), "unexpected warns: {warns:?}");
}

// Must: une section qui n'est pas une carte est ignorée avec un warn (backup_context.sdd)
#[test]
fn une_section_qui_n_est_pas_une_carte_est_ignoree_avec_un_warn() {
    for backup in [
        r#""oops""#,
        r#"#{ podAnnotations: "oops" }"#,
        r#"#{ podLabels: ["oops"] }"#,
    ] {
        let (result, warns) = run(Some(backup), "()", None);
        assert_eq!(result.unwrap(), json!([{}, {}]), "backup: {backup}");
        assert_eq!(warns.len(), 1, "backup: {backup}, warns: {warns:?}");
    }
}

// Scenario: vital non sauvegardé signalé (backup_context.sdd)
#[test]
fn un_vital_non_sauvegarde_est_signale() {
    let (result, warns) = run_with_vitals(r#"[ #{ name: "acme-keys", kind: "StringSecret" } ]"#);
    result.unwrap();
    assert_eq!(warns.len(), 1, "warns: {warns:?}");
    assert!(
        warns[0].contains("StringSecret") && warns[0].contains("acme-keys"),
        "warn inattendu : {warns:?}"
    );
}

// ── Scenario: noms de base de données à tiret utilisables par le shell (#368) ──────────────

/// Fait passer `value` par sa forme texte dans un `Dynamic`, comme le font les mocks cluster.
fn to_dynamic(value: &Value) -> Dynamic {
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}

/// Exécute `backup_context::run` (`use_init_from` false) sur les vitals rhai `vitals` avec la
/// base mock cluster `k8s`, et rend `[envs, volumes, mounts]`. Aucun warn n'est toléré : un
/// moteur qui saute sa branche sortirait du test sur une valeur absente, pas sur la cause.
fn run_vitals(vitals: &str, k8s: Vec<Value>) -> Value {
    let mut rhai = Script::new_mock(
        vec![format!("{}/scripts/lib", env!("CARGO_MANIFEST_DIR"))],
        vec![],
        k8s.into_iter().map(|v| to_dynamic(&v)).collect(),
        Arc::default(),
    );
    let warns = Arc::new(Mutex::new(Vec::new()));
    let mut m = Module::new();
    let w = warns.clone();
    m.set_native_fn("log_warn", move |msg: &str| {
        w.lock().unwrap().push(msg.to_string());
        Ok(())
    });
    m.set_native_fn("log_info", |_m: &str| Ok(()));
    m.set_native_fn("log_debug", |_m: &str| Ok(()));
    m.set_native_fn("is_dir", |_p: &str| Ok(false));
    rhai.engine.register_static_module("host", m.into());

    let code = format!(
        r#"import "backup_context" as bctx;
        let instance = #{{ status: #{{ vitals: {vitals} }} }};
        let context = #{{
            instance: #{{
                name: "demo", namespace: "ns", appslug: "acme", requested: "1.0.0",
                selector: #{{ "app.kubernetes.io/name": "acme" }},
                "package": #{{ name: "app", type: "service", backup_affinity: false }},
            }},
            cluster: #{{ vynil_namespace: "vynil-system" }},
            namespace: #{{ ha: false, maintenance_start_hour: "0", maintenance_start_minut: "0" }},
            agent_image: "img:1",
            package_dir: "/nonexistent",
        }};
        let out = bctx::run(instance, context, false);
        [out.envs, out.volumes, out.mounts]"#
    );
    let out = rhai
        .eval(&code)
        .map(|v| serde_json::to_value(&v).unwrap())
        .unwrap();
    let warns = warns.lock().unwrap();
    assert!(warns.is_empty(), "warns inattendus : {warns:?}");
    drop(warns);
    out
}

/// L'entrée d'env nommée `name`, ou une panique qui liste les noms émis.
fn env_of<'a>(envs: &'a [Value], name: &str) -> &'a Value {
    envs.iter()
        .find(|e| e["name"] == json!(name))
        .unwrap_or_else(|| panic!("env {name} absent, émis : {:?}", env_names(envs)))
}

fn env_names(envs: &[Value]) -> Vec<String> {
    envs.iter()
        .filter_map(|e| e["name"].as_str().map(str::to_string))
        .collect()
}

// Scenario: noms de base de données à tiret utilisables par le shell (backup_context.sdd)
#[test]
fn les_noms_de_base_de_donnees_a_tiret_sont_utilisables_par_le_shell() {
    let out = run_vitals(
        r#"[
            #{ name: "acme-pg-db",       kind: "Cluster" },
            #{ name: "acme-db-mariadb",  kind: "MariaDB" },
            #{ name: "acme-ndb-cluster", kind: "NdbCluster" },
            #{ name: "acme-mongo.db",    kind: "MongoDBCommunity" },
            #{ name: "acme-my-secret",   kind: "Secret" },
        ]"#,
        vec![
            json!({
                "kind": "Secret",
                "metadata": { "name": "acme-pg-db-superuser", "namespace": "ns" },
            }),
            json!({
                "kind": "MariaDB",
                "metadata": { "name": "acme-db-mariadb", "namespace": "ns" },
                "spec": { "rootPasswordSecretKeyRef": { "name": "acme-db-mariadb-root" } },
            }),
            json!({
                "kind": "NdbCluster",
                "metadata": { "name": "acme-ndb-cluster", "namespace": "ns" },
                "spec": { "mysqlNode": { "rootPasswordSecretName": "acme-ndb-root" } },
            }),
            json!({
                "kind": "MongoDBCommunity",
                "metadata": { "name": "acme-mongo.db", "namespace": "ns" },
                "spec": { "users": [ { "connectionStringSecretName": "acme-mongo-conn" } ] },
            }),
        ],
    );
    let envs = out[0].as_array().unwrap();

    // Les listes citent la forme à `_`.
    for (name, expected) in [
        ("PG_LIST", "pg_db"),
        ("MYSQL_LIST", "db_mariadb ndb_cluster"),
        ("MONGO_LIST", "mongo_db"),
    ] {
        assert_eq!(env_of(envs, name)["value"], json!(expected), "{name}");
    }

    // Quatre moteurs : les envs de base portent le préfixe à `_` et aucun `-` ni `.`.
    for prefix in ["pg_db", "db_mariadb", "ndb_cluster", "mongo_db"] {
        for suffix in ["host", "username", "password", "dbname"] {
            let name = format!("{prefix}_{suffix}");
            assert!(
                env_names(envs).contains(&name),
                "{name} absent : {:?}",
                env_names(envs)
            );
        }
    }
    let names = env_names(envs);
    // Aucun nom d'env de base ne contient `-` ni `.` ; seul le Secret garde son tiret.
    for name in names
        .iter()
        .filter(|n| !n.starts_with("secret_") && **n != "SECRET_LIST")
    {
        assert!(
            !name.contains('-') && !name.contains('.'),
            "nom d'env de base non shell-safe : {name}"
        );
    }

    // Les valeurs gardent le nom brut du vital.
    assert_valeurs_au_nom_brut(envs);
    // Le Secret, lui, garde son nom sanitizé à tiret partout.
    assert_secret_conserve_son_tiret(&out);
}

/// Chaque valeur d'env de moteur cite le nom brut du vital, pas sa forme shell-safe.
fn assert_valeurs_au_nom_brut(envs: &[Value]) {
    assert_eq!(
        env_of(envs, "pg_db_host")["valueFrom"]["secretKeyRef"],
        json!({ "name": "acme-pg-db-superuser", "key": "host" })
    );
    assert_eq!(env_of(envs, "db_mariadb_username")["value"], json!("root"));
    assert_eq!(
        env_of(envs, "db_mariadb_password")["valueFrom"]["secretKeyRef"],
        json!({ "name": "acme-db-mariadb-root", "key": "password" })
    );
    assert_eq!(
        env_of(envs, "db_mariadb_host")["value"],
        json!("acme-db-mariadb.ns.svc")
    );
    assert_eq!(
        env_of(envs, "ndb_cluster_host")["value"],
        json!("acme-ndb-cluster-mysqld.ns.svc")
    );
    assert_eq!(
        env_of(envs, "ndb_cluster_password")["valueFrom"]["secretKeyRef"],
        json!({ "name": "acme-ndb-root", "key": "password" })
    );
    assert_eq!(
        env_of(envs, "mongo_db_host")["value"],
        json!("acme-mongo.db-svc.ns.svc")
    );
    assert_eq!(
        env_of(envs, "mongo_db_replicaset")["value"],
        json!("acme-mongo.db")
    );
    assert_eq!(
        env_of(envs, "mongo_db_username")["valueFrom"]["secretKeyRef"],
        json!({ "name": "acme-mongo-conn", "key": "username" })
    );
}

/// Le vital Secret n'est pas un moteur de base : env, liste, volume et mount gardent le tiret.
fn assert_secret_conserve_son_tiret(out: &Value) {
    let envs = out[0].as_array().unwrap();
    assert_eq!(
        env_of(envs, "secret_my-secret_target")["value"],
        json!("acme-my-secret")
    );
    assert_eq!(env_of(envs, "SECRET_LIST")["value"], json!("my-secret"));
    let volumes = out[1].as_array().unwrap();
    let mounts = out[2].as_array().unwrap();
    assert!(
        volumes
            .iter()
            .any(|v| v["name"] == json!("my-secret") && v["secret"]["secretName"] == json!("acme-my-secret")),
        "volume du Secret absent : {volumes:?}"
    );
    assert!(
        mounts
            .iter()
            .any(|m| m["name"] == json!("my-secret") && m["mountPath"] == json!("/secrets/my-secret")),
        "mount du Secret absent : {mounts:?}"
    );
}
