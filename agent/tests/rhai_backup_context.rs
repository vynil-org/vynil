//! `agent/scripts/lib/backup_context.rhai` : métadonnées de pod venues de la clé `backup`
//! d'`agent.yaml` (#366), avec un `host` natif simulé.

use common::rhaihandler::{Module, Script};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const EXPIRE: &str = "mayfly.cloud.namecheap.com/expire";
const EVICT: &str = "cluster-autoscaler.kubernetes.io/safe-to-evict-local-volumes";

/// Exécute `backup_context::run` sur un contexte de package `service` dont `cluster.backup`
/// vaut `backup` et `extra` vaut `extra` (expressions rhai). Rend
/// `[pod_annotations, pod_labels]` ou l'erreur levée, et les warns enregistrés.
fn run(backup: Option<&str>, extra: &str, tenant: Option<&str>) -> (Result<Value, String>, Vec<String>) {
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
        let instance = #{{ status: #{{ vitals: [] }} }};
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
