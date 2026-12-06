use super::{
    lint::{
        context::{build_suite_context, build_test_context},
        finding::Finding,
        runner::{FixStatus, HintOutcome, LintOutcome, LintRunner},
        sections::Sections,
    },
    result::{Suppression, TestResultCollector},
    schema::registry::SchemaRegistry,
    vyniltest::{VynilTest, VynilTestSetRef, appslug},
    vyniltestset::{VynilAssert, VynilAssertResult, VynilAssertSelector, VynilTestSet, VynilTestSetMocks},
};
use common::{
    context::{VynilContext, labels_for},
    handlebarshandler::HandleBars,
    httpmock::HttpMockItem,
    k8smock::K8sInstanceMock,
    rhaihandler::{Dynamic, Map, Script},
    vynilpackage::{VynilPackageSource, VynilPackageType, read_package_yaml},
    yamlhandler::YamlDoc,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const API_VERSION: &str = "vinyl.solidite.fr/v1beta1";

// ── Templating helpers (private) ────────────────────────────────────────────

/// Recursively templates all string keys and string values inside a `serde_json::Value`.
fn template_json(
    hbs: &mut HandleBars,
    ctx: &serde_json::Value,
    val: serde_json::Value,
) -> common::Result<serde_json::Value> {
    match val {
        serde_json::Value::String(s) => Ok(serde_json::Value::String(hbs.render(&s, ctx)?)),
        serde_json::Value::Array(arr) => Ok(serde_json::Value::Array(
            arr.into_iter()
                .map(|v| template_json(hbs, ctx, v))
                .collect::<common::Result<_>>()?,
        )),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(hbs.render(&k, ctx)?, template_json(hbs, ctx, v)?);
            }
            Ok(serde_json::Value::Object(out))
        }
        other => Ok(other),
    }
}

/// Templates all strings inside a `rhai::Dynamic` (via JSON round-trip).
fn template_dynamic(hbs: &mut HandleBars, ctx: &serde_json::Value, d: &Dynamic) -> common::Result<Dynamic> {
    let json: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(d).map_err(common::Error::SerializationError)?)
            .map_err(common::Error::SerializationError)?;
    let templated = template_json(hbs, ctx, json)?;
    serde_json::from_str(&serde_json::to_string(&templated).map_err(common::Error::SerializationError)?)
        .map_err(common::Error::SerializationError)
}

/// Templates all string keys and values inside a `rhai::Map`.
fn template_rhai_map(hbs: &mut HandleBars, ctx: &serde_json::Value, map: &Map) -> common::Result<Map> {
    let d = template_dynamic(hbs, ctx, &Dynamic::from_map(map.clone()))?;
    d.try_cast::<Map>()
        .ok_or_else(|| common::Error::Other("expected map after templating".into()))
}

fn template_http_mock(
    hbs: &mut HandleBars,
    ctx: &serde_json::Value,
    item: &HttpMockItem,
) -> common::Result<HttpMockItem> {
    Ok(HttpMockItem {
        path: hbs.render(&item.path, ctx)?,
        method: item.method.clone(),
        return_obj: template_rhai_map(hbs, ctx, &item.return_obj)?,
    })
}

fn template_assert(
    hbs: &mut HandleBars,
    ctx: &serde_json::Value,
    a: &VynilAssert,
) -> common::Result<VynilAssert> {
    Ok(VynilAssert {
        name: a.name.clone(),
        description: a.description.clone(),
        selector: VynilAssertSelector {
            kind: a.selector.kind.as_ref().map(|s| hbs.render(s, ctx)).transpose()?,
            name: a.selector.name.as_ref().map(|s| hbs.render(s, ctx)).transpose()?,
            namespace: a
                .selector
                .namespace
                .as_ref()
                .map(|s| hbs.render(s, ctx))
                .transpose()?,
        },
        matcher: a.matcher.clone(),
        value: a.value.clone().map(|v| template_json(hbs, ctx, v)).transpose()?,
    })
}

/// Builds the `var` context for a testSet reference:
/// ref variable values take priority, then testSet defaults.
fn build_var_context(ts: &VynilTestSet, ts_ref: &VynilTestSetRef) -> serde_json::Value {
    let mut var = serde_json::Map::new();
    if let Some(variables) = &ts.variables {
        for (name, def) in variables {
            let value = ts_ref
                .variables
                .as_ref()
                .and_then(|v| v.get(name))
                .cloned()
                .or_else(|| def.default.clone())
                .unwrap_or(serde_json::Value::Null);
            var.insert(name.clone(), value);
        }
    }
    // Include ref variables not declared in the testSet definition
    if let Some(ref_vars) = &ts_ref.variables {
        for (name, value) in ref_vars {
            if !var.contains_key(name) {
                var.insert(name.clone(), value.clone());
            }
        }
    }
    serde_json::Value::Object(var)
}

/// Templates mocks/asserts from a source, appending to the collectors.
fn collect_templated(
    hbs: &mut HandleBars,
    ctx: &serde_json::Value,
    mocks: Option<&VynilTestSetMocks>,
    asserts: Option<&Vec<VynilAssert>>,
    k8s_out: &mut Vec<Dynamic>,
    http_out: &mut Vec<HttpMockItem>,
    asserts_out: &mut Vec<VynilAssert>,
) -> common::Result<()> {
    let mut context = ctx.clone();
    if let Some(obj) = context.as_object_mut() {
        obj.insert("context".into(), ctx.clone());
    }

    if let Some(m) = mocks {
        if let Some(k8s) = &m.kubernetes {
            for d in k8s {
                k8s_out.push(template_dynamic(hbs, &context, d)?);
            }
        }
        if let Some(http) = &m.http {
            for item in http {
                http_out.push(template_http_mock(hbs, &context, item)?);
            }
        }
    }
    if let Some(list) = asserts {
        for a in list {
            asserts_out.push(template_assert(hbs, &context, a)?);
        }
    }
    Ok(())
}

/// True when `k8s_mocks` already contains a mock of `instance_kind` named `instance.name`
/// in `instance.namespace`.
fn instance_already_mocked(
    k8s_mocks: &[Dynamic],
    instance_kind: &str,
    instance: &super::vyniltest::VynilTestInstance,
) -> bool {
    k8s_mocks.iter().any(|m| {
        let Ok(map) = m.as_map_ref() else { return false };
        let kind_ok = map
            .get("kind")
            .and_then(|v| v.clone().into_string().ok())
            .as_deref()
            == Some(instance_kind);
        if !kind_ok {
            return false;
        }
        let Some(meta) = map.get("metadata") else {
            return false;
        };
        let Ok(meta_map) = meta.as_map_ref() else {
            return false;
        };
        let name_ok = meta_map
            .get("name")
            .and_then(|v| v.clone().into_string().ok())
            .as_deref()
            == Some(instance.name.as_str());
        let ns_ok = meta_map
            .get("namespace")
            .and_then(|v| v.clone().into_string().ok())
            .as_deref()
            == Some(instance.namespace.as_str());
        name_ok && ns_ok
    })
}

/// True when `k8s_mocks` already contains a `Node` mock named `name`.
fn node_already_mocked(k8s_mocks: &[Dynamic], name: &str) -> bool {
    k8s_mocks.iter().any(|m| {
        let Ok(map) = m.as_map_ref() else { return false };
        let kind_ok = map
            .get("kind")
            .and_then(|v| v.clone().into_string().ok())
            .as_deref()
            == Some("Node");
        kind_ok
            && map
                .get("metadata")
                .and_then(|meta| meta.as_map_ref().ok().and_then(|m| m.get("name").cloned()))
                .and_then(|v| v.into_string().ok())
                .as_deref()
                == Some(name)
    })
}

/// Appends one `Node` mock per `instance.nodes` name not already mocked, in array order.
///
/// # Errors
///
/// Returns a [`common::Error`] when a node name is empty or a mock cannot round-trip through JSON.
fn push_node_mocks(
    instance: &super::vyniltest::VynilTestInstance,
    k8s_mocks: &mut Vec<Dynamic>,
) -> common::Result<()> {
    for name in instance.nodes.iter().flatten() {
        if name.is_empty() {
            return Err(common::Error::Other(
                "instance.nodes: empty node name".to_string(),
            ));
        }
        if node_already_mocked(k8s_mocks, name) {
            continue;
        }
        let node = serde_json::json!({ "apiVersion": "v1", "kind": "Node", "metadata": { "name": name } });
        let text = serde_json::to_string(&node).map_err(common::Error::SerializationError)?;
        k8s_mocks.push(serde_json::from_str(&text).map_err(common::Error::SerializationError)?);
    }
    Ok(())
}

/// Lit le `status` de l'instance mockée du test, tel que l'installation l'a persisté dans la
/// base de mocks (`fun_name` : `get_<usage>_instance`). L'échec de lecture est rendu à
/// l'appelant : `lint_sections` en fait une ligne `lint:sections`.
fn instance_status(rhai: &mut Script, fun_name: &str) -> Result<Dynamic, String> {
    rhai.eval(&format!("{fun_name}(args.namespace, args.instance).status"))
        .map_err(|e| e.to_string())
}

/// Voie lint de test : rend les lignes, les suppressions et les constats du script `lint` sur les
/// objets créés. Sans le hook `lint` (distribution qui ne définit que `lint_suite`), rien n'est lu ni
/// appelé : `read_status` n'est pas invoquée.
fn lint_test_lane(
    lint: &LintRunner,
    created: &[Dynamic],
    ctx: &serde_json::Value,
    read_status: impl FnOnce() -> Result<Dynamic, String>,
) -> LintOutcome {
    if !lint.has_test_hook() {
        return LintOutcome::default();
    }
    let (sections, unreadable) = lint_sections(created, read_status());
    let mut outcome = lint.run_test(ctx, &sections);
    let mut rows: Vec<VynilAssertResult> = unreadable.into_iter().collect();
    rows.extend(outcome.rows);
    outcome.rows = rows;
    outcome
}

/// Sections des objets créés d'après le `status` lu. Un statut illisible laisse toutes les
/// sections vides et rend en plus une ligne `lint:sections` en échec : une règle « pour chaque
/// objet de `objs.scalables` » ne passerait sinon vert sans rien avoir vérifié. Un statut lu
/// sans aucune section déclarée reste un cas légitime et ne produit aucune ligne.
fn lint_sections(
    created: &[Dynamic],
    status: Result<Dynamic, String>,
) -> (Sections, Option<VynilAssertResult>) {
    match status {
        Ok(status) => (Sections::from_status(created, &status), None),
        Err(error) => (
            Sections::from_status(created, &Dynamic::UNIT),
            Some(VynilAssertResult {
                name: "lint:sections".to_string(),
                description: Some("Lint sections".to_string()),
                passed: false,
                message: format!("status of the instance not readable, every object is unsectioned: {error}"),
            }),
        ),
    }
}

/// `JukeBox` name posed on `spec.jukebox` of the instance for the test run: the one provided
/// by the test instance, or the string `"test"` when absent or empty (never empty, so that
/// existing tests stay valid).
fn jukebox_of(instance: &super::vyniltest::VynilTestInstance) -> String {
    instance
        .jukebox
        .as_deref()
        .filter(|name| !name.is_empty())
        .map_or_else(|| "test".to_string(), str::to_string)
}

/// Builds the virtual instance mock (`Dynamic`) for the tested instance.
///
/// # Errors
///
/// Returns a [`common::Error`] when the instance object cannot round-trip through JSON.
fn virtual_instance_dynamic(
    package: &VynilPackageSource,
    instance: &super::vyniltest::VynilTestInstance,
) -> common::Result<Dynamic> {
    let instance_kind = match &package.metadata.usage {
        VynilPackageType::Service => "ServiceInstance",
        VynilPackageType::System => "SystemInstance",
        VynilPackageType::Tenant => "TenantInstance",
    };
    let mut spec = serde_json::Map::new();
    spec.insert(
        "category".to_string(),
        serde_json::Value::String(package.metadata.category.clone()),
    );
    spec.insert(
        "package".to_string(),
        serde_json::Value::String(package.metadata.name.clone()),
    );
    spec.insert(
        "jukebox".to_string(),
        serde_json::Value::String(jukebox_of(instance)),
    );
    if let Some(opts) = &instance.options {
        spec.insert(
            "options".to_string(),
            serde_json::Value::Object(opts.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        );
    }
    let instance_obj = serde_json::json!({
        "apiVersion": "vynil.solidite.fr/v1",
        "kind": instance_kind,
        "metadata": {
            "name": instance.name,
            "namespace": instance.namespace,
        },
        "spec": serde_json::Value::Object(spec),
        "status": {},
    });
    let text = serde_json::to_string(&instance_obj).map_err(common::Error::SerializationError)?;
    serde_json::from_str(&text).map_err(common::Error::SerializationError)
}

/// [`prepare_handle`]'s merge rule (vynil-core), labels only: `metadata` forced to a map,
/// `metadata.labels` forced to a map when it is absent or not one, then every missing label
/// key added without ever replacing an existing value. Owner references are not posed.
fn pose_labels_in_place(obj: &mut serde_json::Value, labels: &serde_json::Value) {
    let Some(map) = obj.as_object_mut() else {
        return;
    };
    if !map.get("metadata").is_some_and(serde_json::Value::is_object) {
        map.insert("metadata".to_string(), serde_json::json!({}));
    }
    let Some(metadata) = map.get_mut("metadata").and_then(serde_json::Value::as_object_mut) else {
        // unreachable: the branch above just forced metadata to be an object
        return;
    };
    if !metadata.get("labels").is_some_and(serde_json::Value::is_object) {
        metadata.insert("labels".to_string(), serde_json::json!({}));
    }
    if let (Some(label_map), Some(existing)) = (
        labels.as_object(),
        metadata
            .get_mut("labels")
            .and_then(serde_json::Value::as_object_mut),
    ) {
        for (key, value) in label_map {
            if !existing.contains_key(key.as_str()) {
                existing.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Poses the common installation labels on every object of the created-objects sink, after
/// the install snippet succeeded and before the asserts templating.
///
/// The labels are [`labels_for`] applied to the race's mocked instance: the scope `instance`,
/// deserialized into the package usage's instance type. A `status` that is an empty map
/// carries no information and counts as absent. The tenant name is the one the mock resolves
/// (`get_tenant_name` of the mocked instance), ignored outside the tenant usage. The sink is
/// modified in place, so asserts, lint and the template dump see the objects as the cluster
/// would receive them.
///
/// # Errors
///
/// Returns an error when the mocked instance is absent from the scope, its object cannot
/// round-trip through JSON, the tenant name cannot be resolved, or the instance does not
/// deserialize into the usage's instance type.
fn pose_install_labels(
    rhai: &Script,
    created_objects: &Arc<Mutex<Vec<Dynamic>>>,
    usage: &VynilPackageType,
) -> common::Result<()> {
    let Some(mut mock) = rhai.ctx.get_value::<K8sInstanceMock>("instance") else {
        return Err(common::Error::Other(
            "the mocked instance is absent from the test scope".to_string(),
        ));
    };
    let tenant = match usage {
        VynilPackageType::Tenant => mock
            .get_tenant_name()
            .map_err(|e| common::Error::Other(format!("tenant name unresolved: {e}")))?,
        _ => String::new(),
    };
    let mut object = serde_json::to_value(&mock.obj).map_err(common::Error::SerializationError)?;
    if let Some(map) = object.as_object_mut()
        && map
            .get("status")
            .and_then(serde_json::Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
    {
        map.remove("status");
    }
    let context = match usage {
        VynilPackageType::Tenant => VynilContext::TenantInstance(
            serde_json::from_value(object).map_err(common::Error::SerializationError)?,
        ),
        VynilPackageType::System => VynilContext::SystemInstance(
            serde_json::from_value(object).map_err(common::Error::SerializationError)?,
        ),
        VynilPackageType::Service => VynilContext::ServiceInstance(
            serde_json::from_value(object).map_err(common::Error::SerializationError)?,
        ),
    };
    let Some(labels) = labels_for(&context, &tenant) else {
        return Err(common::Error::Other(
            "the mocked instance carries no common labels".to_string(),
        ));
    };
    let mut objects = created_objects
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for obj in objects.iter_mut() {
        let mut value = serde_json::to_value(&*obj).map_err(common::Error::SerializationError)?;
        pose_labels_in_place(&mut value, &labels);
        *obj = serde_json::from_value(value).map_err(common::Error::SerializationError)?;
    }
    drop(objects);
    Ok(())
}

/// Mocks and asserts collected by one templating walk over a test and its testSets.
#[derive(Default)]
struct Templated {
    k8s: Vec<Dynamic>,
    http: Vec<HttpMockItem>,
    asserts: Vec<VynilAssert>,
}

// ── TestHandler ─────────────────────────────────────────────────────────────

/// Rapport de [`TestHandler::run_fixes`] : le `package.yaml` final (le reçu si rien n'a été
/// appliqué), une étape par règle exécutée, et `changed` quand le document final diffère du reçu.
#[derive(Clone, Debug)]
pub struct FixReport {
    pub package: YamlDoc,
    pub steps: Vec<FixStep>,
    pub changed: bool,
}

/// Une étape de `run_fixes` : la règle, le statut de son `fix` et son message.
#[derive(Clone, Debug)]
pub struct FixStep {
    pub rule: String,
    pub status: FixStatus,
    pub message: String,
}

/// Une étape de `run_hints` : la règle et le résultat de son `hint`.
#[derive(Clone, Debug)]
pub struct HintStep {
    pub rule: String,
    pub outcome: HintOutcome,
}

#[derive(Clone, Debug)]
pub struct TestHandler {
    package_dir: PathBuf,
    script_dir: PathBuf,
    config_dir: PathBuf,
    template_dir: PathBuf,
    package: VynilPackageSource,
    pub results: TestResultCollector,
    tests: BTreeMap<String, VynilTest>,
    test_sets: BTreeMap<String, VynilTestSet>,
    /// Moteur de lint, présent seulement après `with_lint`.
    lint: Option<LintRunner>,
    /// Noms des tests exécutés par cette invocation (contexte de suite).
    executed: Vec<String>,
    /// Constats valides du lint, supprimés compris, dans l'ordre d'arrivée (pour `run_fixes`).
    findings: Vec<Finding>,
}

impl TestHandler {
    /// # Errors
    ///
    /// Returns a [`common::Error`] when `package.yaml` cannot be read or when scanning or
    /// parsing the test directories fails.
    pub fn new(
        package_dir: PathBuf,
        script_dir: PathBuf,
        config_dir: PathBuf,
        template_dir: PathBuf,
        testset_dirs: Option<Vec<PathBuf>>,
    ) -> common::Result<Self> {
        let package = read_package_yaml(&package_dir.join("package.yaml"))?;
        let mut handler = Self {
            package_dir,
            script_dir,
            config_dir,
            template_dir,
            package,
            results: TestResultCollector::new(),
            tests: BTreeMap::new(),
            test_sets: BTreeMap::new(),
            lint: None,
            executed: Vec::new(),
            findings: Vec::new(),
        };
        if let Some(ts_dirs) = testset_dirs {
            for dir in &ts_dirs {
                handler.load_testsets_from_dir(dir)?;
            }
        }
        handler.load_tests_from_dir(&handler.package_dir.join("tests"))?;
        Ok(handler)
    }

    /// Active la voie lint : registre de schémas (CRD `<package_dir>/crds` et répertoire de
    /// schémas donné), puis `LintRunner` sur `lint_dir`. Une erreur de construction remonte
    /// telle quelle.
    ///
    /// # Errors
    ///
    /// Returns a [`common::Error`] when the schema registry or the lint script cannot be built.
    pub fn with_lint(mut self, lint_dir: &Path, schemas_dir: Option<&Path>) -> common::Result<Self> {
        let crds = self.package_dir.join("crds");
        let registry = SchemaRegistry::new(Some(crds.as_path()), schemas_dir)?;
        self.lint = Some(LintRunner::new(lint_dir, &self.script_dir, registry)?);
        Ok(self)
    }

    /// Hook de suite du lint : une seule fois par invocation, après la suite. Ajoute un
    /// enregistrement `(suite)` seulement si la distribution définit `lint_suite`.
    pub fn run_suite_lint(&mut self) {
        let outcome = {
            let Some(lint) = self.lint.as_ref() else {
                return;
            };
            if !lint.has_suite_hook() {
                return;
            }
            let ctx = build_suite_context(&self.package, &self.tests, &self.test_sets, &self.executed);
            lint.run_suite(&ctx)
        };
        self.results
            .add("(suite)".to_string(), outcome.rows, std::time::Duration::ZERO);
        self.results.add_suppressions(outcome.suppressions);
        self.findings.extend(outcome.findings);
    }

    /// Rejoue les constats collectés dans les `fix` de la distribution : une fois par règle
    /// ayant au moins un constat, règles en ordre alphabétique. Chaque fix reçoit le document
    /// laissé par le précédent. Pur : ne lit ni n'écrit aucun fichier.
    #[must_use]
    pub fn run_fixes(&self, package: &YamlDoc) -> FixReport {
        let mut report = FixReport {
            package: package.clone(),
            steps: Vec::new(),
            changed: false,
        };
        let Some(lint) = self.lint.as_ref() else {
            return report;
        };
        let mut by_rule: BTreeMap<&str, Vec<Finding>> = BTreeMap::new();
        for finding in &self.findings {
            by_rule
                .entry(finding.rule.as_str())
                .or_default()
                .push(finding.clone());
        }
        for (rule, findings) in by_rule {
            let outcome = lint.run_fix(rule, &findings, &report.package);
            if let (FixStatus::Applied, Some(package)) = (outcome.status, outcome.package) {
                report.package = package;
            }
            report.steps.push(FixStep {
                rule: rule.to_string(),
                status: outcome.status,
                message: outcome.message,
            });
        }
        // `applied` ne suffit pas : un fix qui rend le même document ne change rien.
        report.changed = match (package.to_yaml_string(), report.package.to_yaml_string()) {
            (Ok(before), Ok(after)) => before != after,
            _ => report
                .steps
                .iter()
                .any(|s| matches!(s.status, FixStatus::Applied)),
        };
        report
    }

    /// Demande à `hint` de la distribution un texte pour chaque règle ayant au moins un constat
    /// non supprimé, en ordre alphabétique, hors des règles de `skip`. Chaque appel reçoit tous
    /// les constats de la règle, supprimés compris. Pur. Vide sans lint ou sans constat.
    #[must_use]
    pub fn run_hints(&self, package: &YamlDoc, skip: &[String]) -> Vec<HintStep> {
        let Some(lint) = self.lint.as_ref() else {
            return Vec::new();
        };
        let mut by_rule: BTreeMap<&str, Vec<Finding>> = BTreeMap::new();
        for finding in &self.findings {
            by_rule
                .entry(finding.rule.as_str())
                .or_default()
                .push(finding.clone());
        }
        by_rule
            .into_iter()
            .filter(|(rule, findings)| {
                !skip.iter().any(|s| s.as_str() == *rule) && findings.iter().any(|f| !f.suppressed)
            })
            .map(|(rule, findings)| HintStep {
                rule: rule.to_string(),
                outcome: lint.run_hint(rule, &findings, package),
            })
            .collect()
    }

    /// Nombre de constats non supprimés collectés : la mesure de progrès de la boucle de
    /// correction.
    #[must_use]
    pub fn finding_count(&self) -> usize {
        self.findings.iter().filter(|f| !f.suppressed).count()
    }

    /// Scans a directory for .yml/.yaml files (potentially multi-document)
    /// and loads all matching Test and `TestSet` objects.
    /// Objects with a different apiVersion or kind are silently ignored.
    /// Errors if a Test/TestSet name collides or if parsing fails.
    fn load_tests_from_dir(&mut self, dir: &Path) -> common::Result<()> {
        for (api_kind, json, file) in Self::scan_yaml_dir(dir)? {
            match api_kind.as_str() {
                "Test" => {
                    let test: VynilTest = serde_json::from_value(json)
                        .map_err(|e| common::Error::YamlError(format!("{file}: {e}")))?;
                    let name = test.metadata.name.clone();
                    if self.tests.contains_key(&name) {
                        return Err(common::Error::YamlError(format!(
                            "{file}: duplicate Test '{name}'"
                        )));
                    }
                    self.tests.insert(name, test);
                }
                "TestSet" => {
                    let ts: VynilTestSet = serde_json::from_value(json)
                        .map_err(|e| common::Error::YamlError(format!("{file}: {e}")))?;
                    let name = ts.metadata.name.clone();
                    if self.test_sets.contains_key(&name) {
                        return Err(common::Error::YamlError(format!(
                            "{file}: duplicate TestSet '{name}'"
                        )));
                    }
                    self.test_sets.insert(name, ts);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Scans a directory for .yml/.yaml files and loads only `TestSet` objects.
    /// Errors if a `TestSet` name collides or if parsing fails.
    fn load_testsets_from_dir(&mut self, dir: &Path) -> common::Result<()> {
        for (api_kind, json, file) in Self::scan_yaml_dir(dir)? {
            if api_kind != "TestSet" {
                continue;
            }
            let ts: VynilTestSet =
                serde_json::from_value(json).map_err(|e| common::Error::YamlError(format!("{file}: {e}")))?;
            let name = ts.metadata.name.clone();
            if self.test_sets.contains_key(&name) {
                return Err(common::Error::YamlError(format!(
                    "{file}: duplicate TestSet '{name}'"
                )));
            }
            self.test_sets.insert(name, ts);
        }
        Ok(())
    }

    #[must_use]
    pub fn get_test(&self, name: &str) -> Option<&VynilTest> {
        self.tests.get(name)
    }

    #[must_use]
    pub fn get_test_set(&self, name: &str) -> Option<&VynilTestSet> {
        self.test_sets.get(name)
    }

    #[must_use]
    pub fn list_tests(&self) -> Vec<String> {
        self.tests.keys().cloned().collect()
    }

    /// Returns a fully resolved `VynilTest`: handlebars templates in mocks and
    /// asserts are evaluated, and all referenced testSets are merged in.
    /// Test-only: asserts are rendered on the base context alone, so `{{values.x}}` fails in
    /// strict mode; a run templates them on the real rhai context instead.
    ///
    /// # Errors
    ///
    /// Returns a [`common::Error`] when the test or a referenced testSet is missing, when
    /// templating fails, or when the virtual instance mock cannot be serialized.
    #[cfg(test)]
    fn get_templated_test(&self, name: &str) -> common::Result<VynilTest> {
        self.resolve_test(name, true)
    }

    /// Resolves a test like `get_templated_test`; with `with_asserts` false, asserts are left
    /// out so they can be templated later against the real rhai context.
    fn resolve_test(&self, name: &str, with_asserts: bool) -> common::Result<VynilTest> {
        let test = self.loaded_test(name)?;
        let package = &self.package;

        let base_ctx = self.base_context(test)?;
        let Templated {
            k8s: mut k8s_mocks,
            http: http_mocks,
            asserts,
        } = self.template_sources(test, &base_ctx, true, with_asserts)?;

        push_node_mocks(&test.instance, &mut k8s_mocks)?;

        // Build a virtual instance mock for the instance being tested,
        // so Rhai scripts can find it via get_{service,system,tenant}_instance().
        let instance_kind = match &package.metadata.usage {
            VynilPackageType::Service => "ServiceInstance",
            VynilPackageType::System => "SystemInstance",
            VynilPackageType::Tenant => "TenantInstance",
        };
        if !instance_already_mocked(&k8s_mocks, instance_kind, &test.instance) {
            k8s_mocks.push(virtual_instance_dynamic(package, &test.instance)?);
        }

        Ok(VynilTest {
            apiVersion: test.apiVersion.clone(),
            kind: test.kind.clone(),
            metadata: test.metadata.clone(),
            instance: test.instance.clone(),
            testSets: None,
            mocks: if k8s_mocks.is_empty() && http_mocks.is_empty() {
                None
            } else {
                Some(VynilTestSetMocks {
                    kubernetes: if k8s_mocks.is_empty() {
                        None
                    } else {
                        Some(k8s_mocks)
                    },
                    http: if http_mocks.is_empty() {
                        None
                    } else {
                        Some(http_mocks)
                    },
                })
            },
            asserts: if asserts.is_empty() { None } else { Some(asserts) },
        })
    }

    fn loaded_test(&self, name: &str) -> common::Result<&VynilTest> {
        self.tests
            .get(name)
            .ok_or_else(|| common::Error::Other(format!("Test '{name}' not found")))
    }

    /// Base templating context: `package` plus `instance` (with `appslug`).
    fn base_context(&self, test: &VynilTest) -> common::Result<serde_json::Value> {
        let slug = appslug(&self.package.metadata.name, &test.instance.name);
        let mut inst = serde_json::to_value(&test.instance)?
            .as_object()
            .cloned()
            .unwrap_or_default();
        inst.insert("appslug".to_string(), serde_json::Value::String(slug));
        Ok(serde_json::json!({
            "package": serde_json::to_value(&self.package)?,
            "instance": serde_json::Value::Object(inst),
        }))
    }

    /// Assert context: the rhai `context` as JSON (empty map when not a map), with `package`
    /// replaced by the base one and the base `instance` keys merged over `context.instance`.
    fn assert_context(&self, test: &VynilTest, context: &Dynamic) -> common::Result<serde_json::Value> {
        let mut ctx = match serde_json::to_value(context).map_err(common::Error::SerializationError)? {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        if let serde_json::Value::Object(base) = self.base_context(test)? {
            for (key, value) in base {
                match (ctx.get_mut(&key), value) {
                    (Some(serde_json::Value::Object(existing)), serde_json::Value::Object(over))
                        if key == "instance" =>
                    {
                        existing.extend(over);
                    }
                    (_, value) => {
                        ctx.insert(key, value);
                    }
                }
            }
        }
        Ok(serde_json::Value::Object(ctx))
    }

    /// Templates the test's own sources then each referenced testSet's (with `var`) on `ctx`,
    /// keeping only the mocks and/or asserts asked for.
    fn template_sources(
        &self,
        test: &VynilTest,
        ctx: &serde_json::Value,
        with_mocks: bool,
        with_asserts: bool,
    ) -> common::Result<Templated> {
        let mut hbs = HandleBars::new();
        let mut out = Templated::default();
        collect_templated(
            &mut hbs,
            ctx,
            test.mocks.as_ref().filter(|_| with_mocks),
            test.asserts.as_ref().filter(|_| with_asserts),
            &mut out.k8s,
            &mut out.http,
            &mut out.asserts,
        )?;
        for ts_ref in test.testSets.iter().flatten() {
            let ts = self
                .test_sets
                .get(&ts_ref.testSet)
                .ok_or_else(|| common::Error::Other(format!("TestSet '{}' not found", ts_ref.testSet)))?;
            let mut ts_ctx = ctx.clone();
            if let Some(obj) = ts_ctx.as_object_mut() {
                obj.insert("var".to_string(), build_var_context(ts, ts_ref));
            }
            collect_templated(
                &mut hbs,
                &ts_ctx,
                ts.mocks.as_ref().filter(|_| with_mocks),
                ts.asserts.as_ref().filter(|_| with_asserts),
                &mut out.k8s,
                &mut out.http,
                &mut out.asserts,
            )?;
        }
        Ok(out)
    }

    /// Validates that every `TestSet` referenced in a Test's testSets exists.
    ///
    /// # Errors
    ///
    /// Returns a [`common::Error`] when a referenced testSet is not loaded.
    pub fn validate_refs(&self) -> common::Result<()> {
        for (test_name, test) in &self.tests {
            if let Some(refs) = &test.testSets {
                for ts_ref in refs {
                    if !self.test_sets.contains_key(&ts_ref.testSet) {
                        return Err(common::Error::Other(format!(
                            "Test '{test_name}' references unknown TestSet '{}'",
                            ts_ref.testSet
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn run_all_tests(&mut self) {
        let names = self.list_tests();
        for name in &names {
            // Shared vec where the mock k8s layer records created objects
            let created_objects: Arc<Mutex<Vec<Dynamic>>> = Arc::default();
            self.run_test(name, &created_objects);
        }
    }

    pub fn run_test(&mut self, name: &str, created_objects: &Arc<Mutex<Vec<Dynamic>>>) {
        let start = std::time::Instant::now();
        let mut suppressions: Vec<Suppression> = Vec::new();
        let mut findings: Vec<Finding> = Vec::new();
        let result = self.run_test_inner(name, created_objects, &mut suppressions, &mut findings);
        let duration = start.elapsed();
        self.executed.push(name.to_string());
        self.results.add_suppressions(suppressions);
        self.findings.extend(findings);

        match result {
            Ok(asserts) => {
                self.results.add(name.to_string(), asserts, duration);
            }
            Err(e) => {
                let fail = VynilAssertResult {
                    name: "execution".to_string(),
                    description: Some("Test execution".to_string()),
                    passed: false,
                    message: format!("{e}"),
                };
                self.results.add(name.to_string(), vec![fail], duration);
            }
        }
    }

    /// Exécute un test. Les suppressions et les constats du lint, s'il tourne, sont ajoutés à
    /// `suppressions` et `findings`.
    fn run_test_inner(
        &self,
        name: &str,
        created_objects: &Arc<Mutex<Vec<Dynamic>>>,
        suppressions: &mut Vec<Suppression>,
        findings: &mut Vec<Finding>,
    ) -> common::Result<Vec<VynilAssertResult>> {
        // Resolve test: merge testSets, template mocks only (asserts need the rhai context)
        let test = self.resolve_test(name, false)?;

        // Extract mocks and asserts from resolved test
        let k8s_mocks = test
            .mocks
            .as_ref()
            .and_then(|m| m.kubernetes.clone())
            .unwrap_or_default();
        let http_mocks = test
            .mocks
            .as_ref()
            .and_then(|m| m.http.clone())
            .unwrap_or_default();

        // Build resolver path
        let type_dir = match self.package.metadata.usage {
            VynilPackageType::Tenant => "tenant",
            VynilPackageType::System => "system",
            VynilPackageType::Service => "service",
        };
        let config_dir = self.run_config_dir(&test.instance)?;
        let resolver_path = vec![
            format!("{}/scripts", self.package_dir.display()),
            config_dir.display().to_string(),
            format!("{}/{type_dir}", self.script_dir.display()),
            format!("{}/lib", self.script_dir.display()),
        ];

        // Create mock rhai interpreter
        let mut rhai = Script::new_mock(resolver_path, http_mocks, k8s_mocks, created_objects.clone());

        // Execute value_script if present, otherwise empty map. As at runtime
        // (`apply_value_script`), the script sees `instance` — and only that.
        let mut asserts: Vec<VynilAssertResult> = Vec::new();
        let controller_values = if let Some(ref vs) = self.package.value_script {
            let (row, values) = self.run_value_script(&mut rhai, &test, vs);
            asserts.push(row);
            match values {
                Some(v) => v,
                None => return Ok(asserts),
            }
        } else {
            "{}".to_string()
        };

        // Build args for the rhai script
        let args = self.build_test_args(&test, &config_dir, &controller_values);
        rhai.set_dynamic("args", &args);

        // Build instance object for rhai (kept out of the runtime wiring on purpose)
        let _instance_json = self.build_test_instance(&test);

        // Build the context, then run the install script (`instance` and `context` stay in scope)
        let fun_name = self.instance_getter();
        let context = rhai.eval(
            format!(
                "import(\"context\") as ctx;\n\
            let instance = {fun_name}(args.namespace, args.instance);\n\
            let context = ctx::run(instance, args);\n\
            context"
            )
            .as_str(),
        )?;
        let _ = rhai.eval("import(\"install\") as install;\ninstall::run(instance, context);")?;

        // After the successful install: pose the common installation labels on every sink
        // object, as the cluster would receive them (handler.sdd, « Après le snippet d'install »).
        pose_install_labels(&rhai, created_objects, &self.package.metadata.usage)?;

        // Template asserts against the same context the scripts and templates received
        let loaded = self.loaded_test(name)?;
        let assert_ctx = self.assert_context(loaded, &context)?;
        let asserts_tpl = self.template_sources(loaded, &assert_ctx, false, true)?.asserts;
        let test = VynilTest {
            asserts: if asserts_tpl.is_empty() {
                None
            } else {
                Some(asserts_tpl)
            },
            ..test
        };

        // Validate asserts against created objects, then copy them for the lint lane
        let objects = created_objects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        asserts.extend(test.run_asserts(&objects));
        let created: Vec<Dynamic> = objects.to_vec();
        drop(objects);

        // Lint the created objects with the distribution script, when a lint lane is configured
        if let Some(lint) = &self.lint {
            let refs = self
                .tests
                .get(name)
                .and_then(|loaded| loaded.testSets.clone())
                .unwrap_or_default();
            let ctx = build_test_context(&self.package, &test, &refs);
            let outcome = lint_test_lane(lint, &created, &ctx, || instance_status(&mut rhai, fun_name));
            asserts.extend(outcome.rows);
            suppressions.extend(outcome.suppressions);
            findings.extend(outcome.findings);
        }

        Ok(asserts)
    }

    /// Configuration directory of a run: the handler's one, or `<package_dir>/tests/<config_dir>`
    /// when the instance names a sub-directory of `tests/`.
    fn run_config_dir(&self, instance: &super::vyniltest::VynilTestInstance) -> common::Result<PathBuf> {
        let Some(rel) = &instance.config_dir else {
            return Ok(self.config_dir.clone());
        };
        let rel_path = Path::new(rel);
        let inside = rel_path.components().next().is_some()
            && rel_path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !inside {
            return Err(common::Error::Other(format!(
                "instance.config_dir: '{rel}' must be a relative path inside tests/"
            )));
        }
        let tests_dir = self.package_dir.join("tests");
        let dir = tests_dir.join(rel_path);
        if !dir.is_dir() {
            return Err(common::Error::Other(format!(
                "instance.config_dir: '{rel}' is not a directory"
            )));
        }
        // Resolve symlinks: a link inside tests/ must not lead outside of it
        let (Ok(root), Ok(resolved)) = (tests_dir.canonicalize(), dir.canonicalize()) else {
            return Err(common::Error::Other(format!(
                "instance.config_dir: '{rel}' is not a directory"
            )));
        };
        if !resolved.starts_with(&root) {
            return Err(common::Error::Other(format!(
                "instance.config_dir: '{rel}' resolves outside tests/"
            )));
        }
        Ok(resolved)
    }

    /// Name of the rhai getter resolving the mocked instance for this package usage.
    const fn instance_getter(&self) -> &'static str {
        match self.package.metadata.usage {
            VynilPackageType::Tenant => "get_tenant_instance",
            VynilPackageType::System => "get_system_instance",
            VynilPackageType::Service => "get_service_instance",
        }
    }

    /// Runs the `value_script` with `instance` in scope; returns its report row and, on success,
    /// the serialized result. Any failure (injection included) is a failed row, never an `Err`.
    fn run_value_script(
        &self,
        rhai: &mut Script,
        test: &VynilTest,
        vs: &str,
    ) -> (VynilAssertResult, Option<String>) {
        let row = |passed: bool, message: String| VynilAssertResult {
            name: "value_script".to_string(),
            description: Some("Value script execution".to_string()),
            passed,
            message,
        };
        if let Err(e) = self.inject_instance(rhai, test) {
            return (row(false, format!("instance injection failed: {e}")), None);
        }
        match rhai.eval(vs) {
            Ok(val) => (
                row(true, "value script executed successfully".to_string()),
                Some(
                    serde_json::to_string(&common::rhaihandler::to_dynamic(&val).unwrap_or_default())
                        .unwrap_or_else(|_| "{}".to_string()),
                ),
            ),
            Err(e) => (row(false, format!("{e}")), None),
        }
    }

    /// Puts `instance` in scope, as the operator does for the `value_script`.
    fn inject_instance(&self, rhai: &mut Script, test: &VynilTest) -> common::Result<()> {
        let _ = rhai.eval(&self.instance_script(test))?;
        Ok(())
    }

    /// Rhai statement binding `instance`; names go through JSON string escaping (a valid rhai
    /// literal), so a `"`, a `\` or a newline cannot break the generated script.
    fn instance_script(&self, test: &VynilTest) -> String {
        let lit = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string());
        format!(
            "let instance = {}({}, {});",
            self.instance_getter(),
            lit(&test.instance.namespace),
            lit(&test.instance.name)
        )
    }

    /// Builds the rhai `args` object exposed to the install scripts during a test run.
    fn build_test_args(
        &self,
        test: &VynilTest,
        config_dir: &Path,
        controller_values: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "namespace": test.instance.namespace,
            "instance": test.instance.name,
            "vynil_namespace": "vynil-system",
            "package_dir": self.package_dir.display().to_string(),
            "script_dir": self.script_dir.display().to_string(),
            "template_dir": self.template_dir.display().to_string(),
            "agent_image": common::DEFAULT_AGENT_IMAGE,
            "tag": "0.1.0",
            "config_dir": config_dir.display().to_string(),
            "controller_values": controller_values,
        })
    }

    /// Builds the instance JSON view handed to the rhai scripts during a test run.
    fn build_test_instance(&self, test: &VynilTest) -> serde_json::Value {
        let mut instance_json = serde_json::json!({
            "metadata": {
                "name": test.instance.name,
                "namespace": test.instance.namespace,
            },
            "spec": {
                "category": self.package.metadata.category,
                "package": self.package.metadata.name,
                "jukebox": jukebox_of(&test.instance),
            },
            "status": {},
        });
        if let Some(opts) = &test.instance.options
            && let Some(spec) = instance_json
                .get_mut("spec")
                .and_then(serde_json::Value::as_object_mut)
        {
            spec.insert(
                "options".to_string(),
                serde_json::Value::Object(opts.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            );
        }
        instance_json
    }

    /// Reads all .yml/.yaml files in `dir`, parses multi-doc YAML,
    /// and yields (kind, `serde_json::Value`, filename) for each document
    /// matching our apiVersion.
    fn scan_yaml_dir(dir: &Path) -> common::Result<Vec<(String, serde_json::Value, String)>> {
        let mut results = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            match path.extension().and_then(|e| e.to_str()) {
                Some("yml" | "yaml") => {}
                _ => continue,
            }
            let display = path.display().to_string();
            let content = std::fs::read_to_string(&path)?;
            for de in serde_yaml::Deserializer::from_str(&content) {
                let json: serde_json::Value = serde::Deserialize::deserialize(de)
                    .map_err(|e| common::Error::YamlError(format!("{display}: {e}")))?;
                let api_version = json.get("apiVersion").and_then(|v| v.as_str()).map(String::from);
                let kind = json.get("kind").and_then(|v| v.as_str()).map(String::from);
                if api_version.as_deref() != Some(API_VERSION) {
                    continue;
                }
                if let Some(kind) = kind {
                    results.push((kind, json, display.clone()));
                }
            }
        }
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::lint::finding::{ObjectRef, Severity};
    use serde_json::{Value, json};
    use std::{cell::Cell, fmt::Write as _, fs};

    const PACKAGE_YAML: &str = "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: demo\n  category: core\n  description: demo package\n  type: tenant\n  features: []\nrequirements: []\n";

    /// Installation qui crée un unique `ConfigMap` `app/web`.
    const INSTALL_ONE_CONFIGMAP: &str = r#"fn run(instance, context) {
    let h = k8s_resource("configmaps", "app");
    h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{ name: "web", namespace: "app" } });
}
"#;

    /// Test sans asserts : l'installation et le lint sont les seules sources de lignes.
    fn plain_test(name: &str) -> String {
        format!(
            "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Test\nmetadata:\n  name: {name}\ninstance:\n  name: demo\n  namespace: app\n"
        )
    }

    /// Test dont l'unique assert vérifie que `app/web` existe.
    fn test_with_web_assert() -> String {
        format!(
            "{}asserts:\n  - name: has-web\n    matcher: all\n    selector:\n      kind: ConfigMap\n      name: web\n      namespace: app\n",
            plain_test("default")
        )
    }

    /// Lint qui signale une erreur par objet reçu.
    const LINT_ERROR_PER_OBJECT: &str = r#"fn lint(objs, ctx) {
    let out = [];
    for obj in objs.all {
        out.push(#{
            rule: "no-web", severity: "error",
            object: #{ apiVersion: obj.apiVersion, kind: obj.kind, namespace: obj.metadata.namespace, name: obj.metadata.name },
            message: "web is forbidden"
        });
    }
    out
}
"#;

    struct Fixture {
        _root: tempfile::TempDir,
        package: PathBuf,
        scripts: PathBuf,
        lint: PathBuf,
    }

    /// Package de test : `package.yaml`, `scripts/` (context et install), `tests/`, et une
    /// distribution de lint optionnelle. Le répertoire de scripts de la distribution est vide.
    fn fixture(tests: &[(&str, String)], install: &str, lint: Option<&str>) -> Fixture {
        let root = tempfile::tempdir().expect("répertoire temporaire");
        let package = root.path().join("package");
        let scripts = package.join("scripts");
        let tests_dir = package.join("tests");
        let agent_scripts = root.path().join("agent-scripts");
        let lint_dir = root.path().join("distro");
        for dir in [&scripts, &tests_dir, &agent_scripts.join("lib"), &lint_dir] {
            fs::create_dir_all(dir).expect("création de répertoire");
        }
        fs::write(package.join("package.yaml"), PACKAGE_YAML).expect("package.yaml");
        fs::write(scripts.join("context.rhai"), "fn run(instance, args) { #{} }").expect("context.rhai");
        fs::write(scripts.join("install.rhai"), install).expect("install.rhai");
        for (file, body) in tests {
            fs::write(tests_dir.join(file), body).expect("fichier de test");
        }
        if let Some(src) = lint {
            fs::write(lint_dir.join("lint.rhai"), src).expect("lint.rhai");
        }
        Fixture {
            _root: root,
            package,
            scripts: agent_scripts,
            lint: lint_dir,
        }
    }

    fn handler(fx: &Fixture) -> TestHandler {
        TestHandler::new(
            fx.package.clone(),
            fx.scripts.clone(),
            fx.package.clone(),
            fx.scripts.clone(),
            None,
        )
        .expect("chargement du handler")
    }

    fn sink() -> Arc<Mutex<Vec<Dynamic>>> {
        Arc::default()
    }

    /// Document JSON du collecteur : `tests` (noms et asserts) et `suppressions`.
    fn report(h: &TestHandler) -> Value {
        serde_json::from_str(&h.results.to_json()).expect("JSON du collecteur")
    }

    fn assert_names(test: &Value) -> Vec<String> {
        test["asserts"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x["name"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn value_script_sees_the_test_instance() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let mut pkg = fs::read_to_string(fx.package.join("package.yaml")).expect("package.yaml");
        pkg.push_str("value_script: \"if instance.metadata.name != \\\"demo\\\" { throw \\\"no instance\\\"; } #{ ok: true }\"\n");
        fs::write(fx.package.join("package.yaml"), pkg).expect("package.yaml");
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let doc = report(&h);
        let row = &doc["tests"][0]["asserts"][0];
        assert_eq!(row["name"], "value_script");
        assert_eq!(row["passed"], true, "{row}");
    }

    #[test]
    fn value_script_does_not_see_args() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let mut pkg = fs::read_to_string(fx.package.join("package.yaml")).expect("package.yaml");
        pkg.push_str("value_script: \"if is_def_var(\\\"args\\\") { throw \\\"args leaked\\\"; } #{}\"\n");
        fs::write(fx.package.join("package.yaml"), pkg).expect("package.yaml");
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let row = &report(&h)["tests"][0]["asserts"][0];
        assert_eq!(row["name"], "value_script");
        assert_eq!(row["passed"], true, "{row}");
    }

    #[test]
    fn instance_script_escapes_names() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let h = handler(&fx);
        let mut test = h.resolve_test("default", false).expect("test");
        test.instance.name = "a\"b\\c\nd".to_string();
        assert_eq!(
            h.instance_script(&test),
            "let instance = get_tenant_instance(\"app\", \"a\\\"b\\\\c\\nd\");"
        );
    }

    #[test]
    fn lint_rows_follow_asserts() {
        let fx = fixture(
            &[("default.yaml", test_with_web_assert())],
            INSTALL_ONE_CONFIGMAP,
            Some(LINT_ERROR_PER_OBJECT),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_test("default", &sink());
        let doc = report(&h);
        let test = &doc["tests"][0];
        assert_eq!(assert_names(test), ["has-web", "lint:no-web"]);
        assert_eq!(test["asserts"][0]["passed"], true);
        assert_eq!(test["asserts"][1]["passed"], false);
    }

    #[test]
    fn lint_skipped_when_install_fails() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            "fn run(instance, context) { throw \"install broke\"; }\n",
            Some(LINT_ERROR_PER_OBJECT),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_test("default", &sink());
        let doc = report(&h);
        let asserts = &doc["tests"][0]["asserts"];
        assert_eq!(asserts.as_array().map(Vec::len), Some(1));
        assert_eq!(asserts[0]["name"], "execution");
        assert_eq!(asserts[0]["passed"], false);
    }

    #[test]
    fn lint_sees_own_objects_in_all_lane() {
        let fx = fixture(
            &[
                ("first.yaml", plain_test("first")),
                ("second.yaml", plain_test("second")),
            ],
            INSTALL_ONE_CONFIGMAP,
            Some(
                r#"fn lint(objs, ctx) {
    [#{
        rule: "count", severity: "warn",
        object: #{ apiVersion: "v1", kind: "Count", name: "all" },
        message: "objects=" + objs.all.len()
    }]
}
"#,
            ),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_all_tests();
        let doc = report(&h);
        for test in doc["tests"].as_array().into_iter().flatten() {
            let message = test["asserts"][0]["message"].as_str().unwrap_or_default();
            assert!(message.ends_with("objects=1"), "{message}");
        }
    }

    #[test]
    fn suppressed_finding_is_inventoried() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_ONE_CONFIGMAP,
            Some(
                r#"fn lint(objs, ctx) {
    [#{
        rule: "no-web", severity: "error",
        object: #{ apiVersion: "v1", kind: "ConfigMap", namespace: "app", name: "web" },
        message: "web is forbidden",
        suppressed: true, reason: "legacy"
    }]
}
"#,
            ),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_test("default", &sink());
        assert_eq!(assert_names(&report(&h)["tests"][0]), Vec::<String>::new());
        let suppressions = h.results.suppressions();
        assert_eq!(suppressions.len(), 1);
        assert_eq!(suppressions[0].test, "default");
        assert_eq!(suppressions[0].rule, "no-web");
        assert_eq!(suppressions[0].reason.as_deref(), Some("legacy"));
    }

    #[test]
    fn no_with_lint_leaves_behaviour_unchanged() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_ONE_CONFIGMAP,
            Some(LINT_ERROR_PER_OBJECT),
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        h.run_suite_lint();
        let doc = report(&h);
        assert_eq!(assert_names(&doc["tests"][0]), Vec::<String>::new());
        assert_eq!(doc["tests"].as_array().map(Vec::len), Some(1));
        assert!(doc.get("suppressions").is_none());
    }

    #[test]
    fn suite_hook_adds_one_suite_record() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_ONE_CONFIGMAP,
            Some(
                r#"fn lint_suite(ctx) {
    [#{
        rule: "suite-size", severity: "error",
        object: #{ apiVersion: "v1", kind: "Suite", name: "all" },
        message: "suite checked"
    }]
}
"#,
            ),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_all_tests();
        h.run_suite_lint();
        let doc = report(&h);
        let suite = &doc["tests"][1];
        assert_eq!(suite["test_name"], "(suite)");
        assert_eq!(assert_names(suite), ["lint:suite-size"]);
        assert_eq!(suite["asserts"][0]["passed"], false);
    }

    #[test]
    fn suite_hook_without_lint_adds_nothing() {
        // Sans `with_lint`, `run_suite_lint` ne produit aucun enregistrement.
        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, None);
        let mut h = handler(&fx);
        h.run_suite_lint();
        assert_eq!(report(&h)["tests"].as_array().map(Vec::len), Some(0));
    }
    /// Installation qui crée un `Deployment`, un `ConfigMap` et un `Secret` ; seuls les deux
    /// premiers sont déclarés par `set_status_scalables` et `set_status_befores`.
    const INSTALL_SECTIONED: &str = r#"fn run(instance, context) {
    let deploys = k8s_resource("deployments", "app");
    deploys.create(#{ apiVersion: "apps/v1", kind: "Deployment", metadata: #{ name: "web", namespace: "app" } });
    let cms = k8s_resource("configmaps", "app");
    cms.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{ name: "cfg", namespace: "app" } });
    let secrets = k8s_resource("secrets", "app");
    secrets.create(#{ apiVersion: "v1", kind: "Secret", metadata: #{ name: "loose", namespace: "app" } });
    instance.set_status_scalables([#{ apiVersion: "apps/v1", kind: "Deployment", name: "web", namespace: "app" }]);
    instance.set_status_befores([#{ apiVersion: "v1", kind: "ConfigMap", name: "cfg", namespace: "app" }]);
}
"#;

    /// Lint qui constate chaque objet de `objs.scalables` puis chaque objet de `objs.unsectioned`.
    const LINT_SCALABLES_AND_UNSECTIONED: &str = r#"fn lint(objs, ctx) {
    let out = [];
    for obj in objs.scalables {
        out.push(#{
            rule: "scalable", severity: "error",
            object: #{ apiVersion: obj.apiVersion, kind: obj.kind, namespace: obj.metadata.namespace, name: obj.metadata.name },
            message: "scalable seen"
        });
    }
    for obj in objs.unsectioned {
        out.push(#{
            rule: "unsectioned", severity: "error",
            object: #{ apiVersion: obj.apiVersion, kind: obj.kind, namespace: obj.metadata.namespace, name: obj.metadata.name },
            message: "unsectioned seen"
        });
    }
    out
}
"#;

    #[test]
    fn lint_sections_follow_what_the_package_declared() {
        let fx = fixture(
            &[("default.yaml", plain_test("default"))],
            INSTALL_SECTIONED,
            Some(LINT_SCALABLES_AND_UNSECTIONED),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_test("default", &sink());
        let doc = report(&h);
        let test = &doc["tests"][0];
        assert_eq!(assert_names(test), ["lint:scalable", "lint:unsectioned"]);
        assert_eq!(test["asserts"][0]["description"], "Deployment app/web");
        assert_eq!(test["asserts"][1]["description"], "Secret app/loose");
    }

    #[test]
    fn an_unreadable_status_fails_a_lint_sections_row() {
        let created =
            vec![rhai::serde::to_dynamic(serde_json::json!({
            "apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "web", "namespace": "app"}
        }))
        .expect("objet convertible")];
        let (sections, row) = lint_sections(&created, Err("unknown function".to_string()));
        let row = row.expect("une ligne lint:sections");
        assert_eq!(row.name, "lint:sections");
        assert!(!row.passed);
        assert!(row.message.contains("unknown function"));
        assert!(sections.scalables.is_empty());
        assert_eq!(sections.unsectioned.len(), 1);
        let (_, none) = lint_sections(&created, Ok(Dynamic::from(rhai::Map::new())));
        assert!(none.is_none(), "un statut lu sans section n'est pas une erreur");
    }

    /// Constat `no-web` sur le `ConfigMap` `app/web`, pour la règle et le message donnés.
    fn finding(rule: &str, message: &str) -> Finding {
        Finding {
            rule: rule.to_string(),
            severity: Severity::Error,
            object: ObjectRef {
                api_version: "v1".to_string(),
                kind: "ConfigMap".to_string(),
                namespace: Some("app".to_string()),
                name: "web".to_string(),
            },
            path: None,
            message: message.to_string(),
            source: None,
            suppressed: false,
            reason: None,
            origin: None,
        }
    }

    /// Lint qui signale, pour chaque test, un constat dont le message est son nom ; `second` le
    /// signale supprimé. `lint_suite` signale une fois.
    const LINT_TWO_TESTS_AND_SUITE: &str = r#"fn lint(objs, ctx) {
    let name = ctx.test.name;
    let found = #{
        rule: "no-web", severity: "error",
        object: #{ apiVersion: "v1", kind: "ConfigMap", namespace: "app", name: "web" },
        message: name
    };
    if name == "second" {
        found.suppressed = true;
        found.reason = "legacy";
    }
    [found]
}
fn lint_suite(ctx) {
    [#{
        rule: "suite-size", severity: "error",
        object: #{ apiVersion: "v1", kind: "Suite", name: "all" },
        message: "suite"
    }]
}
"#;

    /// `fix` qui ajoute à `pkg["trace"]` la règle et le nombre de constats reçus.
    const FIX_TRACE: &str = r#"fn lint(objs, ctx) { [] }

fn fix(rule, findings, pkg) {
    let prev = pkg["trace"];
    let trace = if type_of(prev) == "string" { prev } else { "" };
    pkg["trace"] = trace + rule + ":" + findings.len().to_string() + ";";
    #{ status: "applied", pkg: pkg }
}
"#;

    /// `fix` qui refuse `a-rule`, lève sur `b-rule`, et applique `c-rule` en posant `fixed`.
    const FIX_MIXED: &str = r#"fn lint(objs, ctx) { [] }

fn fix(rule, findings, pkg) {
    if rule == "a-rule" { return #{ status: "not_applicable", message: "rien à retirer" }; }
    if rule == "b-rule" { throw "boom"; }
    pkg["fixed"] = rule;
    #{ status: "applied", pkg: pkg }
}
"#;

    #[test]
    fn findings_are_kept_across_tests_and_the_suite() {
        let fx = fixture(
            &[
                ("first.yaml", plain_test("first")),
                ("second.yaml", plain_test("second")),
            ],
            INSTALL_ONE_CONFIGMAP,
            Some(LINT_TWO_TESTS_AND_SUITE),
        );
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.run_all_tests();
        h.run_suite_lint();
        let messages: Vec<&str> = h.findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(messages, ["first", "second", "suite"]);
        assert!(!h.findings[0].suppressed);
        assert!(h.findings[1].suppressed, "le constat supprimé est gardé");
        assert_eq!(h.findings[2].rule, "suite-size");
    }

    #[test]
    fn fixes_run_once_per_rule_in_alphabetical_order() {
        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some(FIX_TRACE));
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.findings = vec![
            finding("b-rule", "un"),
            finding("a-rule", "deux"),
            finding("b-rule", "trois"),
        ];
        let doc: YamlDoc = "k: v\n".parse().expect("YAML");
        let report = h.run_fixes(&doc);
        let steps: Vec<(&str, FixStatus)> =
            report.steps.iter().map(|s| (s.rule.as_str(), s.status)).collect();
        assert_eq!(steps, [
            ("a-rule", FixStatus::Applied),
            ("b-rule", FixStatus::Applied)
        ]);
        assert!(report.changed);
        let yaml = report.package.to_yaml_string().expect("encodage");
        assert!(yaml.contains("a-rule:1;b-rule:2;"), "{yaml}");
    }

    #[test]
    fn a_fix_that_does_not_apply_leaves_the_document_alone() {
        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some(FIX_MIXED));
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        h.findings = vec![
            finding("a-rule", "x"),
            finding("b-rule", "y"),
            finding("c-rule", "z"),
        ];
        let doc: YamlDoc = "k: v\n".parse().expect("YAML");
        let report = h.run_fixes(&doc);
        let statuses: Vec<FixStatus> = report.steps.iter().map(|s| s.status).collect();
        assert_eq!(statuses, [
            FixStatus::NotApplicable,
            FixStatus::Failed,
            FixStatus::Applied
        ]);
        assert_eq!(report.steps[0].message, "rien à retirer");
        assert!(
            report.steps[1].message.contains("boom"),
            "{}",
            report.steps[1].message
        );
        assert!(report.changed);
        let yaml = report.package.to_yaml_string().expect("encodage");
        assert!(yaml.contains("fixed: c-rule"), "{yaml}");
        assert!(!yaml.contains("a-rule") && !yaml.contains("b-rule"), "{yaml}");
    }

    #[test]
    fn no_findings_means_no_fixes() {
        let doc: YamlDoc = "k: v\n".parse().expect("YAML");
        let bare_fx = fixture(&[], INSTALL_ONE_CONFIGMAP, None);
        let bare = handler(&bare_fx).run_fixes(&doc);
        assert!(bare.steps.is_empty());
        assert!(!bare.changed);
        assert_eq!(bare.package.to_yaml_string(), doc.to_yaml_string());

        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some(FIX_TRACE));
        let h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        let report = h.run_fixes(&doc);
        assert!(report.steps.is_empty());
        assert!(!report.changed);
        assert_eq!(report.package.to_yaml_string(), doc.to_yaml_string());
    }

    /// `hint` qui répond `hint <règle> <nombre de constats>` ; pour `c-rule` il lève, pour
    /// vérifier que le script n'est pas appelé.
    const HINT_ECHO: &str = r#"fn lint(objs, ctx) { [] }

fn hint(rule, findings, pkg) {
    if rule == "c-rule" { throw "hint called for c-rule"; }
    "hint " + rule + " " + findings.len().to_string()
}
"#;

    #[test]
    fn hints_skip_fixed_rules_and_fully_suppressed_rules() {
        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some(HINT_ECHO));
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        let mut suppressed = finding("c-rule", "z");
        suppressed.suppressed = true;
        h.findings = vec![finding("a-rule", "x"), finding("b-rule", "y"), suppressed];
        let doc: YamlDoc = "k: v\n".parse().expect("YAML");
        let steps = h.run_hints(&doc, &["a-rule".to_string()]);
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0].rule, "b-rule");
        assert_eq!(steps[0].outcome, HintOutcome::Text("hint b-rule 1".to_string()));
    }

    #[test]
    fn the_finding_count_ignores_suppressed_findings() {
        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some(HINT_ECHO));
        let mut h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        let mut suppressed = finding("b-rule", "z");
        suppressed.suppressed = true;
        h.findings = vec![finding("a-rule", "x"), finding("a-rule", "y"), suppressed];
        assert_eq!(h.finding_count(), 2);

        let bare_fx = fixture(&[], INSTALL_ONE_CONFIGMAP, None);
        assert_eq!(handler(&bare_fx).finding_count(), 0);
    }

    #[test]
    fn a_suite_only_distribution_reads_no_status() {
        let ctx = json!({"package": {"name": "demo"}, "test": {"name": "default"}});
        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some("fn lint_suite(ctx) { [] }\n"));
        let h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        let lint = h.lint.as_ref().expect("voie lint");
        let read = Cell::new(false);
        let outcome = lint_test_lane(lint, &[], &ctx, || {
            read.set(true);
            Err("statut illisible".to_string())
        });
        assert!(!read.get(), "le statut ne doit pas être lu sans hook `lint`");
        assert!(outcome.rows.is_empty(), "{:?}", outcome.rows);
        assert!(outcome.suppressions.is_empty(), "{:?}", outcome.suppressions);
        assert!(outcome.findings.is_empty(), "{:?}", outcome.findings);

        let fx = fixture(&[], INSTALL_ONE_CONFIGMAP, Some("fn lint(objs, ctx) { [] }\n"));
        let h = handler(&fx).with_lint(&fx.lint, None).expect("lint configuré");
        let lint = h.lint.as_ref().expect("voie lint");
        let read = Cell::new(false);
        let outcome = lint_test_lane(lint, &[], &ctx, || {
            read.set(true);
            Err("statut illisible".to_string())
        });
        assert!(read.get(), "le statut doit être lu avec un hook `lint`");
        assert_eq!(outcome.rows.len(), 1, "{:?}", outcome.rows);
        assert_eq!(outcome.rows[0].name, "lint:sections");
        assert!(!outcome.rows[0].passed);
    }

    // ── Contexte d'asserts ──────────────────────────────────────────────────

    /// Comme `fixture`, avec le `context.rhai` donné à la place du contexte vide.
    fn fixture_with_context(tests: &[(&str, String)], context: &str, install: &str) -> Fixture {
        let fx = fixture(tests, install, None);
        fs::write(fx.package.join("scripts").join("context.rhai"), context).expect("context.rhai");
        fx
    }

    /// `ctx::run` rend une carte portant toutes les clés du contexte réel d'un paquet.
    const CONTEXT_FULL: &str = r#"fn run(instance, args) {
    #{
        instance: #{
            name: instance.metadata.name,
            namespace: instance.metadata.namespace,
            appslug: "from-context",
            labels: #{ app: "from-context" }
        },
        values: #{ name: "alpha" },
        defaults: #{ replicas: 3 },
        cluster: #{ ha: true },
        tenant: #{ name: "acme" },
        controller: #{ flavour: "vanilla" }
    }
}
"#;

    /// Installation aux nom et labels littéraux : seul un assert rendu sur `CONTEXT_FULL` les retrouve.
    const INSTALL_LITERAL_CM: &str = r#"fn run(instance, context) {
    let h = k8s_resource("configmaps", "app");
    h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{
        name: "cm-alpha", namespace: "app",
        labels: #{ tenant: "acme", ha: "true", replicas: "3", flavour: "vanilla" }
    } });
}
"#;

    /// Test `default` dont l'instance est `instance_yaml` et les asserts `asserts_yaml`.
    fn test_doc(instance_yaml: &str, asserts_yaml: &str) -> String {
        format!(
            "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Test\nmetadata:\n  name: default\ninstance:\n{instance_yaml}{asserts_yaml}"
        )
    }

    const DEMO_INSTANCE: &str = "  name: demo\n  namespace: app\n";

    /// Lignes enregistrées du premier test du collecteur.
    fn rows(h: &TestHandler) -> Vec<Value> {
        report(h)["tests"][0]["asserts"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn asserts_resolve_against_the_real_context() {
        let asserts = "asserts:\n  - name: from-context\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: \"cm-{{values.name}}\"\n      namespace: app\n    value:\n      metadata:\n        labels:\n          tenant: \"{{tenant.name}}\"\n          ha: \"{{cluster.ha}}\"\n          replicas: \"{{defaults.replicas}}\"\n          flavour: \"{{controller.flavour}}\"\n";
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(DEMO_INSTANCE, asserts))],
            CONTEXT_FULL,
            INSTALL_LITERAL_CM,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "from-context", "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    #[test]
    fn base_instance_keys_win_over_context_instance() {
        let slug = appslug("demo", "web");
        let install = format!(
            r#"fn run(instance, context) {{
    let h = k8s_resource("configmaps", "app");
    h.create(#{{ apiVersion: "v1", kind: "ConfigMap", metadata: #{{
        name: "{slug}-big", namespace: "app", labels: #{{ app: "from-context", pkg: "demo" }}
    }} }});
}}
"#
        );
        let instance = "  name: web\n  namespace: app\n  options:\n    size: big\n";
        let asserts = "asserts:\n  - name: base-wins\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: \"{{instance.appslug}}-{{instance.options.size}}\"\n      namespace: \"{{instance.namespace}}\"\n    value:\n      metadata:\n        labels:\n          app: \"{{instance.labels.app}}\"\n          pkg: \"{{package.metadata.name}}\"\n";
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(instance, asserts))],
            CONTEXT_FULL,
            &install,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    #[test]
    fn testset_asserts_see_real_context_and_var() {
        let testset = "apiVersion: vinyl.solidite.fr/v1beta1\nkind: TestSet\nmetadata:\n  name: suffixed\nvariables:\n  suffix:\n    type: string\n    default: none\nasserts:\n  - name: suffixed-cm\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: \"cm-{{values.name}}-{{var.suffix}}\"\n      namespace: app\n".to_string();
        let test = test_doc(
            DEMO_INSTANCE,
            "testSets:\n  - testSet: suffixed\n    variables:\n      suffix: beta\n",
        );
        let install = r#"fn run(instance, context) {
    let h = k8s_resource("configmaps", "app");
    h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{ name: "cm-alpha-beta", namespace: "app" } });
}
"#;
        let fx = fixture_with_context(
            &[("default.yaml", test), ("suffixed.yaml", testset)],
            CONTEXT_FULL,
            install,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "suffixed-cm", "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    #[test]
    fn non_map_context_keeps_package_and_instance() {
        let slug = appslug("demo", "web");
        let asserts = "asserts:\n  - name: base-only\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: \"{{instance.appslug}}\"\n      namespace: \"{{instance.namespace}}\"\n    value:\n      metadata:\n        labels:\n          pkg: \"{{package.metadata.name}}\"\n";
        let install = format!(
            r#"fn run(instance, context) {{
    let h = k8s_resource("configmaps", "app");
    h.create(#{{ apiVersion: "v1", kind: "ConfigMap", metadata: #{{ name: "{slug}", namespace: "app", labels: #{{ pkg: "demo" }} }} }});
}}
"#
        );
        let fx = fixture_with_context(
            &[(
                "default.yaml",
                test_doc("  name: web\n  namespace: app\n", asserts),
            )],
            "fn run(instance, args) { () }\n",
            &install,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    #[test]
    fn unknown_assert_variable_fails_after_install() {
        let asserts = "asserts:\n  - name: missing\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: \"{{values.missing}}\"\n";
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(DEMO_INSTANCE, asserts))],
            CONTEXT_FULL,
            INSTALL_LITERAL_CM,
        );
        let mut h = handler(&fx);
        let created = sink();
        h.run_test("default", &created);
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "execution", "{rows:?}");
        assert_eq!(rows[0]["passed"], false, "{rows:?}");
        let message = rows[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains("values.missing"), "{message}");
        assert_eq!(created.lock().map(|o| o.len()).unwrap_or_default(), 1);
    }

    // ── Nodes de l'instance ─────────────────────────────────────────────────

    /// `cluster.ha` dérivé du nombre de Nodes listés, comme `build_context.rhai`.
    const CONTEXT_HA_FROM_NODES: &str = r#"fn run(instance, args) {
    let nodes = k8s_resource("Node").list_meta().items.map(|c| c.metadata.name);
    #{ cluster: #{ ha: nodes.len() > 1 } }
}
"#;

    /// Installation qui crée `app/ha` seulement quand `cluster.ha`.
    const INSTALL_HA_ONLY: &str = r#"fn run(instance, context) {
    if context.cluster.ha {
        let h = k8s_resource("configmaps", "app");
        h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{ name: "ha", namespace: "app" } });
    }
}
"#;

    /// Résultat `(passed, rows)` d'un test à l'unique assert `ha-cm` (`matcher` donné) sur les `nodes` donnés.
    fn run_ha_test(nodes: &str, matcher: &str) -> (bool, Vec<Value>) {
        let instance = format!("{DEMO_INSTANCE}  nodes: {nodes}\n");
        let asserts = format!(
            "asserts:\n  - name: ha-cm\n    matcher: {matcher}\n    selector:\n      kind: ConfigMap\n      name: ha\n      namespace: app\n"
        );
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(&instance, &asserts))],
            CONTEXT_HA_FROM_NODES,
            INSTALL_HA_ONLY,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        let passed = rows.len() == 1 && rows[0]["name"] == "ha-cm" && rows[0]["passed"] == true;
        (passed, rows)
    }

    #[test]
    fn several_nodes_make_the_cluster_ha() {
        let (passed, rows) = run_ha_test("[m1, w1]", "\n      exact: 1");
        assert!(passed, "{rows:?}");
    }

    #[test]
    fn a_single_node_is_not_ha() {
        let (passed, rows) = run_ha_test("[m1]", "none");
        assert!(passed, "{rows:?}");
        // Sans Nodes du tout, `none` passerait aussi : vérifier que deux Nodes font bien échouer `none`.
        let (passed, rows) = run_ha_test("[m1, w1]", "none");
        assert!(!passed, "{rows:?}");
    }

    /// `(kind, metadata.name)` des mocks k8s d'un test résolu.
    fn mock_kinds_and_names(test: &VynilTest) -> Vec<(String, String)> {
        let mocks = test
            .mocks
            .as_ref()
            .and_then(|m| m.kubernetes.clone())
            .unwrap_or_default();
        mocks
            .iter()
            .map(|d| {
                let v: Value = serde_json::to_value(d).expect("mock sérialisable");
                (
                    v["kind"].as_str().unwrap_or_default().to_string(),
                    v["metadata"]["name"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn node_mocks_precede_the_virtual_instance_without_duplicates() {
        let instance = format!("{DEMO_INSTANCE}  nodes: [m1, w1, w1]\n");
        let mocks = "mocks:\n  kubernetes:\n    - apiVersion: v1\n      kind: Node\n      metadata:\n        name: m1\n";
        let fx = fixture(
            &[("default.yaml", test_doc(&instance, mocks))],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let test = handler(&fx).get_templated_test("default").expect("test résolu");
        let pairs = mock_kinds_and_names(&test);
        let expected = [("Node", "m1"), ("Node", "w1"), ("TenantInstance", "demo")]
            .map(|(k, n)| (k.to_string(), n.to_string()));
        assert_eq!(pairs, expected);
    }

    #[test]
    fn an_empty_node_name_is_rejected() {
        let instance = format!("{DEMO_INSTANCE}  nodes: [m1, \"\"]\n");
        let fx = fixture(
            &[("default.yaml", test_doc(&instance, ""))],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let mut h = handler(&fx);
        let err = h.get_templated_test("default").expect_err("nom vide rejeté");
        assert!(
            err.to_string().ends_with("instance.nodes: empty node name"),
            "{err}"
        );
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "execution");
        let message = rows[0]["message"].as_str().unwrap_or_default();
        assert!(message.ends_with("instance.nodes: empty node name"), "{message}");
    }

    // ── Répertoire de configuration du test ─────────────────────────────────

    /// `cluster` lu de `agent.yaml` comme `build_context.rhai` : `ha` absent → nombre de Nodes.
    const CONTEXT_AGENT_YAML: &str = r#"fn run(instance, args) {
    let path = `${args.config_dir}/agent.yaml`;
    let cfg = if is_file(path) { yaml_decode(file_read(path)) } else { #{} };
    if !("ha" in cfg.keys()) {
        cfg["ha"] = k8s_resource("Node").list_meta().items.len() > 1;
    }
    #{ cluster: cfg }
}
"#;

    /// Écrit `files` (chemin relatif à `tests/`, contenu) dans le package de la fixture.
    fn write_test_files(fx: &Fixture, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let path = fx.package.join("tests").join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("dossier de test");
            }
            fs::write(path, body).expect("fichier de test");
        }
    }

    /// Lance le test `default` (un seul Node, assert `ha-cm` au `matcher` donné) avec
    /// `config_dir` optionnel ; rend `(passed, rows)`.
    fn run_config_dir_test(config_dir: Option<&str>, matcher: &str) -> (bool, Vec<Value>) {
        let dir = config_dir
            .map(|d| format!("  config_dir: \"{d}\"\n"))
            .unwrap_or_default();
        let instance = format!("{DEMO_INSTANCE}  nodes: [m1]\n{dir}");
        let asserts = format!(
            "asserts:\n  - name: ha-cm\n    matcher: {matcher}\n    selector:\n      kind: ConfigMap\n      name: ha\n      namespace: app\n"
        );
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(&instance, &asserts))],
            CONTEXT_AGENT_YAML,
            INSTALL_HA_ONLY,
        );
        write_test_files(&fx, &[("ha/agent.yaml", "ha: true\n")]);
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        let passed = rows.len() == 1 && rows[0]["name"] == "ha-cm" && rows[0]["passed"] == true;
        (passed, rows)
    }

    #[test]
    fn config_dir_agent_yaml_drives_the_cluster() {
        let (passed, rows) = run_config_dir_test(Some("ha"), "\n      exact: 1");
        assert!(passed, "{rows:?}");
        // Sans `config_dir`, le Node unique laisse `cluster.ha` à `false`.
        let (passed, rows) = run_config_dir_test(None, "none");
        assert!(passed, "{rows:?}");
    }

    #[test]
    fn config_dir_resolves_rhai_modules() {
        let install = r#"fn run(instance, context) {
    import "extra" as extra;
    let h = k8s_resource("configmaps", "app");
    h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{ name: extra::name(), namespace: "app" } });
}
"#;
        let instance = format!("{DEMO_INSTANCE}  config_dir: cfg\n");
        let asserts = "asserts:\n  - name: from-module\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: from-config\n      namespace: app\n";
        let fx = fixture(&[("default.yaml", test_doc(&instance, asserts))], install, None);
        write_test_files(&fx, &[("cfg/extra.rhai", "fn name() { \"from-config\" }\n")]);
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    /// Lignes d'un test `default` dont `instance.config_dir` vaut `config_dir`, et taille du sink.
    fn run_with_config_dir(config_dir: &str) -> (Vec<Value>, usize) {
        let instance = format!("{DEMO_INSTANCE}  config_dir: \"{config_dir}\"\n");
        let fx = fixture(
            &[("default.yaml", test_doc(&instance, ""))],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let mut h = handler(&fx);
        let created = sink();
        h.run_test("default", &created);
        let count = created.lock().map(|o| o.len()).unwrap_or_default();
        (rows(&h), count)
    }

    #[test]
    fn a_config_dir_escaping_tests_is_rejected() {
        for dir in ["/etc", "../scripts", "ha/../../scripts", ".", ""] {
            let (rows, created) = run_with_config_dir(dir);
            assert_eq!(rows.len(), 1, "{dir}: {rows:?}");
            assert_eq!(rows[0]["name"], "execution", "{dir}: {rows:?}");
            let message = rows[0]["message"].as_str().unwrap_or_default();
            let expected = format!("instance.config_dir: '{dir}' must be a relative path inside tests/");
            assert!(message.ends_with(&expected), "{dir}: {message}");
            assert_eq!(created, 0, "{dir}: aucun script ne doit tourner");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_config_dir_symlinked_outside_tests_is_rejected() {
        let instance = |dir: &str| format!("{DEMO_INSTANCE}  config_dir: {dir}\n");
        let fx = fixture(
            &[
                (
                    "out.yaml",
                    test_doc(&instance("out"), "").replace("name: default", "name: out"),
                ),
                (
                    "alias.yaml",
                    test_doc(&instance("alias"), "").replace("name: default", "name: alias"),
                ),
            ],
            INSTALL_ONE_CONFIGMAP,
            None,
        );
        let tests_dir = fx.package.join("tests");
        let outside = fx.package.parent().expect("racine de la fixture").join("outside");
        fs::create_dir_all(&outside).expect("dossier extérieur");
        fs::create_dir_all(tests_dir.join("real")).expect("dossier de tests/");
        std::os::unix::fs::symlink(&outside, tests_dir.join("out")).expect("lien vers l'extérieur");
        std::os::unix::fs::symlink(tests_dir.join("real"), tests_dir.join("alias")).expect("lien interne");
        let mut h = handler(&fx);

        let created = sink();
        h.run_test("out", &created);
        let doc = report(&h);
        let out = &doc["tests"][0]["asserts"];
        assert_eq!(out.as_array().map(Vec::len), Some(1), "{out}");
        assert_eq!(out[0]["name"], "execution", "{out}");
        let message = out[0]["message"].as_str().unwrap_or_default();
        assert!(
            message.ends_with("instance.config_dir: 'out' resolves outside tests/"),
            "{message}"
        );
        assert_eq!(created.lock().map(|o| o.len()).unwrap_or_default(), 0);

        let created = sink();
        h.run_test("alias", &created);
        let doc = report(&h);
        let alias = &doc["tests"][1]["asserts"];
        assert_eq!(
            alias.as_array().map(Vec::len),
            Some(0),
            "lien interne accepté : {alias}"
        );
        assert_eq!(created.lock().map(|o| o.len()).unwrap_or_default(), 1);
    }

    #[test]
    fn a_missing_config_dir_is_rejected() {
        let (rows, created) = run_with_config_dir("nope");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "execution", "{rows:?}");
        let message = rows[0]["message"].as_str().unwrap_or_default();
        assert!(
            message.ends_with("instance.config_dir: 'nope' is not a directory"),
            "{message}"
        );
        assert_eq!(created, 0);
    }

    #[test]
    fn mocks_do_not_see_the_rhai_context() {
        let mocks = "mocks:\n  kubernetes:\n    - apiVersion: v1\n      kind: ConfigMap\n      metadata:\n        name: \"{{values.name}}\"\n        namespace: app\n";
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(DEMO_INSTANCE, mocks))],
            CONTEXT_FULL,
            INSTALL_LITERAL_CM,
        );
        let mut h = handler(&fx);
        let created = sink();
        h.run_test("default", &created);
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "execution", "{rows:?}");
        let message = rows[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains("values.name"), "{message}");
        assert_eq!(created.lock().map(|o| o.len()).unwrap_or_default(), 0);
    }

    // ── JukeBox de l'instance de test ───────────────────────────────────────

    /// `ctx::run` expose `instance.package.jukebox` depuis le `spec.jukebox` de l'instance,
    /// comme la lane install de `build_context.rhai` (`jukebox: instance.spec.jukebox`).
    /// La clé `"package"` est entre guillemets comme dans `build_context.rhai` : `package` est
    /// un mot-clé réservé de Rhai en clé de carte littérale.
    const CONTEXT_JUKEBOX: &str = r#"fn run(instance, args) {
    #{ instance: #{ "package": #{ jukebox: instance.spec.jukebox } } }
}
"#;

    /// Installation qui crée un `ConfigMap` `app/cm-<jukebox>` portant le jukebox du contexte.
    /// `["package"]` en notation indice : `package` est un mot-clé réservé de Rhai.
    const INSTALL_JUKEBOX_CM: &str = r#"fn run(instance, context) {
    let name = context.instance["package"].jukebox;
    let h = k8s_resource("configmaps", "app");
    h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{
        name: "cm-" + name, namespace: "app", labels: #{ jukebox: name }
    } });
}
"#;

    /// Assert dont le sélecteur template `{{instance.package.jukebox}}` et dont la valeur
    /// attend le jukebox littéral donné.
    fn jukebox_asserts(jukebox: &str) -> String {
        format!(
            "asserts:\n  - name: jukebox-template\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: \"cm-{{{{instance.package.jukebox}}}}\"\n      namespace: app\n    value:\n      metadata:\n        labels:\n          jukebox: \"{jukebox}\"\n"
        )
    }

    /// `(spec.jukebox de l'instance exposée aux scripts, spec.jukebox du mock virtuel)` pour
    /// une instance de test portant `instance.jukebox: {jukebox}` (vide : clé absente).
    fn jukebox_of_instances(jukebox: &str) -> (Value, Value) {
        let instance = if jukebox.is_empty() {
            DEMO_INSTANCE.to_string()
        } else {
            format!("{DEMO_INSTANCE}  jukebox: {jukebox}\n")
        };
        let fx = fixture(
            &[("default.yaml", test_doc(&instance, ""))],
            INSTALL_JUKEBOX_CM,
            None,
        );
        let h = handler(&fx);
        let exposed = h.build_test_instance(h.get_test("default").expect("test chargée"));
        let test = h.get_templated_test("default").expect("test résolue");
        let mocks = test
            .mocks
            .as_ref()
            .and_then(|m| m.kubernetes.clone())
            .expect("mocks k8s");
        let virtual_obj =
            serde_json::to_value(mocks.last().expect("instance virtuelle")).expect("mock sérialisable");
        assert_eq!(virtual_obj["kind"], "TenantInstance", "{virtual_obj}");
        (
            exposed["spec"]["jukebox"].clone(),
            virtual_obj["spec"]["jukebox"].clone(),
        )
    }

    /// Lance la voie complète avec l'instance de test donnée (vide : clé absente) et vérifie
    /// que `{{instance.package.jukebox}}` rend la valeur littérale attendue dans l'assert.
    fn run_jukebox_lane(jukebox: &str, expected: &str) {
        let instance = if jukebox.is_empty() {
            DEMO_INSTANCE.to_string()
        } else {
            format!("{DEMO_INSTANCE}  jukebox: {jukebox}\n")
        };
        let fx = fixture_with_context(
            &[("default.yaml", test_doc(&instance, &jukebox_asserts(expected)))],
            CONTEXT_JUKEBOX,
            INSTALL_JUKEBOX_CM,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["name"], "jukebox-template", "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    #[test]
    fn the_test_instance_carries_a_jukebox() {
        let (exposed, virtual_spec) = jukebox_of_instances("home-alpha");
        assert_eq!(exposed, "home-alpha");
        assert_eq!(virtual_spec, "home-alpha");
        run_jukebox_lane("home-alpha", "home-alpha");
    }

    #[test]
    fn the_jukebox_defaults_to_test() {
        let (exposed, virtual_spec) = jukebox_of_instances("");
        assert_eq!(exposed, "test");
        assert_eq!(virtual_spec, "test");
        run_jukebox_lane("", "test");
    }

    #[test]
    fn an_empty_jukebox_is_treated_as_absent() {
        let (exposed, virtual_spec) = jukebox_of_instances("\"\"");
        assert_eq!(exposed, "test");
        assert_eq!(virtual_spec, "test");
    }

    /// Lint qui ne fait que la validation de schéma de chaque objet créé.
    const LINT_SCHEMA_ONLY: &str = r#"import "render_lint_schema" as schema;

fn lint(objs, ctx) {
    let findings = [];
    for obj in objs.all {
        findings += schema::check(obj);
    }
    findings
}
"#;

    /// Installation qui rend un `TenantInstance` enfant depuis un template Handlebars portant
    /// `jukebox: {{instance.package.jukebox}}`, puis le crée.
    const INSTALL_CHILD_TENANT_INSTANCE: &str = r#"fn run(instance, context) {
    let hbs = new_hbs();
    let tpl = "apiVersion: vynil.solidite.fr/v1\nkind: TenantInstance\nmetadata:\n  name: child\n  namespace: app\nspec:\n  category: core\n  package: demo\n  jukebox: {{instance.package.jukebox}}\n";
    let text = hbs.render_from(tpl, context);
    let obj = yaml_decode(text);
    let t = k8s_resource("TenantInstance", "app");
    t.create(obj);
}
"#;

    #[test]
    fn a_child_instance_copying_the_jukebox_validates_against_the_vynil_crd() {
        let schemas = tempfile::tempdir().expect("répertoire de schémas");
        let crd = Path::new(env!("CARGO_MANIFEST_DIR")).join("../deploy/crd/crd.yaml");
        fs::copy(&crd, schemas.path().join("crd.yaml")).expect("copie de la CRD du dépôt");

        let fx = fixture_with_context(
            &[("default.yaml", test_doc(DEMO_INSTANCE, ""))],
            CONTEXT_JUKEBOX,
            INSTALL_CHILD_TENANT_INSTANCE,
        );
        fs::write(fx.lint.join("lint.rhai"), LINT_SCHEMA_ONLY).expect("lint.rhai");
        // Les bibliothèques `render_lint*` du lint viennent des scripts réels de la distribution.
        let real_scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts");
        let mut h = TestHandler::new(
            fx.package.clone(),
            real_scripts.clone(),
            fx.package.clone(),
            real_scripts,
            None,
        )
        .expect("chargement du handler")
        .with_lint(&fx.lint, Some(schemas.path()))
        .expect("lint avec validation de schéma");

        let created = sink();
        h.run_test("default", &created);
        assert_eq!(created.lock().map(|o| o.len()).unwrap_or_default(), 1);
        let rows = rows(&h);
        assert!(
            !rows.iter().any(|r| r["name"] == "execution"),
            "la voie install doit avoir tenu : {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r["name"] == "lint:schema/unknown-kind"),
            "la CRD de vynil doit être connue du registre : {rows:?}"
        );
        for row in &rows {
            if row["name"] == "lint:schema/invalid" {
                let message = row["message"].as_str().unwrap_or_default();
                assert!(!message.contains("jukebox"), "{message}");
            }
        }
    }

    // ── Labels communs posés sur les objets de l'install ────────────────────

    const SYSTEM_YAML: &str = "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: repro\n  category: test\n  description: system package\n  type: system\n  features: []\nrequirements: []\n";

    /// Installation qui crée un `ConfigMap` `name` dans `ns`, sans labels.
    fn install_cm(ns: &str, name: &str) -> String {
        format!(
            r#"fn run(instance, context) {{
    let h = k8s_resource("configmaps", "{ns}");
    h.create(#{{ apiVersion: "v1", kind: "ConfigMap", metadata: #{{ name: "{name}", namespace: "{ns}" }} }});
}}
"#
        )
    }

    /// Assert `exact: 1` sur le `ConfigMap` `cm` de `ns`, dont les labels doivent contenir `labels`.
    fn labels_assert(cm: &str, ns: &str, labels: &[(&str, &str)]) -> String {
        let mut out = format!(
            "asserts:\n  - name: labels\n    matcher:\n      exact: 1\n    selector:\n      kind: ConfigMap\n      name: {cm}\n      namespace: {ns}\n    value:\n      metadata:\n        labels:\n"
        );
        for (key, value) in labels {
            writeln!(out, "          \"{key}\": \"{value}\"").expect("écriture dans un String");
        }
        out
    }

    #[test]
    fn installed_objects_carry_the_common_labels() {
        let asserts = labels_assert("cm", "ns", &[
            ("app.kubernetes.io/managed-by", "vynil"),
            ("app.kubernetes.io/name", "repro"),
            ("app.kubernetes.io/instance", "inst"),
            ("vynil.solidite.fr/owner-namespace", "ns"),
            ("vynil.solidite.fr/owner-category", "test"),
            ("vynil.solidite.fr/owner-type", "system"),
        ]);
        let instance = "  name: inst\n  namespace: ns\n";
        let fx = fixture(
            &[("default.yaml", test_doc(instance, &asserts))],
            &install_cm("ns", "cm"),
            None,
        );
        fs::write(fx.package.join("package.yaml"), SYSTEM_YAML).expect("package.yaml système");
        let mut h = handler(&fx);
        let created = sink();
        h.run_test("default", &created);
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
        // Le dump template écrit le sink de l'appelant : les labels doivent y être.
        let objects: Vec<Value> = created
            .lock()
            .expect("sink")
            .iter()
            .map(|o| serde_json::to_value(o).expect("objet JSON"))
            .collect();
        assert_eq!(objects.len(), 1);
        assert_eq!(
            objects[0]["metadata"]["labels"]["app.kubernetes.io/managed-by"],
            "vynil"
        );
        assert_eq!(
            objects[0]["metadata"]["labels"]["vynil.solidite.fr/owner-type"],
            "system"
        );
    }

    #[test]
    fn existing_labels_are_never_overridden() {
        let install = r#"fn run(instance, context) {
    let h = k8s_resource("configmaps", "app");
    h.create(#{ apiVersion: "v1", kind: "ConfigMap", metadata: #{
        name: "cm", namespace: "app",
        labels: #{ "app.kubernetes.io/name": "custom", team: "a" }
    } });
}
"#;
        let asserts = labels_assert("cm", "app", &[
            ("app.kubernetes.io/name", "custom"),
            ("team", "a"),
            ("app.kubernetes.io/managed-by", "vynil"),
            ("app.kubernetes.io/instance", "demo"),
            ("vynil.solidite.fr/owner-type", "tenant"),
        ]);
        let fx = fixture(
            &[("default.yaml", test_doc(DEMO_INSTANCE, &asserts))],
            install,
            None,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let rows = rows(&h);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["passed"], true, "{rows:?}");
    }

    #[test]
    fn the_tenant_label_follows_the_mocked_namespace() {
        let instance = "  name: demo\n  namespace: apps-ns\n";
        let asserts = labels_assert("cm", "apps-ns", &[("vynil.solidite.fr/tenant", "acme")]);
        let mocks = "mocks:\n  kubernetes:\n    - apiVersion: v1\n      kind: Namespace\n      metadata:\n        name: apps-ns\n        labels:\n          vynil.solidite.fr/tenant: acme\n";
        let fx = fixture(
            &[("default.yaml", test_doc(instance, &format!("{asserts}{mocks}")))],
            &install_cm("apps-ns", "cm"),
            None,
        );
        let mut h = handler(&fx);
        let created = sink();
        h.run_test("default", &created);
        let first = rows(&h);
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(first[0]["passed"], true, "{first:?}");
        assert_eq!(created.lock().map(|o| o.len()).unwrap_or_default(), 1);

        // Sans Namespace mocké, le tenant est le namespace de l'instance.
        let asserts = labels_assert("cm", "apps-ns", &[("vynil.solidite.fr/tenant", "apps-ns")]);
        let fx = fixture(
            &[("default.yaml", test_doc(instance, &asserts))],
            &install_cm("apps-ns", "cm"),
            None,
        );
        let mut h = handler(&fx);
        h.run_test("default", &sink());
        let found = rows(&h);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0]["passed"], true, "{found:?}");
    }

    /// Lint qui n'active que `dangling-servicemonitor`, via la vraie bibliothèque `render_lint`.
    const LINT_DANGLING_SERVICEMONITOR: &str = r#"import "render_lint" as render_lint;
fn lint(objs, ctx) {
    render_lint::all(objs.all, (), #{ only: ["dangling-servicemonitor"], include_optional: true })
}
"#;

    /// Installation d'un Service `web` aux labels `service_labels` (carte rhai) et d'un
    /// `ServiceMonitor` dont le sélecteur exige `name`, `instance` et `component: web`.
    fn servicemonitor_install(service_labels: &str) -> String {
        format!(
            r#"fn run(instance, context) {{
    let svc = k8s_resource("services", "app");
    svc.create(#{{ apiVersion: "v1", kind: "Service", metadata: #{{ name: "web", namespace: "app", labels: {service_labels} }},
        spec: #{{ selector: #{{ "app.kubernetes.io/component": "web" }}, ports: [#{{ name: "http", port: 80 }}] }} }});
    let sm = k8s_resource("ServiceMonitor", "app");
    sm.create(#{{ apiVersion: "monitoring.coreos.com/v1", kind: "ServiceMonitor", metadata: #{{ name: "web", namespace: "app" }},
        spec: #{{ selector: #{{ matchLabels: #{{ "app.kubernetes.io/name": "demo", "app.kubernetes.io/instance": "demo", "app.kubernetes.io/component": "web" }} }},
            endpoints: [#{{ port: "http" }}] }} }});
}}
"#
        )
    }

    /// Lignes de la course pour un package tenant dont le Service porte `service_labels`.
    fn servicemonitor_rows(service_labels: &str) -> Vec<Value> {
        let fx = fixture(
            &[("default.yaml", test_doc(DEMO_INSTANCE, ""))],
            &servicemonitor_install(service_labels),
            Some(LINT_DANGLING_SERVICEMONITOR),
        );
        let real_scripts = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts");
        let mut h = TestHandler::new(
            fx.package.clone(),
            real_scripts.clone(),
            fx.package.clone(),
            real_scripts,
            None,
        )
        .expect("chargement du handler")
        .with_lint(&fx.lint, None)
        .expect("lint configuré");
        h.run_test("default", &sink());
        rows(&h)
    }

    #[test]
    fn a_servicemonitor_selecting_injected_labels_is_not_dangling() {
        let rows = servicemonitor_rows(r#"#{ "app.kubernetes.io/component": "web" }"#);
        assert!(
            !rows.iter().any(|r| r["name"] == "execution"),
            "la voie install doit avoir tenu : {rows:?}"
        );
        let dangling: Vec<&Value> = rows
            .iter()
            .filter(|r| {
                r["name"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("dangling-servicemonitor")
            })
            .collect();
        assert!(dangling.is_empty(), "{dangling:?}");

        // Contrepartie : un Service sans le label `component` reste signalé.
        let rows = servicemonitor_rows("#{}");
        assert!(
            rows.iter().any(|r| r["name"]
                .as_str()
                .unwrap_or_default()
                .contains("dangling-servicemonitor")),
            "{rows:?}"
        );
    }
}
