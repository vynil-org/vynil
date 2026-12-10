//! Verrou de rendu des partials de backup : `agent/templates/backup.yaml.hbs` injecté
//! dans les hôtes `cronbackup.yaml.hbs` et `manualbackup.yaml.hbs` (issues #336 et #358).
//! Rendu Handlebars sur un contexte fixture complet, décodage YAML multi-documents,
//! assertions sur les objets rendus.

use common::handlebarshandler::HandleBars;
use serde_json::json;

/// Carte de lane `schedule_backup` complète, celle rendue par les lanes.
fn lane_ctx() -> serde_json::Value {
    json!({
        "has_files": false, "files": [],
        "instance": {"appslug": "acme", "namespace": "ns", "selector": {"app.kubernetes.io/name": "acme"}, "package": {"type": "tenant"}},
        "cluster": {"vynil_namespace": "vynil-system"},
        "schedule": "0 1 * * *",
        "agent_image": "img:1", "envs": [], "envs_from": [], "volumes": [], "mounts": [],
        "service_account": "acme-backup", "backup_affinity": false,
    })
}

/// Rend l'hôte `host` sur la carte de lane et décode la sortie en documents.
fn render_host(host: &str) -> Vec<serde_yaml::Value> {
    let mut hbs = HandleBars::new();
    hbs.register_partial_dir(format!("{}/templates", env!("CARGO_MANIFEST_DIR")).into())
        .unwrap();
    let out = hbs.render(host, &lane_ctx()).unwrap();
    serde_yaml::Deserializer::from_str(&out)
        .map(|d| serde::Deserialize::deserialize(d).unwrap())
        .collect()
}

// Scenario: une seule tentative de rattrapage par nuit (cronbackup.yaml.hbs.sdd, #336)
#[test]
fn une_seule_tentative_de_rattrapage_par_nuit() {
    let docs = render_host("{{> cronbackup.yaml }}");

    // `has_files` faux : 3 documents (ServiceAccount, RoleBinding, CronJob).
    assert_eq!(
        docs.len(),
        3,
        "attendu 3 documents sans scripts, obtenu {}: {docs:?}",
        docs.len()
    );
    let cronjob = &docs[2];
    assert_eq!(
        cronjob["kind"].as_str(),
        Some("CronJob"),
        "le 3e document doit être le CronJob : {cronjob:?}"
    );
    assert_eq!(
        cronjob["metadata"]["name"].as_str(),
        Some("acme-backups"),
        "le CronJob doit porter le nom `acme-backups` : {cronjob:?}"
    );

    let job_spec = &cronjob["spec"]["jobTemplate"]["spec"];
    assert_eq!(
        job_spec["backoffLimit"].as_u64(),
        Some(1),
        "jobTemplate.spec.backoffLimit doit valoir l'entier 1 (une seule tentative de \
         rattrapage par nuit), obtenu : {job_spec:?}",
    );
    assert!(
        job_spec.get("template").is_some(),
        "jobTemplate.spec.template doit rester présent (le Pod délégué n'est pas perdu) : \
         {job_spec:?}",
    );
}

// Scenario: le scratch du backup est déclaré évinçable au cluster-autoscaler
// (backup.yaml.hbs.sdd, #358)
#[test]
fn le_scratch_du_backup_est_declare_evincable() {
    // Hôte CronJob : annotations du pod template délégué (3e document).
    let docs = render_host("{{> cronbackup.yaml }}");
    let cronjob = &docs[2];
    assert_eq!(
        cronjob["kind"].as_str(),
        Some("CronJob"),
        "le 3e document doit être le CronJob : {cronjob:?}"
    );
    check_evictable_annotations(
        "cronbackup.yaml",
        &cronjob["spec"]["jobTemplate"]["spec"]["template"]["metadata"]["annotations"],
    );

    // Hôte Job manuel : le document Job parmi les documents rendus.
    let docs = render_host("{{> manualbackup.yaml }}");
    let job = docs
        .iter()
        .find(|doc| doc["kind"].as_str() == Some("Job"))
        .expect("les documents rendus doivent contenir le Job");
    check_evictable_annotations(
        "manualbackup.yaml",
        &job["spec"]["template"]["metadata"]["annotations"],
    );
}

/// Les annotations du pod template déclarent le scratch évinçable au
/// cluster-autoscaler, sans l'annotation globale `safe-to-evict` (Must not, #358),
/// et gardent `mayfly.cloud.namecheap.com/expire` à `120h`.
fn check_evictable_annotations(host: &str, annotations: &serde_yaml::Value) {
    assert_eq!(
        annotations["cluster-autoscaler.kubernetes.io/safe-to-evict-local-volumes"].as_str(),
        Some("empty-dir"),
        "hôte {host} : le pod template doit déclarer le volume `empty-dir` évinçable : \
         {annotations:?}",
    );
    assert!(
        annotations
            .get("cluster-autoscaler.kubernetes.io/safe-to-evict")
            .is_none(),
        "hôte {host} : l'annotation globale `safe-to-evict` ne doit pas être posée : \
         {annotations:?}",
    );
    assert_eq!(
        annotations["mayfly.cloud.namecheap.com/expire"].as_str(),
        Some("120h"),
        "hôte {host} : l'annotation `mayfly.cloud.namecheap.com/expire` doit rester à \
         `120h` : {annotations:?}",
    );
}
