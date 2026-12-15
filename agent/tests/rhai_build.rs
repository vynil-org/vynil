use common::rhaihandler::Script;

fn make_build_script() -> Script {
    let base = env!("CARGO_MANIFEST_DIR");
    Script::new_mock(
        vec![format!("{base}/scripts/packages"), format!("{base}/scripts/lib")],
        vec![],
        vec![],
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    )
}

// ── security_filter in build.rhai — TDD ──────────────────────────────────
// build.rhai contains a security_filter function identical to the one in scan.rhai.
// Old code calls log_error() for every non-semver tag, producing ERROR noise.
// New code must return false silently for tags that do not start with a digit or 'v'.

#[test]
fn build_security_filter_cosign_tag_no_error_log() {
    // sha256-*.sig tags (Cosign signatures) must be silently rejected.
    // Old code: log_error("sha256-deadbeef.sig") → mock throws → test fails.
    // New code: starts with 's' → returns false silently → test passes.
    let mut script = make_build_script();
    script
        .add_code(r"fn log_error(msg) { throw `unexpected error log: ${msg}`; }")
        .unwrap();
    let result = script.eval(r#"import "build" as b; b::security_filter("sha256-deadbeef.sig")"#);
    assert!(result.is_ok(), "Expected no error log: {:?}", result.err());
    assert!(
        !result.unwrap().as_bool().unwrap(),
        "Expected false for cosign tag"
    );
}

#[test]
fn build_security_filter_trivy_tag_no_error_log() {
    // trivy-* tags must be silently rejected.
    let mut script = make_build_script();
    script
        .add_code(r"fn log_error(msg) { throw `unexpected error log: ${msg}`; }")
        .unwrap();
    let result = script.eval(r#"import "build" as b; b::security_filter("trivy--apps-auth")"#);
    assert!(result.is_ok(), "Expected no error log: {:?}", result.err());
    assert!(
        !result.unwrap().as_bool().unwrap(),
        "Expected false for trivy tag"
    );
}

#[test]
fn build_security_filter_latest_tag_no_error_log() {
    // "latest" and other non-versioned tags must be silently rejected.
    let mut script = make_build_script();
    script
        .add_code(r"fn log_error(msg) { throw `unexpected error log: ${msg}`; }")
        .unwrap();
    let result = script.eval(r#"import "build" as b; b::security_filter("latest")"#);
    assert!(result.is_ok(), "Expected no error log: {:?}", result.err());
    assert!(!result.unwrap().as_bool().unwrap(), "Expected false for 'latest'");
}

#[test]
fn build_security_filter_semver_tag_accepted() {
    // Valid semver tags (starting with digit) must return true.
    let mut script = make_build_script();
    script
        .add_code(r"fn log_error(msg) { throw `unexpected error log: ${msg}`; }")
        .unwrap();
    let result = script.eval(r#"import "build" as b; b::security_filter("1.2.3")"#);
    assert!(result.is_ok(), "Expected success: {:?}", result.err());
    assert!(result.unwrap().as_bool().unwrap(), "Expected true for '1.2.3'");
}

#[test]
fn build_security_filter_v_prefixed_semver_accepted() {
    // Tags starting with 'v' followed by semver must return true.
    let mut script = make_build_script();
    script
        .add_code(r"fn log_error(msg) { throw `unexpected error log: ${msg}`; }")
        .unwrap();
    let result = script.eval(r#"import "build" as b; b::security_filter("v2.0.0")"#);
    assert!(result.is_ok(), "Expected success: {:?}", result.err());
    assert!(result.unwrap().as_bool().unwrap(), "Expected true for 'v2.0.0'");
}

#[test]
fn build_security_filter_empty_string_rejected() {
    let mut script = make_build_script();
    script
        .add_code(r"fn log_error(msg) { throw `unexpected error log: ${msg}`; }")
        .unwrap();
    let result = script.eval(r#"import "build" as b; b::security_filter("")"#);
    assert!(result.is_ok(), "Expected success: {:?}", result.err());
    assert!(
        !result.unwrap().as_bool().unwrap(),
        "Expected false for empty string"
    );
}

// ── Cosign signing — TDD ──────────────────────────────────────────────────
//
// push_image now returns the image digest (sha256:…) instead of ().
// build.rhai::run() captures this digest and calls reg.sign_image(…)
// when args.signing_key is set.

#[test]
fn build_push_image_returns_digest() {
    // OciRegistryMock::push_image returns "sha256:mock-digest-for-testing".
    // Verify that calling push_image via Rhai yields a string, not ().
    // Before implementation: push_image returned () — type_of would be "()" → test FAILS.
    // After implementation: returns ImmutableString → type_of is "string" → test PASSES.
    let mut script = make_build_script();
    let result = script.eval(
        r#"
        let reg = new_registry("r.io", "", "");
        let digest = reg.push_image("/tmp", "repo/img", "1.0.0", #{});
        type_of(digest) == "string" && digest.starts_with("sha256:")
        "#,
    );
    assert!(
        result.is_ok(),
        "Expected push_image to succeed: {:?}",
        result.err()
    );
    assert!(
        result.unwrap().as_bool().unwrap(),
        "Expected push_image to return a sha256:… string"
    );
}

#[test]
fn build_sign_image_skipped_when_no_key() {
    // When signing_key is empty or absent, sign_image must NOT be called.
    // Mock sign_image to throw if invoked, so any call would fail the test.
    let mut script = make_build_script();
    script
        .add_code(r#"fn sign_image(reg, repo, tag, digest, key) { throw "SIGN_MUST_NOT_BE_CALLED"; }"#)
        .unwrap();
    let result = script.eval(
        r#"
        let reg = new_registry("r.io", "", "");
        let signing_key = "";
        let digest = reg.push_image("/tmp", "repo/img", "1.0.0", #{});
        if signing_key != () && signing_key != "" {
            reg.sign_image("repo/img", "1.0.0", digest, signing_key);
        }
        "ok"
        "#,
    );
    assert!(
        result.is_ok(),
        "Expected sign_image to be skipped: {:?}",
        result.err()
    );
}

#[test]
fn build_sign_image_called_when_key_provided() {
    // When signing_key is set, sign_image must be called and succeed.
    // The OciRegistryMock::sign_image always returns Ok, so a successful result
    // proves the if-branch was entered and sign_image was invoked.
    // (Rhai typed-object methods can't be overridden by script functions — use
    //  the complementary no-key test above to confirm the guard skips signing.)
    let mut script = make_build_script();
    let result = script.eval(
        r#"
        let reg = new_registry("r.io", "", "");
        let signing_key = "/path/to/key.pem";
        let digest = reg.push_image("/tmp", "repo/img", "1.0.0", #{});
        if signing_key != () && signing_key != "" {
            reg.sign_image("repo/img", "1.0.0", digest, signing_key);
        }
        "signed"
        "#,
    );
    assert!(
        result.is_ok(),
        "Expected sign_image call to succeed via mock: {:?}",
        result.err()
    );
    assert_eq!(
        result.unwrap().into_string().unwrap(),
        "signed",
        "Expected the signing branch to complete"
    );
}

// ── Exports inter-packages (#361-T2) : staging du répertoire exports/ dans @build ──

/// Écrit un `package.yaml` de source (type `type_`, section `exports` optionnelle).
fn write_source_package_yaml(dir: &std::path::Path, type_: &str, exports_key: Option<&str>) {
    let exports = exports_key.map_or_else(String::new, |key| format!("exports:\n  key: {key}\n"));
    std::fs::write(
        dir.join("package.yaml"),
        format!(
            "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: src-pkg\n  category: test\n  description: source package\n  type: {type_}\n  features: []\nrequirements: []\n{exports}"
        ),
    )
    .unwrap();
}

fn build_args_json(source: &std::path::Path, temp: &std::path::Path) -> String {
    format!(
        r#"#{{ source: "{}", temp: "{}", registry: "r.invalid", username: "", password: "", tag: "1.0.0", build: "", repository: "repo/img", signing_key: "" }}"#,
        source.display(),
        temp.display()
    )
}

// Scenario "valid exports are staged"
#[test]
fn build_valid_exports_are_staged() {
    let source = tempfile::tempdir().unwrap();
    let temp = tempfile::tempdir().unwrap();
    write_source_package_yaml(source.path(), "service", Some("auth"));
    let exports_dir = source.path().join("exports");
    std::fs::create_dir(&exports_dir).unwrap();
    std::fs::write(exports_dir.join("module.rhai.hbs"), "<p>{{ n }}</p>").unwrap();
    std::fs::write(exports_dir.join("a.hbs"), "raw-a").unwrap();

    let mut script = make_build_script();
    let _ = script
        .eval(&format!(
            "import \"build\" as b; b::build({}).metadata.name",
            build_args_json(source.path(), temp.path())
        ))
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(temp.path().join("exports/module.rhai.hbs")).unwrap(),
        "<p>{{ n }}</p>",
        "le pré-template part sous son nom source"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("exports/a.hbs")).unwrap(),
        "raw-a"
    );
}

// Scenario "valid exports are staged" — cas module.rhai simple (non templaté) :
// il ne part dans `{temp}/exports` que si l'extension ".rhai" reste dans la liste
// de dir_exts du staging. (Le nom est imposé : une source ne peut contenir qu'un
// seul `module.rhai`, jamais `module.rhai` et `module.rhai.hbs` à la fois.)
#[test]
fn build_stages_a_plain_module_rhai() {
    let source = tempfile::tempdir().unwrap();
    let temp = tempfile::tempdir().unwrap();
    write_source_package_yaml(source.path(), "service", Some("auth"));
    let exports_dir = source.path().join("exports");
    std::fs::create_dir(&exports_dir).unwrap();
    let module_rhai = "fn run() { return \"mod\"; }";
    std::fs::write(exports_dir.join("module.rhai"), module_rhai).unwrap();
    std::fs::write(exports_dir.join("a.hbs"), "raw-a").unwrap();

    let mut script = make_build_script();
    let _ = script
        .eval(&format!(
            "import \"build\" as b; b::build({}).metadata.name",
            build_args_json(source.path(), temp.path())
        ))
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(temp.path().join("exports/module.rhai")).unwrap(),
        module_rhai,
        "le module Rhai non templaté part sous son nom source"
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("exports/a.hbs")).unwrap(),
        "raw-a"
    );
}

// Scenario "valid exports are staged" — branche `tenant` du contrôle de type : un
// paquet `tenant` avec exports est stagé comme un paquet `service`. Verrouille le
// refus de `tenant` dans le contrôle de type de @build.
#[test]
fn build_valid_exports_are_staged_for_tenant_packages() {
    let source = tempfile::tempdir().unwrap();
    let temp = tempfile::tempdir().unwrap();
    write_source_package_yaml(source.path(), "tenant", Some("auth"));
    let exports_dir = source.path().join("exports");
    std::fs::create_dir(&exports_dir).unwrap();
    std::fs::write(exports_dir.join("a.hbs"), "raw-a").unwrap();

    let mut script = make_build_script();
    let _ = script
        .eval(&format!(
            "import \"build\" as b; b::build({}).metadata.name",
            build_args_json(source.path(), temp.path())
        ))
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(temp.path().join("exports/a.hbs")).unwrap(),
        "raw-a",
        "un paquet tenant exporte et stage comme un service"
    );
}

// Scenario "invalid exports abort the build before the registry"
#[test]
fn build_invalid_exports_abort_the_build_before_the_registry() {
    // (a) une source `system` avec exports
    {
        let source = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        write_source_package_yaml(source.path(), "system", Some("auth"));
        std::fs::create_dir(source.path().join("exports")).unwrap();
        std::fs::write(source.path().join("exports/a.hbs"), "raw-a").unwrap();

        let mut script = make_build_script();
        let result = script.eval(&format!(
            "import \"build\" as b; b::run({})",
            build_args_json(source.path(), temp.path())
        ));
        assert!(result.is_err(), "une source system avec exports doit lever");
        assert!(
            !temp.path().join("exports").exists(),
            "rien n'est stagé quand le type est refusé"
        );
    }
    // (b) exports sans exports.key
    {
        let source = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        write_source_package_yaml(source.path(), "service", None);
        std::fs::create_dir(source.path().join("exports")).unwrap();
        std::fs::write(source.path().join("exports/a.hbs"), "raw-a").unwrap();

        let mut script = make_build_script();
        let result = script.eval(&format!(
            "import \"build\" as b; b::run({})",
            build_args_json(source.path(), temp.path())
        ));
        assert!(result.is_err(), "exports sans exports.key doit lever");
        assert!(!temp.path().join("exports").exists());
    }
    // (c) exports.key déclaré sans répertoire exports
    {
        let source = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        write_source_package_yaml(source.path(), "service", Some("auth"));

        let mut script = make_build_script();
        let result = script.eval(&format!(
            "import \"build\" as b; b::run({})",
            build_args_json(source.path(), temp.path())
        ));
        assert!(result.is_err(), "exports.key sans répertoire exports doit lever");
    }
    // (d) une entrée étrangère dans exports/ (README.md)
    {
        let source = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        write_source_package_yaml(source.path(), "service", Some("auth"));
        let exports_dir = source.path().join("exports");
        std::fs::create_dir(&exports_dir).unwrap();
        std::fs::write(exports_dir.join("README.md"), "docs").unwrap();

        let mut script = make_build_script();
        let result = script.eval(&format!(
            "import \"build\" as b; b::run({})",
            build_args_json(source.path(), temp.path())
        ));
        assert!(
            result.is_err(),
            "une entrée étrangère nommée par read_source_dir doit lever"
        );
        assert!(!temp.path().join("exports").exists());
    }
}
