//! `agent package test` refuse les clés inconnues des `Test` et `TestSet` (#384,
//! [vyniltestset.sdd](../src/testing/vyniltestset.sdd), Scenario « clés inconnues refusées »).

use std::{fs, path::Path, process::Command};

const PACKAGE: &str = "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: demo\n  category: core\n  description: demo\n  type: tenant\n  features: []\nrequirements: []\n";
const TEST: &str = "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Test\nmetadata:\n  name: default\ninstance:\n  name: demo\n  namespace: app\n";
const TEST_SET: &str = "apiVersion: vinyl.solidite.fr/v1beta1\nkind: TestSet\nmetadata:\n  name: shared\n";
const ASSERT: &str = "asserts:\n- name: a\n  matcher: all\n  selector:\n    kind: Deployment\n";

/// Lance `agent package test` sur un package ne contenant que `document` et rend
/// `(succès, sortie)`.
fn package_test(document: &str) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("package.yaml"), PACKAGE).unwrap();
    fs::create_dir(dir.path().join("tests")).unwrap();
    fs::write(dir.path().join("tests/faulty.yaml"), document).unwrap();
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(env!("CARGO_BIN_EXE_agent"))
        .args(["package", "test", "-p"])
        .arg(dir.path())
        .arg("-s")
        .arg(base.join("scripts"))
        .arg("-t")
        .arg(base.join("templates"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

#[test]
fn unknown_keys_are_rejected_with_file_and_key() {
    for (document, key) in [
        (format!("{TEST}assertions: []\n"), "assertions"),
        (format!("{TEST}testsets: []\n"), "testsets"),
        (format!("{TEST}{ASSERT}  valeur: 1\n"), "valeur"),
        (format!("{TEST}{ASSERT}    nom: x\n"), "nom"),
        (format!("{TEST}  option: {{}}\n"), "option"),
        (format!("{TEST}mocks:\n  kubernets: []\n"), "kubernets"),
        (format!("{TEST_SET}mock: {{}}\n"), "mock"),
        (
            format!("{TEST_SET}variables:\n  v:\n    type: string\n    defaut: x\n"),
            "defaut",
        ),
    ] {
        let (success, output) = package_test(&document);
        assert!(!success, "`{key}` accepté :\n{document}\n{output}");
        assert!(
            output.contains("faulty.yaml") && output.contains(&format!("unknown field `{key}`")),
            "`{key}` : fichier ou clé absents du message : {output}"
        );
    }
}
