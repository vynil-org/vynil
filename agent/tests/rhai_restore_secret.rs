use common::rhaihandler::{Module, Scope, Script};
use std::sync::Arc;

/// Registers, under `name`, the module built from the Rhai `code`: the static module
/// replaces any module of the same name already on the engine (the real `host` and
/// `k8s` modules registered by `Script::new_mock`), so the script's qualified calls
/// (`host::read_dir`, `k8s::resource`) land on the fakes below.
fn mock_module(rhai: &mut Script, name: &str, code: &str) {
    let ast = rhai.engine.compile(code).unwrap();
    let module = Module::eval_ast_as_new(Scope::new(), &ast, &rhai.engine).unwrap();
    rhai.engine.register_static_module(name, module.into());
}

/// The mocked `host` surface of the leg: the `/backup/db` dump (two flat files read
/// back as the `stringData` map), the target name from the env, and no-op logs.
const MOCK_HOST: &str = r#"
fn get_env(name) {
    if name == "secret_db_target" { "app-db" } else { "" }
}
fn read_dir(dir) { ["/backup/db/username", "/backup/db/password"] }
fn file_read(f) {
    if f.ends_with("username") { "u" } else { "p" }
}
fn log_debug(m) {}
fn log_info(m) {}
fn log_warn(m) {}
fn log_error(m) {}
"#;

/// The mocked `k8s` bridge where `app-db` already exists, typed
/// `kubernetes.io/basic-auth` (as the `vitals` phase would have created it): `get`
/// renders the existing type, and `apply` refuses — 422, `type` immutable — any body
/// whose `type` differs from the existing one, exactly like the real API. A leg that
/// drops the type therefore fails here instead of silently passing.
const K8S_TYPED_SECRET: &str = r#"
fn resource(kind, ns) { #{
    get: |n| #{ type: "kubernetes.io/basic-auth" },
    apply: |n, b| { if b.type != "kubernetes.io/basic-auth" { throw "type: Invalid value: \"Opaque\": field is immutable (422)" } b }
} }
"#;

/// The mocked `k8s` bridge where no Secret exists yet: `get` throws (absent), and
/// `apply` refuses any body carrying a `type` key — a fresh Secret is applied as
/// Opaque, a typed body would be rejected by the real API.
const K8S_ABSENT_SECRET: &str = r#"
fn resource(kind, ns) { #{
    get: |n| { throw "not found" },
    apply: |n, b| { if "type" in b { throw "type: must be omitted for a new Secret" } b }
} }
"#;

/// Runs the `restore_secret` leg on the `lane` resolver (`service` or `tenant`) with
/// `host` and `k8s` both mocked; the mocks throw on any contract violation, so a
/// successful eval proves the leg applied a conforming body.
fn run_lane(lane: &str, k8s_mock: &str) {
    let base = env!("CARGO_MANIFEST_DIR");
    let mut rhai = Script::new_mock(
        vec![format!("{base}/scripts/lib"), format!("{base}/scripts/{lane}")],
        vec![],
        vec![],
        Arc::default(),
    );
    mock_module(&mut rhai, "host", MOCK_HOST);
    mock_module(&mut rhai, "k8s", k8s_mock);
    let result = rhai.eval(
        r#"import "restore_secret" as rs; rs::run(#{ namespace: "ns", secret_list: ["db"], template_dir: "/nonexistent" });"#,
    );
    assert!(
        result.is_ok(),
        "lane {lane}: expected success, got: {:?}",
        result.err()
    );
}

#[test]
fn a_typed_secret_keeps_its_type() {
    // Scenario « a typed secret keeps its type », on both twins: the mocked API
    // rejects with 422 any apply whose body does not carry the existing Secret's
    // `kubernetes.io/basic-auth` type, so the eval only succeeds if the leg copies
    // it from `api.get(name)` into the applied body.
    for lane in ["service", "tenant"] {
        run_lane(lane, K8S_TYPED_SECRET);
    }
}

#[test]
fn an_absent_secret_is_applied_without_type() {
    // Scenario « an absent secret is applied without type », with the mocked `get`
    // throwing: the leg swallows it and applies a body without a `type` key — the
    // mocked apply rejects any body carrying one, so the eval only succeeds if the
    // leg applied the typeless body.
    run_lane("service", K8S_ABSENT_SECRET);
}

#[test]
fn the_twins_stay_identical() {
    // Scenario « the twins stay identical »: the two restore_secret.rhai copies are
    // byte-identical (the spec owns them as one contract).
    let base = env!("CARGO_MANIFEST_DIR");
    let service = std::fs::read(format!("{base}/scripts/service/restore_secret.rhai")).unwrap();
    let tenant = std::fs::read(format!("{base}/scripts/tenant/restore_secret.rhai")).unwrap();
    assert_eq!(
        service, tenant,
        "scripts/service/restore_secret.rhai and scripts/tenant/restore_secret.rhai \
         must stay byte-identical"
    );
}
