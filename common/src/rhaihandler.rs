use crate::{
    context,
    exports::exports_rhai_register,
    handlebarshandler::handlebars_rhai_register,
    httphandler::http_rhai_register,
    httpmock::{HttpMockItem, httpmock_rhai_register},
    instanceservice::service_rhai_register,
    instancesystem::system_rhai_register,
    instancetenant::tenant_rhai_register,
    jukebox::jukebox_rhai_register,
    jukebox_file::file_jukebox_rhai_register,
    k8sgeneric::k8s_rhai_register,
    k8smock::k8smock_rhai_register,
    s3handler::s3_rhai_register,
    vynilpackage::package_rhai_register,
    yamlhandler::yaml_ordered_rhai_register,
};
use vynil_core::oci_mock::oci_mock_rhai_register;

// ── Re-exports from core ──────────────────────────────────────────────────────

pub use vynil_core::engine::{
    AST, ASTNode, Array, Dynamic, Engine, Expr, FileModuleResolver, ImmutableString, Map, Module,
    ModuleResolversCollection, ParseError, Scope, Stmt, base64_decode, to_dynamic,
};

// ── Newtype wrapper around vynil_core::Script ─────────────────────────────────

/// Wrapper preserving the historical `common::Script` API over `vynil_core::engine::Script`.
#[derive(Debug)]
pub struct Script(pub vynil_core::engine::Script);

impl std::ops::Deref for Script {
    type Target = vynil_core::engine::Script;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for Script {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Registers, under their own names, the modules matching the bare names that
/// `Script::new_bare` provides, so that package scripts can call `core::json_encode`,
/// `host::log_info`, `oci::new_registry`, … The bare names stay registered.
fn core_modules_register(engine: &mut Engine) {
    engine.register_static_module("core", vynil_core::engine::core_module().into());
    engine.register_static_module("host", vynil_core::engine::host_module().into());
    engine.register_static_module("crypto", vynil_core::hashes::crypto_module().into());
    engine.register_static_module("semver", vynil_core::semver::semver_module().into());
    engine.register_static_module("password", vynil_core::password::password_module().into());
    engine.register_static_module("oci", vynil_core::oci::oci_module().into());
}

// Each surface below pairs the global names with the module of the same domain: a script
// written with either spelling runs on every engine that registers one of them.

/// Registers the real HTTP client: global names and the `http` module.
pub fn http_surface_register(engine: &mut Engine) {
    http_rhai_register(engine);
    engine.register_static_module("http", vynil_core::http::http_module().into());
}

/// Registers the HTTP double answering from `mocks`: global names and the `http` module,
/// which has no `get_yaml`, `json_subset` nor `json_equal`.
pub fn http_mock_surface_register(engine: &mut Engine, mocks: Vec<HttpMockItem>) {
    httpmock_rhai_register(engine, mocks.clone());
    engine.register_static_module("http", vynil_core::http_mock::httpmock_module(mocks).into());
}

/// Registers the OCI double: global names and the `oci` module, both replacing the real ones.
pub fn oci_mock_surface_register(engine: &mut Engine) {
    oci_mock_rhai_register(engine);
    engine.register_static_module("oci", vynil_core::oci_mock::oci_mock_module().into());
}

/// Registers the real S3 helpers: global names and the `s3` module.
fn s3_surface_register(engine: &mut Engine) {
    s3_rhai_register(engine);
    engine.register_static_module("s3", vynil_core::s3::s3_module().into());
}

/// Registers the live-cluster Kubernetes helpers: global names and the `k8s` module.
fn k8s_surface_register(engine: &mut Engine) {
    k8s_rhai_register(engine);
    engine.register_static_module("k8s", vynil_core::k8s::k8s_module().into());
}

fn vynil_owner_register(engine: &mut Engine) {
    engine.register_fn("vynil_owner", || -> Dynamic {
        context::get_owner()
            .and_then(|o| to_dynamic(&o).ok())
            .unwrap_or_else(|| Dynamic::from_map(Map::new()))
    });
}

impl Script {
    #[must_use]
    pub fn new_core(resolver_path: Vec<String>) -> Self {
        // #361-T6 : le répertoire d'imports des exports inter-packages n'est plus
        // un FileModuleResolver — les modules importés sont compilés et évalués
        // dans un moteur séparé et ne rejoignent le moteur du consommateur que
        // par leur relais. Les scripts du paquet gardent la priorité : les
        // FileModuleResolver de `resolver_path`, dans l'ordre, viennent d'abord.
        let mut resolvers = ModuleResolversCollection::new();
        for path in &resolver_path {
            resolvers.push(FileModuleResolver::new_with_path(path));
        }
        resolvers.push(crate::exports_sandbox::SandboxedImportsResolver::new(
            crate::exports::imports_dir(),
        ));
        let mut script = Self(vynil_core::engine::Script::new_bare(resolver_path));
        script.engine.set_module_resolver(resolvers);
        core_modules_register(&mut script.engine);
        vynil_owner_register(&mut script.engine);
        yaml_ordered_rhai_register(&mut script.engine);
        package_rhai_register(&mut script.engine);
        handlebars_rhai_register(&mut script.engine);
        exports_rhai_register(&mut script.engine);
        script
    }

    #[must_use]
    pub fn new_file_scan(resolver_path: Vec<String>) -> Self {
        let mut script = Self::new_core(resolver_path);
        http_surface_register(&mut script.engine);
        s3_surface_register(&mut script.engine);
        file_jukebox_rhai_register(&mut script.engine);
        script
    }

    #[must_use]
    pub fn new(resolver_path: Vec<String>) -> Self {
        let mut script = Self::new_core(resolver_path);
        http_surface_register(&mut script.engine);
        s3_surface_register(&mut script.engine);
        service_rhai_register(&mut script.engine);
        system_rhai_register(&mut script.engine);
        tenant_rhai_register(&mut script.engine);
        jukebox_rhai_register(&mut script.engine);
        k8s_surface_register(&mut script.engine);
        script
    }

    pub fn new_mock(
        resolver_path: Vec<String>,
        http_mocks: Vec<HttpMockItem>,
        k8s_mocks: Vec<Dynamic>,
        created_objects: std::sync::Arc<std::sync::Mutex<Vec<Dynamic>>>,
    ) -> Self {
        let mut script = Self::new_core(resolver_path);
        oci_mock_surface_register(&mut script.engine);
        http_mock_surface_register(&mut script.engine, http_mocks);
        k8smock_rhai_register(&mut script.engine, k8s_mocks, created_objects);
        script
    }

    // ── Error-converting wrappers (vynil_core::Result → common::Result) ─────

    /// Runs the rhai script stored in `file`.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read or the script fails to parse or run.
    pub fn run_file(&mut self, file: &std::path::PathBuf) -> crate::Result<Dynamic> {
        self.0.run_file(file).map_err(Into::into)
    }

    /// Evaluates a rhai script and returns its result.
    ///
    /// # Errors
    ///
    /// Returns an error when the script fails to parse or run.
    pub fn eval(&mut self, script: &str) -> crate::Result<Dynamic> {
        self.0.eval(script).map_err(Into::into)
    }

    /// Evaluates a rhai script expecting a boolean result.
    ///
    /// # Errors
    ///
    /// Returns an error when the script fails to parse, run, or return a boolean.
    pub fn eval_truth(&mut self, script: &str) -> crate::Result<bool> {
        self.0.eval_truth(script).map_err(Into::into)
    }

    /// Evaluates a rhai script expecting a string result.
    ///
    /// # Errors
    ///
    /// Returns an error when the script fails to parse, run, or return a string.
    pub fn eval_map_string(&mut self, script: &str) -> crate::Result<String> {
        self.0.eval_map_string(script).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_script() -> Script {
        Script::new(vec![])
    }

    // ── Régression : préservation de l'ordre des clés YAML ───────────────────
    #[test]
    fn test_yaml_decode_modify_single_key_preserves_order() {
        let mut s = make_script();

        let original = "z: first\na: second\nm: third\n";
        s.ctx
            .set_or_push("input_yaml", Dynamic::from(original.to_string()));

        let result = s
            .eval(
                r#"
            let doc = yaml_decode_ordered(input_yaml);
            doc["a"] = "MODIFIED";
            yaml_encode_ordered(doc)
        "#,
            )
            .unwrap();

        let encoded = result.to_string();

        let orig_lines: Vec<&str> = original.lines().filter(|l| !l.is_empty()).collect();
        let enc_lines: Vec<&str> = encoded.lines().filter(|l| !l.is_empty()).collect();

        assert_eq!(
            orig_lines.len(),
            enc_lines.len(),
            "Le nombre de lignes a changé — des clés ont été perdues ou ajoutées.\n\
             Original:\n{original}\nRésultat:\n{encoded}"
        );

        let changed: Vec<usize> = orig_lines
            .iter()
            .zip(enc_lines.iter())
            .enumerate()
            .filter(|(_, (a, b))| a != b)
            .map(|(i, _)| i)
            .collect();

        assert_eq!(
            changed.len(),
            1,
            "Attendu exactement 1 ligne modifiée (la clé 'a'), mais {} lignes diffèrent.\n\
             Cela indique que l'ordre des clés n'a PAS été préservé (bug serde_yaml/BTreeMap).\n\
             Original:\n{}\nRésultat:\n{}",
            changed.len(),
            original,
            encoded
        );

        assert!(
            enc_lines[changed[0]].contains("MODIFIED"),
            "La ligne modifiée ne contient pas 'MODIFIED' : {}",
            enc_lines[changed[0]]
        );
    }

    // ── Spec yamlhandler : « Removing a key keeps the order of the others » ──
    #[test]
    fn removing_a_key_keeps_the_order_of_the_others() {
        use std::str::FromStr;

        let mut s = make_script();
        s.ctx
            .set_or_push("input_yaml", Dynamic::from("z: 1\na: 2\nm: 3\n".to_string()));

        let result = s
            .eval(
                r#"
            let doc = yaml_decode_ordered(input_yaml);
            let first = doc.remove("a");
            let second = doc.remove("a");
            [first, second, yaml_encode_ordered(doc)]
        "#,
            )
            .unwrap();

        let results = result.into_array().expect("un tableau");
        assert!(
            results[0].clone().cast::<bool>(),
            "le premier remove doit rendre true"
        );
        assert!(
            !results[1].clone().cast::<bool>(),
            "le second remove doit rendre false"
        );
        assert_eq!(results[2].to_string(), "z: 1\nm: 3\n");

        let mut seq = crate::yamlhandler::YamlDoc::from_str("- x\n- y\n").unwrap();
        let before = seq.to_yaml_string().unwrap();
        assert!(
            !seq.remove("0".into()),
            "remove sur une racine séquence rend false"
        );
        assert_eq!(seq.to_yaml_string().unwrap(), before);

        let mut scalar = crate::yamlhandler::YamlDoc::from_str("hello\n").unwrap();
        let before = scalar.to_yaml_string().unwrap();
        assert!(
            !scalar.remove("hello".into()),
            "remove sur une racine scalaire rend false"
        );
        assert_eq!(scalar.to_yaml_string().unwrap(), before);
    }

    // ── Spec yamlhandler : « Read-only members resolve in scripts » ──────────
    #[test]
    fn read_only_members_resolve_in_scripts() {
        let mut s = make_script();
        s.ctx
            .set_or_push("input_yaml", Dynamic::from("a: 1\nb: 2\n".to_string()));

        let result = s
            .eval(
                r#"
            let doc = yaml_decode_ordered(input_yaml);
            [doc.contains("a"), doc.contains("z"), "a" in doc, doc.len(), doc.is_empty()]
        "#,
            )
            .unwrap();

        let results = result.into_array().expect("un tableau");
        assert!(
            results[0].clone().cast::<bool>(),
            "contains(\"a\") doit rendre true"
        );
        assert!(
            !results[1].clone().cast::<bool>(),
            "contains(\"z\") doit rendre false"
        );
        assert!(results[2].clone().cast::<bool>(), "\"a\" in doc doit rendre true");
        assert_eq!(results[3].clone().cast::<i64>(), 2, "len() doit rendre 2");
        assert!(!results[4].clone().cast::<bool>(), "is_empty() doit rendre false");

        s.ctx.set_or_push("input_yaml", Dynamic::from(String::new()));
        let result = s
            .eval(
                r"
            let doc = yaml_decode_ordered(input_yaml);
            [doc.is_empty(), doc.len()]
        ",
            )
            .unwrap();

        let results = result.into_array().expect("un tableau");
        assert!(
            results[0].clone().cast::<bool>(),
            "is_empty() sur un document vide doit rendre true"
        );
        assert_eq!(
            results[1].clone().cast::<i64>(),
            0,
            "len() sur un document vide doit rendre 0"
        );
    }

    // ── Module surfaces per constructor ─────────────────────────────────────

    /// Error text of a script expected to fail.
    fn failure(script: &mut Script, code: &str) -> String {
        script.eval(code).expect_err(code).to_string()
    }

    /// A registered module answers an unknown signature with `Function not found`, an
    /// absent one with `Module not found`.
    fn has_module(script: &mut Script, module: &str) -> bool {
        let err = failure(script, &format!("{module}::no_such_function()"));
        assert!(
            err.contains("Function not found") || err.contains("Module not found"),
            "unexpected error: {err}"
        );
        err.contains("Function not found")
    }

    #[test]
    fn each_constructor_exposes_the_modules_of_its_bare_names() {
        let mock = || Script::new_mock(vec![], vec![], vec![], std::sync::Arc::default());
        let cases: [(&str, Script, [bool; 4]); 4] = [
            ("new_core", Script::new_core(vec![]), [false, true, false, false]),
            ("new_file_scan", Script::new_file_scan(vec![]), [
                true, true, true, false,
            ]),
            ("new", Script::new(vec![]), [true, true, true, true]),
            ("new_mock", mock(), [true, true, false, true]),
        ];
        for (name, mut script, expected) in cases {
            for (module, present) in ["http", "oci", "s3", "k8s"].into_iter().zip(expected) {
                assert_eq!(
                    has_module(&mut script, module),
                    present,
                    "{name}: module {module}"
                );
            }
        }
    }

    #[test]
    fn mock_engine_qualified_calls_answer_from_the_mocks() {
        let secret = to_dynamic(serde_json::json!({
            "kind": "Secret",
            "metadata": {"name": "seeded", "namespace": "ns"}
        }))
        .unwrap();
        let http: HttpMockItem = serde_json::from_value(serde_json::json!({
            "path": "ping", "method": "Get", "return_obj": {"body": "pong"}
        }))
        .unwrap();
        let created = std::sync::Arc::default();
        let mut s = Script::new_mock(vec![], vec![http], vec![secret], std::sync::Arc::clone(&created));

        let result = s
            .eval(
                r#"
            let seeded = k8s::resource("Secret", "ns").get("seeded").metadata.name;
            k8s::resource("ConfigMap", "ns").apply("made", #{kind: "ConfigMap", metadata: #{name: "made", namespace: "ns"}});
            let read_back = k8s_resource("ConfigMap", "ns").get("made").metadata.name;
            let body = http::new_client("http://mock").get("ping").body;
            let tags = oci::new_registry("r.invalid", "", "").list_tags("repo");
            [seeded, read_back, body, tags.len()]
        "#,
            )
            .unwrap()
            .into_array()
            .unwrap();

        assert_eq!(result[0].to_string(), "seeded");
        assert_eq!(result[1].to_string(), "made");
        assert!(result[2].to_string().contains("pong"), "{}", result[2]);
        assert_eq!(result[3].clone().cast::<i64>(), 0, "the oci double lists no tag");
        assert_eq!(
            created.lock().unwrap().len(),
            1,
            "the qualified apply is recorded"
        );
    }

    // ── #361-T6 : imports_dir résolu par le relais sandboxé, en dernière position ──

    #[test]
    fn new_core_resolves_imported_modules_from_the_imports_dir_last() {
        // Une clé unique sous imports_dir() : `import "<clé>"` doit trouver le
        // module écrit par un fournisseur, et les répertoires du resolver_path
        // gardent la priorité sur les imports.
        //
        // Le test se relance en sous-processus avec `VYNIL_IMPORTS_DIR` sur un
        // répertoire temporaire : l'environnement est process-global (et
        // `set_var` est `unsafe` en edition 2024), et le vrai `/tmp/vynil-imports`
        // ne doit pas être écrit par les tests unitaires.
        let key = "rhaimp1";
        if std::env::var_os("VYNIL_IMPORTS_SUBPROCESS").is_some() {
            let dir = std::path::PathBuf::from(std::env::var("VYNIL_IMPORTS_DIR").unwrap());
            std::fs::create_dir_all(&dir).unwrap();
            let module = dir.join(format!("{key}.rhai"));
            std::fs::write(&module, "fn who() { \"imported\" }").unwrap();

            let mut s = Script::new_core(vec![]);
            let out = s
                .eval(&format!("import \"{key}\" as m; m::who()"))
                .expect("le module importé doit être résolu depuis imports_dir");
            assert_eq!(out.to_string(), "imported");

            // Priorité : un script du paquet (répertoire du resolver_path) gagne.
            let pkg = tempfile::tempdir().unwrap();
            std::fs::write(pkg.path().join(format!("{key}.rhai")), "fn who() { \"package\" }").unwrap();
            let mut s = Script::new_core(vec![pkg.path().to_string_lossy().into_owned()]);
            let out = s
                .eval(&format!("import \"{key}\" as m; m::who()"))
                .expect("le module doit se résoudre depuis le répertoire du paquet");
            assert_eq!(
                out.to_string(),
                "package",
                "les scripts du paquet gardent la priorité sur les imports"
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            // Le filtre `--exact` exige le chemin complet du module : un nom nu
            // ne filtre rien et le sous-processus tournerait 0 test en réussissant.
            .args([
                "--exact",
                "rhaihandler::tests::new_core_resolves_imported_modules_from_the_imports_dir_last",
            ])
            .env("VYNIL_IMPORTS_DIR", dir.path())
            .env("VYNIL_IMPORTS_SUBPROCESS", "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "le test en sous-processus (VYNIL_IMPORTS_DIR temporaire) doit réussir : {stdout}"
        );
        assert!(
            stdout.contains("1 passed"),
            "le sous-processus doit exécuter exactement ce test, pas 0 test : {stdout}"
        );
    }
}
