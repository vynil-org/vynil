//! Tests processus du binaire `agent crdgen` (spec [crdgen.sdd](../src/crdgen.sdd)).
//!
//! Couvre deux Scenarios de la spec :
//! - « category et package immuables » : dans les trois CRD d'instance,
//!   `spec.category` et `spec.package` portent la règle CEL `self == oldSelf` avec leur
//!   message, `spec.jukebox` n'en porte aucune, et le document `JukeBox` n'est pas concerné ;
//! - « le manifest livré suit le générateur » : `box/vynil/crds/crd.yaml` et
//!   `deploy/crd/crd.yaml` sont identiques à la sortie de `agent crdgen`.

use serde_json::Value;
use std::{fs, path::Path, process::Command};

const EXPECTED_NAMES: [&str; 4] = [
    "jukeboxes.vynil.solidite.fr",
    "tenantinstances.vynil.solidite.fr",
    "serviceinstances.vynil.solidite.fr",
    "systeminstances.vynil.solidite.fr",
];

/// Lance `agent crdgen` et rend son stdout, en exigeant la sortie `0` et un stderr vide.
fn crdgen_stdout() -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_agent"))
        .arg("crdgen")
        .output()
        .expect("impossible de lancer agent crdgen");
    assert!(
        out.status.success(),
        "agent crdgen a quitté avec {:?} : {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "agent crdgen a écrit sur stderr : {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("stdout invalide en UTF-8")
}

fn parse_document(body: &str) -> Value {
    serde_yaml::from_str(body).unwrap_or_else(|e| panic!("document illisible : {e}\n---\n{body}"))
}

/// Découpe le flux en `(corps brut, document parsé)` par ligne séparatrice `---` :
/// le flux démarre par un séparateur, en porte exactement quatre, sans séparateur final.
fn documents(stdout: &str) -> Vec<(String, Value)> {
    let mut docs: Vec<(String, Value)> = Vec::new();
    let mut body = String::new();
    let mut in_doc = false;
    for line in stdout.lines() {
        if line == "---" {
            if in_doc {
                let doc = parse_document(&body);
                docs.push((std::mem::take(&mut body), doc));
            }
            in_doc = true;
        } else if in_doc {
            body.push_str(line);
            body.push('\n');
        }
    }
    if in_doc && !body.is_empty() {
        let doc = parse_document(&body);
        docs.push((body, doc));
    }
    docs
}

/// `spec.versions[0].schema.openAPIV3Schema.properties.spec.properties` d'un document CRD.
fn instance_spec_properties(doc: &Value) -> Option<&Value> {
    doc.get("spec")?
        .get("versions")?
        .get(0)?
        .get("schema")?
        .get("openAPIV3Schema")?
        .get("properties")?
        .get("spec")?
        .get("properties")
}

#[test]
fn category_and_package_are_immutable_on_instances() {
    let docs = documents(&crdgen_stdout());
    assert_eq!(docs.len(), 4, "le flux doit porter exactement quatre documents");

    let names: Vec<&str> = docs
        .iter()
        .map(|(_, doc)| doc["metadata"]["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, EXPECTED_NAMES, "ordre des documents CRD");

    // Le document JukeBox n'est pas concerné par le patch d'immutabilité.
    let jukebox_body = &docs.first().unwrap_or_else(|| panic!("aucun document JukeBox")).0;
    assert!(
        !jukebox_body.contains("x-kubernetes-validations"),
        "le document JukeBox ne doit porter aucune x-kubernetes-validations"
    );

    for (_, doc) in docs.iter().skip(1) {
        let name = doc["metadata"]["name"].as_str().unwrap_or_default();
        let props = instance_spec_properties(doc)
            .unwrap_or_else(|| panic!("{name} : chaîne spec.properties introuvable"));
        for field in ["category", "package"] {
            let validations = props[field]
                .get("x-kubernetes-validations")
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("{name} : spec.{field} sans x-kubernetes-validations"));
            assert_eq!(
                validations.len(),
                1,
                "{name} : spec.{field} doit porter une seule règle de validation"
            );
            let rule = validations
                .first()
                .unwrap_or_else(|| panic!("{name} : règle vide sur spec.{field}"));
            assert_eq!(
                rule.get("rule").and_then(Value::as_str),
                Some("self == oldSelf"),
                "{name} : spec.{field} doit porter la règle self == oldSelf"
            );
            let expected = format!("spec.{field} is immutable: delete the instance and create a new one");
            assert_eq!(
                rule.get("message").and_then(Value::as_str),
                Some(expected.as_str()),
                "{name} : message de validation incorrect sur spec.{field}"
            );
        }
        // spec.jukebox reste modifiable (changement de source).
        assert!(
            props["jukebox"]
                .get("x-kubernetes-validations")
                .is_none_or(Value::is_null),
            "{name} : spec.jukebox doit rester modifiable"
        );
    }
}

#[test]
fn delivered_manifests_match_generator_output() {
    let stdout = crdgen_stdout();
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for manifest in ["box/vynil/crds/crd.yaml", "deploy/crd/crd.yaml"] {
        let path = repo_root.join(manifest);
        let delivered = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("lecture impossible de {}: {e}", path.display()));
        assert_eq!(
            delivered,
            stdout,
            "{} diffère de la sortie de `agent crdgen` — régénérer via `make generate-crd`, \
             ne jamais éditer à la main",
            path.display()
        );
    }
}
