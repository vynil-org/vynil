//! Verrou de rendu du partial `cronbackup.yaml` : `agent/templates/cronbackup.yaml.hbs`
//! (issue #336). Rendu Handlebars sur un contexte fixture complet, décodage YAML
//! multi-documents, assertions sur le `CronJob` rendu.

use common::handlebarshandler::HandleBars;
use serde_json::json;

// Scenario: une seule tentative de rattrapage par nuit (cronbackup.yaml.hbs.sdd, #336)
#[test]
fn une_seule_tentative_de_rattrapage_par_nuit() {
    let mut hbs = HandleBars::new();
    hbs.register_partial_dir(format!("{}/templates", env!("CARGO_MANIFEST_DIR")).into())
        .unwrap();
    let ctx = json!({
        "has_files": false, "files": [],
        "instance": {"appslug": "acme", "namespace": "ns", "selector": {"app.kubernetes.io/name": "acme"}, "package": {"type": "tenant"}},
        "cluster": {"vynil_namespace": "vynil-system"},
        "schedule": "0 1 * * *",
        "agent_image": "img:1", "envs": [], "envs_from": [], "volumes": [], "mounts": [],
        "service_account": "acme-backup", "backup_affinity": false,
    });
    let out = hbs.render("{{> cronbackup.yaml }}", &ctx).unwrap();
    let docs: Vec<serde_yaml::Value> = serde_yaml::Deserializer::from_str(&out)
        .map(|d| serde::Deserialize::deserialize(d).unwrap())
        .collect();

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
