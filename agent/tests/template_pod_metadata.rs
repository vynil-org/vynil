//! Métadonnées de pod supplémentaires (`pod_annotations`, `pod_labels`, #366) des partials
//! `agent/templates/backup.yaml.hbs` et `restore.yaml.hbs`, rendus par leurs hôtes
//! `cronbackup.yaml.hbs`, `manualbackup.yaml.hbs` et `init_job.yaml.hbs`.

use common::handlebarshandler::HandleBars;
use serde_json::json;

const ROLE_KEY: &str = "vault.security.banzaicloud.io/vault-role";

/// Carte de lane minimale, avec les métadonnées supplémentaires du scénario.
fn lane_ctx() -> serde_json::Value {
    json!({
        "has_files": false, "files": [],
        "instance": {"appslug": "acme", "namespace": "ns", "selector": {"app.kubernetes.io/name": "acme"}, "package": {"type": "tenant"}},
        "cluster": {"vynil_namespace": "vynil-system"},
        "schedule": "0 1 * * *",
        "agent_image": "img:1", "envs": [], "envs_from": [], "volumes": [], "mounts": [],
        "service_account": "acme-backup", "backup_affinity": false,
        "pod_annotations": {
            ROLE_KEY: "acme: \"admin\"",
            "example.com/flag": "true",
        },
        "pod_labels": {"team": "ops", "example.com/tier": "1"},
    })
}

/// Rend l'hôte `host` et rend le pod template du Job ou du `CronJob` produit.
fn pod_template(host: &str) -> serde_yaml::Value {
    let mut hbs = HandleBars::new();
    hbs.register_partial_dir(format!("{}/templates", env!("CARGO_MANIFEST_DIR")).into())
        .unwrap();
    let out = hbs.render(host, &lane_ctx()).unwrap();
    let docs: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(&out)
        .map(|d| serde::Deserialize::deserialize(d).unwrap())
        .collect();
    let workload = docs
        .iter()
        .find(|doc| matches!(doc["kind"].as_str(), Some("Job" | "CronJob")))
        .expect("les documents rendus doivent contenir un Job ou un CronJob");
    if workload["kind"].as_str() == Some("CronJob") {
        workload["spec"]["jobTemplate"]["spec"]["template"].clone()
    } else {
        workload["spec"]["template"].clone()
    }
}

/// Le pod porte les entrées supplémentaires, en chaînes, avec les labels de sélection.
fn check_extra_metadata(host: &str, component: &str, pod: &serde_yaml::Value) {
    let annotations = &pod["metadata"]["annotations"];
    let labels = &pod["metadata"]["labels"];
    for (map, key, value) in [
        (annotations, ROLE_KEY, "acme: \"admin\""),
        (annotations, "example.com/flag", "true"),
        (annotations, "mayfly.cloud.namecheap.com/expire", "120h"),
        (labels, "team", "ops"),
        (labels, "example.com/tier", "1"),
        (labels, "app.kubernetes.io/name", "acme"),
        (labels, "app.kubernetes.io/component", component),
    ] {
        assert_eq!(
            map[key].as_str(),
            Some(value),
            "hôte {host} : `{key}` attendu à `{value}` : {pod:?}"
        );
    }
}

// Scenario: métadonnées de pod supplémentaires (backup.yaml.hbs.sdd)
#[test]
fn les_pods_de_backup_portent_les_metadonnees_supplementaires() {
    for host in ["{{> cronbackup.yaml }}", "{{> manualbackup.yaml }}"] {
        let pod = pod_template(host);
        check_extra_metadata(host, "backup", &pod);
        assert_eq!(
            pod["metadata"]["annotations"]["cluster-autoscaler.kubernetes.io/safe-to-evict-local-volumes"]
                .as_str(),
            Some("empty-dir"),
            "hôte {host} : l'annotation figée doit rester : {pod:?}"
        );
    }
}

// Scenario: métadonnées de pod supplémentaires (restore.yaml.hbs.sdd)
#[test]
fn le_pod_de_restore_porte_les_metadonnees_supplementaires() {
    let host = "{{> init_job.yaml }}";
    check_extra_metadata(host, "restore", &pod_template(host));
}

// Scenario: setgid conservé à la restauration (restore.yaml.hbs.sdd)
#[test]
fn le_conteneur_de_restore_conserve_le_setgid() {
    let pod = pod_template("{{> init_job.yaml }}");
    let add = pod["spec"]["containers"][0]["securityContext"]["capabilities"]["add"]
        .as_sequence()
        .expect("capabilities.add");
    assert!(add.iter().any(|c| c.as_str() == Some("FSETID")), "{add:?}");
}
