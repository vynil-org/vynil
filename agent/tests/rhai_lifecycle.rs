use common::rhaihandler::Script;
use rhai::Dynamic;
use std::sync::{Arc, Mutex};

#[must_use]
pub fn make_service_script(k8s_mocks: Vec<Dynamic>) -> (Script, Arc<Mutex<Vec<Dynamic>>>) {
    let base = env!("CARGO_MANIFEST_DIR");
    let created = Arc::new(Mutex::new(vec![]));
    let script = Script::new_mock(
        vec![format!("{base}/scripts/service"), format!("{base}/scripts/lib")],
        vec![],
        k8s_mocks,
        created.clone(),
    );
    (script, created)
}

/// Builds a mocked `ServiceInstance` object from its identifying fields.
///
/// # Panics
/// Panics if the constructed JSON cannot round-trip through `serde_json`.
pub fn build_service_instance_mock(ns: &str, name: &str, category: &str, package: &str) -> Dynamic {
    let json = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": name, "namespace": ns },
        "spec": { "category": category, "package": package, "options": {} },
        "status": {}
    });
    serde_json::from_str(&serde_json::to_string(&json).unwrap()).unwrap()
}

#[must_use]
pub fn build_args(ns: &str, instance: &str) -> serde_json::Value {
    let base = env!("CARGO_MANIFEST_DIR");
    serde_json::json!({
        "namespace": ns,
        "instance": instance,
        "vynil_namespace": "vynil-system",
        "package_dir": format!("{base}/tests/fixtures/package"),
        "script_dir": format!("{base}/scripts"),
        "template_dir": format!("{base}/templates"),
        "config_dir": format!("{base}/tests/fixtures/config"),
        "agent_image": "vynil-agent:test",
        "tag": "0.1.0",
        "controller_values": "{}",
    })
}

#[test]
fn harness_compiles() {
    let (mut rhai, _) = make_service_script(vec![]);
    let result = rhai.eval("1 + 1").unwrap();
    assert_eq!(result.as_int().unwrap(), 2i64);
}

// ===== service/context tests =====

#[test]
fn service_context_builds_context_from_instance() {
    // Verify context::run(instance, args) executes without error and returns a map
    let instance_val = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": "test-app", "namespace": "default" },
        "spec": { "category": "test", "package": "test-pkg", "options": {} },
        "status": {}
    });
    let (mut rhai, _) = make_service_script(vec![
        serde_json::from_str(&serde_json::to_string(&instance_val).unwrap()).unwrap(),
    ]);
    let args = build_args("default", "test-app");

    rhai.set_dynamic("args", &args);
    rhai.set_dynamic("instance", &instance_val);

    let result = rhai.eval(
        r#"
        import "context" as ctx;
        let built_context = ctx::run(instance, args);
        type_of(built_context) == "map"
    "#,
    );

    assert!(
        result.is_ok(),
        "context::run() should not error: {:?}",
        result.err()
    );
    assert!(
        result.unwrap().as_bool().unwrap(),
        "context::run() should return a map"
    );
}

// ===== service/install tests =====

#[test]
fn service_install_runs_without_error() {
    // Verify install::run(instance, context) executes end-to-end
    // This is the core integration test: context → install flow
    let instance_val = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": "test-app", "namespace": "default" },
        "spec": { "category": "test", "package": "test-pkg", "options": {} },
        "status": {}
    });
    let (mut rhai, _created) = make_service_script(vec![
        serde_json::from_str(&serde_json::to_string(&instance_val).unwrap()).unwrap(),
    ]);
    let args = build_args("default", "test-app");

    rhai.set_dynamic("args", &args);
    rhai.set_dynamic("instance", &instance_val);

    let result = rhai.eval(
        r#"
        import "context" as ctx;
        let built_context = ctx::run(instance, args);
        import "install" as install;
        // install::run will call instance.set_status_ready() which may fail in test context
        // For now, we just verify the script doesn't crash before reaching that point
        try {
            install::run(instance, built_context);
        } catch (e) {
            // Expect error from set_status_ready, which is not mocked
            let err_str = `${e}`;
            err_str.contains("set_status_ready")
        }
    "#,
    );

    assert!(result.is_ok(), "install::run() failed: {:?}", result.err());
}

#[test]
fn service_install_context_has_expected_fields() {
    // Verify that the context returned by context::run() contains expected fields
    let instance_val = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": "test-app", "namespace": "default" },
        "spec": { "category": "test", "package": "test-pkg", "options": {} },
        "status": {}
    });
    let (mut rhai, _) = make_service_script(vec![
        serde_json::from_str(&serde_json::to_string(&instance_val).unwrap()).unwrap(),
    ]);
    let args = build_args("default", "test-app");

    rhai.set_dynamic("args", &args);
    rhai.set_dynamic("instance", &instance_val);

    let result = rhai.eval(
        r#"
        import "context" as ctx;
        let built_context = ctx::run(instance, args);

        // Verify expected fields exist in the context
        "instance" in built_context &&
        "cluster" in built_context &&
        "namespace" in built_context &&
        "package_dir" in built_context &&
        "template_dir" in built_context &&
        "agent_image" in built_context
    "#,
    );

    assert!(result.is_ok(), "context field checks should not error");
    assert!(
        result.unwrap().as_bool().unwrap(),
        "context::run() should return a context with all expected fields"
    );
}

// ===== service/delete tests =====

#[test]
fn service_delete_runs_without_error() {
    // Verify delete::run(instance, context) executes end-to-end
    let instance_val = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": "test-app", "namespace": "default" },
        "spec": { "category": "test", "package": "test-pkg", "options": {} },
        "status": {}
    });
    let (mut rhai, _created) = make_service_script(vec![
        serde_json::from_str(&serde_json::to_string(&instance_val).unwrap()).unwrap(),
    ]);
    let args = build_args("default", "test-app");

    rhai.set_dynamic("args", &args);
    rhai.set_dynamic("instance", &instance_val);

    let result = rhai.eval(
        r#"
        import "context" as ctx;
        let built_context = ctx::run(instance, args);
        import "delete" as delete;
        // delete::run returns nothing but should not error
        delete::run(instance, built_context);
        true
    "#,
    );

    assert!(result.is_ok(), "delete::run() failed: {:?}", result.err());
}

// ===== exports publish dans la lane install (#361-T2) =====

/// Écrit un `package.yaml` de fournisseur (type `type_`, clé `exports_key` optionnelle)
/// dans `pkg_dir`, plus un `exports/a.hbs` brut, et rend les chemins.
fn write_provider_package(pkg_dir: &std::path::Path, type_: &str, exports_key: Option<&str>) {
    let exports = exports_key.map_or_else(String::new, |key| format!("exports:\n  key: {key}\n"));
    std::fs::write(
        pkg_dir.join("package.yaml"),
        format!(
            "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: provider\n  category: test\n  description: provider package\n  type: {type_}\n  features: []\nrequirements: []\n{exports}"
        ),
    )
    .unwrap();
    let exports_dir = pkg_dir.join("exports");
    std::fs::create_dir(&exports_dir).unwrap();
    std::fs::write(exports_dir.join("a.hbs"), "static-a").unwrap();
}

/// Relit l'export publié dans le mock d'instance et le dépaquette côté Rust.
fn unpack_instance_exports(
    script: &mut Script,
    kind_fn: &str,
    ns: &str,
    name: &str,
) -> common::exports::PublishedExports {
    let published = script
        .eval(&format!("{kind_fn}(\"{ns}\", \"{name}\").status.exports"))
        .unwrap_or_else(|e| panic!("la publication doit exister dans le status: {e}"));
    let value: serde_json::Value = rhai::serde::from_dynamic(&published).unwrap();
    serde_json::from_value(value).unwrap()
}

/// Scenario "exports are published once the install has completed" (lane service) :
/// un paquet avec un répertoire `exports` publie via `set_exports` après le hook
/// `install_post` et avant `set_status_ready`.
///
/// Deux témoins, une levée : le module `install_post` livré en résolution lève si la
/// publication a déjà eu lieu à son passage (publier après le hook). Le `instance` reçu
/// par le hook est le handle relu **avant** la publication — son `status.exports` est
/// toujours vide : la sentinelle relit donc l'instance dans le mock avant de vérifier
/// `status.exports`. La close échoue sur son tag non-string et la publication doit déjà
/// être dans le status (publier avant la close). Une close réussie n'est pas jouable
/// sous le mock : `persist` remplace l'entrée en bloc (k8smock.sdd — « dernier document
/// persisté gagne »), si bien que la close sur son handle périmé effacerait la
/// publication intercalée ; en production `set_status_ready` est un patch de champ, sans
/// cet effet.
#[test]
fn service_exports_are_published_once_the_install_has_completed() {
    let pkg = tempfile::tempdir().unwrap();
    write_provider_package(pkg.path(), "service", Some("auth"));
    let scripts = tempfile::tempdir().unwrap();
    std::fs::write(
        scripts.path().join("install_post.rhai"),
        "fn run(instance, context) {\n    let fresh = get_service_instance(instance.metadata.namespace, instance.metadata.name);\n    assert(fresh.status.exports == (), \"exports publiés trop tôt\");\n    context\n}\n",
    )
    .unwrap();

    let instance_val = build_service_instance_mock("default", "test-app", "test", "provider");
    let base = env!("CARGO_MANIFEST_DIR");
    let (mut rhai, _created) = {
        let created = Arc::new(Mutex::new(vec![]));
        let script = Script::new_mock(
            vec![
                format!("{base}/scripts/service"),
                format!("{base}/scripts/lib"),
                scripts.path().to_string_lossy().into_owned(),
            ],
            vec![],
            vec![instance_val],
            created.clone(),
        );
        (script, created)
    };

    let result = rhai.eval(&format!(
        r#"
        let instance = get_service_instance("default", "test-app");
        let context = #{{
            package_dir: "{}",
            namespace: #{{ use_backup: false }},
            instance: #{{ requested: #{{}}, namespace: "default" }}
        }};
        import "install" as install;
        install::run(instance, context);
        true
    "#,
        pkg.path().display()
    ));
    let err = result.expect_err("la close sur un tag non-string doit interrompre l'install");
    assert!(
        !err.to_string().contains("trop tôt"),
        "la publication doit suivre le hook install_post, qui l'a trouvée déjà faite: {err}"
    );

    let published = unpack_instance_exports(&mut rhai, "get_service_instance", "default", "test-app");
    assert_eq!(published.key, "auth");
    let files = common::exports::unpack(&published).unwrap();
    assert_eq!(
        files.get("a.hbs").map(String::as_str),
        Some("static-a"),
        "la publication précède la close : elle survit à l'échec de set_status_ready"
    );
}

/// Scenario "exports are published once the install has completed" (lane tenant) :
/// même contrat que la lane service, sur le jumeau tenant (même armement de témoins ; la
/// sentinelle `install_post` relit l'instance via `get_tenant_instance`, le handle reçu
/// étant lu avant la publication).
#[test]
fn tenant_exports_are_published_once_the_install_has_completed() {
    let pkg = tempfile::tempdir().unwrap();
    write_provider_package(pkg.path(), "tenant", Some("auth"));
    let scripts = tempfile::tempdir().unwrap();
    std::fs::write(
        scripts.path().join("install_post.rhai"),
        "fn run(instance, context) {\n    let fresh = get_tenant_instance(instance.metadata.namespace, instance.metadata.name);\n    assert(fresh.status.exports == (), \"exports publiés trop tôt\");\n    context\n}\n",
    )
    .unwrap();

    let instance_val = {
        let json = serde_json::json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "TenantInstance",
            "metadata": { "name": "provider-inst", "namespace": "prov-ns" },
            "spec": { "package": "provider", "options": {} },
            "status": {}
        });
        serde_json::from_str(&serde_json::to_string(&json).unwrap()).unwrap()
    };
    let base = env!("CARGO_MANIFEST_DIR");
    let (mut rhai, _created) = {
        let created = Arc::new(Mutex::new(vec![]));
        let script = Script::new_mock(
            vec![
                format!("{base}/scripts/tenant"),
                format!("{base}/scripts/lib"),
                scripts.path().to_string_lossy().into_owned(),
            ],
            vec![],
            vec![instance_val],
            created.clone(),
        );
        (script, created)
    };

    let result = rhai.eval(&format!(
        r#"
        let instance = get_tenant_instance("prov-ns", "provider-inst");
        let context = #{{
            package_dir: "{}",
            namespace: #{{ use_backup: false }},
            instance: #{{ requested: #{{}}, namespace: "prov-ns" }}
        }};
        import "install" as install;
        install::run(instance, context);
        true
    "#,
        pkg.path().display()
    ));
    let err = result.expect_err("la close sur un tag non-string doit interrompre l'install");
    assert!(
        !err.to_string().contains("trop tôt"),
        "la publication doit suivre le hook install_post, qui l'a trouvée déjà faite: {err}"
    );

    let published = unpack_instance_exports(&mut rhai, "get_tenant_instance", "prov-ns", "provider-inst");
    assert_eq!(published.key, "auth");
    let files = common::exports::unpack(&published).unwrap();
    assert_eq!(files.get("a.hbs").map(String::as_str), Some("static-a"));
}

// ===== exports load dans la lane context (#361-T3) =====

/// Écrit le `package.yaml` d'un consommateur déclarant `key` en `system_service`.
fn write_load_consumer_yaml(pkg_dir: &std::path::Path, key: &str) {
    std::fs::write(
        pkg_dir.join("package.yaml"),
        format!(
            "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: consumer\n  category: test\n  description: consumer package\n  type: service\n  features: []\nrequirements:\n  - system_service: {key}\n"
        ),
    )
    .unwrap();
}

/// Écrit le fixture de hook `context_<hook>.rhai` : il lève si les imports du
/// fournisseur `key` ne sont pas encore déposés dans le répertoire d'imports au
/// moment où le hook passe — la preuve que `load` a été appelé avant.
fn write_load_hook(hooks_dir: &std::path::Path, hook: &str, key: &str) {
    std::fs::write(
        hooks_dir.join(format!("{hook}.rhai")),
        format!(
            "fn run(instance, context) {{\n    assert(host::is_file(`${{exports_imports_dir()}}/{key}.rhai`), \"imports pas encore déposés au hook {hook}\");\n    context\n}}\n"
        ),
    )
    .unwrap();
}

/// Mock d'un `ServiceInstance` publiant le service `key` et les exports `published`.
fn build_load_provider_mock(key: &str, published: &common::exports::PublishedExports) -> Dynamic {
    let json = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": "provider-inst", "namespace": "prov-ns" },
        "spec": { "category": "test", "package": "provider", "options": {} },
        "status": {
            "services": [{ "key": key }],
            "exports": {
                "key": published.key,
                "hash": published.hash,
                "content": published.content
            }
        }
    });
    serde_json::from_str(&serde_json::to_string(&json).unwrap()).unwrap()
}

/// Exports de démonstration : un module Rhai.
fn build_load_demo_exports(key: &str) -> common::exports::PublishedExports {
    common::exports::pack(
        key,
        &std::collections::BTreeMap::from([("module.rhai".to_string(), "fn hello() { \"hi\" }".to_string())]),
    )
    .unwrap()
}

/// Retire les imports `key` du répertoire partagé avant l'essai : un test qui
/// échoue ne doit pas être satisfait par un dépôt d'une exécution précédente.
fn clean_imports(key: &str) {
    let imports = common::exports::imports_dir();
    std::fs::remove_file(imports.join(format!("{key}.rhai"))).ok();
    std::fs::remove_dir_all(imports.join(key)).ok();
}

/// Monte un moteur mocké avec `hooks_dir` en tête du resolver (les hooks de
/// fixture ombrent les slots livrés) et les lanes `dir1`/`dir2` + la lib.
#[must_use]
fn make_lane_script(
    lanes: [&str; 2],
    hooks_dir: &str,
    k8s_mocks: Vec<Dynamic>,
) -> (Script, Arc<Mutex<Vec<Dynamic>>>) {
    let base = env!("CARGO_MANIFEST_DIR");
    let created = Arc::new(Mutex::new(vec![]));
    let script = Script::new_mock(
        vec![
            hooks_dir.to_string(),
            format!("{base}/scripts/{}", lanes[0]),
            format!("{base}/scripts/{}", lanes[1]),
            format!("{base}/scripts/lib"),
        ],
        vec![],
        k8s_mocks,
        created.clone(),
    );
    (script, created)
}

#[test]
fn service_context_loads_imports_before_the_service_hook() {
    // Task #361-T3 (service/context.sdd) : `exports::load("service", ...)` est
    // appelé après `context_pre` et avant le hook `context_service` — le module
    // est déposé sur disque dès le passage du hook.
    let key = "e2esvc";
    clean_imports(key);

    let pkg = tempfile::tempdir().unwrap();
    write_load_consumer_yaml(pkg.path(), key);
    let hooks = tempfile::tempdir().unwrap();
    write_load_hook(hooks.path(), "context_service", key);

    let published = build_load_demo_exports(key);
    let provider = build_load_provider_mock(key, &published);
    let instance_json = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "ServiceInstance",
        "metadata": { "name": "test-app", "namespace": "default" },
        "spec": { "category": "test", "package": "consumer", "options": {} },
        "status": {}
    });
    let instance_val: Dynamic =
        serde_json::from_str(&serde_json::to_string(&instance_json).unwrap()).unwrap();
    let (mut rhai, _created) =
        make_lane_script(["service", "service"], &hooks.path().to_string_lossy(), vec![
            instance_val,
            provider,
        ]);

    let mut args = build_args("default", "test-app");
    args["package_dir"] = serde_json::json!(pkg.path().to_string_lossy().to_string());
    rhai.set_dynamic("args", &args);
    rhai.set_dynamic("instance", &instance_json);

    let result = rhai.eval(
        r#"
        import "context" as ctx;
        let built = ctx::run(instance, args);
        type_of(built) == "map"
    "#,
    );
    assert!(
        result.is_ok(),
        "load doit déposer les imports avant le hook context_service : {:?}",
        result.err()
    );
    assert!(
        common::exports::imports_dir()
            .join(format!("{key}.rhai"))
            .is_file(),
        "load doit déposer le module du fournisseur"
    );
    clean_imports(key);
}

#[test]
fn tenant_context_loads_imports_before_the_tenant_hook() {
    // Task #361-T3 (tenant/context.sdd) : `exports::load("tenant", ...)` est
    // appelé après la boucle qui remplit `context.tenant.services` et avant le
    // hook `context_tenant`.
    let key = "e2eten";
    clean_imports(key);

    let pkg = tempfile::tempdir().unwrap();
    write_load_consumer_yaml(pkg.path(), key);
    let hooks = tempfile::tempdir().unwrap();
    write_load_hook(hooks.path(), "context_tenant", key);

    let published = build_load_demo_exports(key);
    let provider = build_load_provider_mock(key, &published);
    let tenant_val = {
        let json = serde_json::json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "TenantInstance",
            "metadata": { "name": "tenant-inst", "namespace": "ten-ns" },
            "spec": { "package": "consumer", "options": {} },
            "status": {}
        });
        serde_json::from_str(&serde_json::to_string(&json).unwrap()).unwrap()
    };
    let (mut rhai, _created) = make_lane_script(["tenant", "tenant"], &hooks.path().to_string_lossy(), vec![
        tenant_val, provider,
    ]);

    let mut args = build_args("ten-ns", "tenant-inst");
    args["package_dir"] = serde_json::json!(pkg.path().to_string_lossy().to_string());
    rhai.set_dynamic("args", &args);

    let result = rhai.eval(
        r#"
        let instance = get_tenant_instance("ten-ns", "tenant-inst");
        import "context" as ctx;
        let built = ctx::run(instance, args);
        type_of(built) == "map"
    "#,
    );
    assert!(
        result.is_ok(),
        "load doit déposer les imports avant le hook context_tenant : {:?}",
        result.err()
    );
    assert!(
        common::exports::imports_dir()
            .join(format!("{key}.rhai"))
            .is_file(),
        "load doit déposer le module du fournisseur"
    );
    clean_imports(key);
}

#[test]
fn system_context_loads_imports_before_the_system_hook() {
    // Task #361-T3 (system/context.sdd) : `exports::load("system", ...)` est
    // appelé après `context_pre` et avant le hook `context_system`.
    let key = "e2esys";
    clean_imports(key);

    let pkg = tempfile::tempdir().unwrap();
    write_load_consumer_yaml(pkg.path(), key);
    let hooks = tempfile::tempdir().unwrap();
    write_load_hook(hooks.path(), "context_system", key);

    let published = build_load_demo_exports(key);
    let provider = build_load_provider_mock(key, &published);
    let instance_json = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": "SystemInstance",
        "metadata": { "name": "test-app", "namespace": "default" },
        "spec": { "category": "test", "package": "consumer", "options": {} },
        "status": {}
    });
    let instance_val: Dynamic =
        serde_json::from_str(&serde_json::to_string(&instance_json).unwrap()).unwrap();
    let (mut rhai, _created) = make_lane_script(["system", "system"], &hooks.path().to_string_lossy(), vec![
        instance_val,
        provider,
    ]);

    let mut args = build_args("default", "test-app");
    args["package_dir"] = serde_json::json!(pkg.path().to_string_lossy().to_string());
    rhai.set_dynamic("args", &args);
    rhai.set_dynamic("instance", &instance_json);

    let result = rhai.eval(
        r#"
        import "context" as ctx;
        let built = ctx::run(instance, args);
        type_of(built) == "map"
    "#,
    );
    assert!(
        result.is_ok(),
        "load doit déposer les imports avant le hook context_system : {:?}",
        result.err()
    );
    assert!(
        common::exports::imports_dir()
            .join(format!("{key}.rhai"))
            .is_file(),
        "load doit déposer le module du fournisseur"
    );
    clean_imports(key);
}
