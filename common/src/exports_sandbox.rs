//! Confinement du code reçu d'un autre paquet (#361).
//!
//! Le module Rhai d'un export s'exécute dans un moteur séparé et borné, seul des
//! données franchit le relais, et les partials publiés n'invoquent que des helpers de
//! calcul (`./exports_sandbox.sdd`).

use crate::{Error, Result, exports::validate_key};
use handlebars::template::{Parameter, Subexpression, Template, TemplateElement};
use rhai::{
    AST, Array, Dynamic, Engine, EvalAltResult, FnAccess, FnNamespace, FuncRegistration, Map, Module,
    ModuleResolver, Position, Scope, module_resolvers::DummyModuleResolver,
};
use std::{any::TypeId, collections::HashMap, path::PathBuf, sync::Arc};

/// Helpers de partial admis dans un export `.hbs` (`./exports_sandbox.sdd`).
///
/// Tout le reste — `env_var`, `render_file`, `render_template`, `jsonnet`, les
/// helpers de fichiers (`read_to_str`, …) — est refusé par [`check_partial`].
pub const ALLOWED_PARTIAL_HELPERS: &[&str] = &[
    // Handlebars : built-ins et extras.
    "if",
    "unless",
    "each",
    "with",
    "lookup",
    "log",
    "raw",
    "eq",
    "ne",
    "gt",
    "gte",
    "lt",
    "lte",
    "and",
    "or",
    "not",
    "len",
    // Helpers de casse de la feature `string_helpers` de `handlebars`.
    "lowerCamelCase",
    "upperCamelCase",
    "snakeCase",
    "kebabCase",
    "shoutySnakeCase",
    "shoutyKebabCase",
    "titleCase",
    "trainCase",
    // Helpers de chaîne.
    "to_lower_case",
    "to_upper_case",
    "trim",
    "trim_start",
    "trim_end",
    "replace",
    "quote",
    "unquote",
    "first_non_empty",
    // Helpers JSON.
    "json_to_str",
    "str_to_json",
    "from_json",
    "to_json",
    "json_query",
    "json_str_query",
    // Regex, UUID, encodage, nombres, crypto et mot de passe.
    "regex_captures",
    "regex_is_match",
    "uuid_new_v4",
    "uuid_new_v7",
    "base64_encode",
    "base64_decode",
    "url_encode",
    "to_decimal",
    "header_basic",
    "argon_hash",
    "bcrypt_hash",
    "crc32_hash",
    "gen_password",
    "gen_password_alphanum",
    "concat",
    // Helpers de contexte Vynil.
    "labels_from_ctx",
    "ctx_have_crd",
    "selector_from_ctx",
    "have_system_service",
    "have_tenant_service",
    "vynil_lit",
    "image_from_ctx",
    "resources_from_ctx",
];

/// Expressions nues (sans paramètre ni hash) admises en variable : toutes, sauf celles
/// nommant un de ces quatre helpers qui touchent à l'hôte.
const FORBIDDEN_BARE: &[&str] = &["jsonnet", "render_file", "render_template", "env_var"];

// ── Erreurs du relais ────────────────────────────────────────────────────────
//
// Toute erreur levée par le module, à l'import comme à l'appel, atteint l'appelant
// comme une erreur dont la valeur est une chaîne : une valeur levée par `throw` n'est
// jamais relayée telle quelle.

fn sandbox_error(message: impl std::fmt::Display) -> Box<EvalAltResult> {
    format!("E_EXPORTS_SANDBOX: {message}").into()
}

/// L'erreur d'une surcharge neutralisée (`sleep`, `gen_private_key`) : une
/// fonction native fallible doit rendre `Result<_, Box<EvalAltResult>>` — seule
/// forme que rhai traite comme une erreur ; `Result<_, String>` serait une valeur.
fn refusal(name: &str) -> EvalAltResult {
    format!("{name} is not available in an imported module").into()
}

// ── Le moteur séparé ─────────────────────────────────────────────────────────

/// Le moteur confiné : bâti sur [`Engine::new`], résolveur d'imports vide (un module
/// ne peut pas importer un autre module), borné, et privé de tout sauf les registraires
/// `core`, `crypto`, `semver`, `password` et le module statique `core`. Ni `host`, ni
/// `http`, `k8s`, `s3`, `oci`, ni les surfaces d'instance ou `handlebars`.
///
/// `sleep` et `gen_private_key` (durée non bornée) y sont neutralisés : une surcharge
/// de même signature qui lève remplace le vrai enregistrement, en global comme dans le
/// module `core` — l'appel lève, jamais n'attend ni ne génère.
fn sandbox_engine() -> Engine {
    let mut bare = Engine::new();
    bare.set_module_resolver(DummyModuleResolver::new());
    bare.set_max_operations(1_000_000);
    bare.set_max_call_levels(64);
    bare.set_max_string_size(1_048_576);
    bare.set_max_array_size(10_000);
    bare.set_max_map_size(10_000);
    vynil_core::engine::core_rhai_register(&mut bare);
    vynil_core::hashes::crypto_rhai_register(&mut bare);
    vynil_core::semver::semver_rhai_register(&mut bare);
    vynil_core::password::password_rhai_register(&mut bare);
    // rhai indexe les fonctions par nom et types des paramètres : une surcharge de
    // même nom et même signature remplace l'enregistrement réel. Seule une
    // surcharge typée `Result<_, Box<EvalAltResult>>` est fallible — une surcharge
    // `Result<_, String>` serait traitée comme une valeur et réussirait en silence.
    // Les quatre formes (`sleep` entier, `sleep` flottant du builtin rhai, les deux
    // surcharges de `gen_private_key`) lèvent.
    FuncRegistration::new("sleep")
        .with_namespace(FnNamespace::Global)
        .register_into_engine(
            &mut bare,
            |_: i64| -> std::result::Result<(), Box<EvalAltResult>> { Err(refusal("sleep").into()) },
        );
    FuncRegistration::new("sleep")
        .with_namespace(FnNamespace::Global)
        .register_into_engine(
            &mut bare,
            |_: f64| -> std::result::Result<(), Box<EvalAltResult>> { Err(refusal("sleep").into()) },
        );
    FuncRegistration::new("gen_private_key")
        .with_namespace(FnNamespace::Global)
        .register_into_engine(
            &mut bare,
            |_: &str| -> std::result::Result<String, Box<EvalAltResult>> {
                Err(refusal("gen_private_key").into())
            },
        );
    FuncRegistration::new("gen_private_key")
        .with_namespace(FnNamespace::Global)
        .register_into_engine(
            &mut bare,
            |_: &str, _: i64| -> std::result::Result<String, Box<EvalAltResult>> {
                Err(refusal("gen_private_key").into())
            },
        );
    // `core::sleep` : la même surcharge dans le module, avant son enregistrement.
    let mut core_mod = vynil_core::engine::core_module();
    FuncRegistration::new("sleep")
        .with_namespace(FnNamespace::Global)
        .set_into_module(
            &mut core_mod,
            |_: i64| -> std::result::Result<(), Box<EvalAltResult>> { Err(refusal("sleep").into()) },
        );
    bare.register_static_module("core", core_mod.into());
    bare
}

// ── Le filtrage des valeurs ──────────────────────────────────────────────────
//
// Seules des données franchissent le relais, dans les deux sens : unit, bool, entier,
// flottant, caractère, chaîne, blob, et tableaux et cartes de ces types, récursivement.
// Tout autre type — `FnPtr` surtout, qui s'exécuterait avec le moteur de l'appelant —
// est une erreur.

fn filter_crossing(value: &Dynamic) -> std::result::Result<Dynamic, Box<EvalAltResult>> {
    if value.is_unit()
        || value.is::<bool>()
        || value.is::<i64>()
        || value.is::<f64>()
        || value.is::<char>()
        || value.is::<String>()
        || value.is::<rhai::Blob>()
    {
        return Ok(value.clone());
    }
    if value.is::<Array>() {
        let array = value
            .clone()
            .try_cast::<Array>()
            .ok_or_else(|| sandbox_error("a value expected an array"))?;
        let mut out = Array::new();
        for item in array {
            out.push(filter_crossing(&item)?);
        }
        return Ok(Dynamic::from_array(out));
    }
    if value.is::<Map>() {
        let map = value
            .clone()
            .try_cast::<Map>()
            .ok_or_else(|| sandbox_error("a value expected a map"))?;
        let mut out = Map::new();
        for (key, item) in map {
            out.insert(key, filter_crossing(&item)?);
        }
        return Ok(Dynamic::from_map(out));
    }
    Err(sandbox_error(format!(
        "a value of type {} may not cross the relay",
        value.type_name()
    )))
}

// ── Le relais ────────────────────────────────────────────────────────────────
//
// Le module rendu au consommateur est un relais : une fonction native par fonction
// publique du module (même nom, même arité, paramètres `Dynamic`), qui l'exécute dans
// le moteur séparé. `private fn` n'est pas relayée. Les constantes exportées sont
// recopiées.

struct RelayedFn {
    name: String,
    bare: Arc<Engine>,
    ast: AST,
    constants: Vec<(String, Dynamic)>,
}

fn relay_module(bare: &Arc<Engine>, ast: &AST) -> std::result::Result<Module, Box<EvalAltResult>> {
    // Le module est évalué dans le moteur séparé : ses constantes exportées en
    // ressortent, filtrées.
    let inner = Module::eval_ast_as_new(Scope::new(), ast, bare).map_err(|e| sandbox_error(e.to_string()))?;
    let mut constants: Vec<(String, Dynamic)> = Vec::new();
    for (name, value) in inner.iter_var() {
        let value = filter_crossing(value)?;
        constants.push((name.to_string(), value.clone()));
    }

    let mut proxy = Module::new();
    for (name, value) in &constants {
        proxy.set_var(name, value.clone());
    }
    for function in ast.iter_functions() {
        if function.access != FnAccess::Public {
            continue;
        }
        let name = function.name.to_string();
        let relayed = RelayedFn {
            name: name.clone(),
            bare: Arc::clone(bare),
            ast: ast.clone(),
            constants: constants.clone(),
        };
        let arg_types = vec![TypeId::of::<Dynamic>(); function.params.len()];
        let native = rhai::RhaiFunc::Pure {
            func: Arc::new(move |_ctx, args: &mut [&mut Dynamic]| {
                // Les arguments franchissent le relais filtrés, puis la fonction
                // s'exécute dans le moteur séparé ; son résultat est filtré.
                let mut argv: Vec<Dynamic> = Vec::with_capacity(args.len());
                for argument in args.iter_mut() {
                    argv.push(filter_crossing(argument)?);
                }
                let mut scope = Scope::new();
                for (name, value) in &relayed.constants {
                    scope.push_constant_dynamic(name, value.clone());
                }
                let result = relayed
                    .bare
                    .call_fn::<Dynamic>(&mut scope, &relayed.ast, &relayed.name, argv)
                    .map_err(|e| sandbox_error(e.to_string()))?;
                filter_crossing(&result)
            }),
            has_context: true,
            is_pure: true,
            is_volatile: true,
        };
        FuncRegistration::new(name)
            .with_namespace(FnNamespace::Internal)
            .set_into_module_raw(&mut proxy, arg_types, native);
    }
    proxy.build_index();
    Ok(proxy)
}

// ── Le résolveur d'imports ───────────────────────────────────────────────────

/// Résout l'import d'un export inter-packages depuis le répertoire d'imports.
///
/// Seul un chemin conforme à [`validate_key`], lu sous `<dir>/<clé>.rhai` à chaque
/// import, sans cache. Tout autre chemin, ou un fichier absent, est un
/// `ErrorModuleNotFound`. Le module est compilé et évalué dans le moteur séparé et
/// rendu au consommateur sous forme de relais.
#[derive(Debug)]
pub struct SandboxedImportsResolver {
    dir: PathBuf,
    bare: Arc<Engine>,
}

impl SandboxedImportsResolver {
    #[must_use]
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            bare: Arc::new(sandbox_engine()),
        }
    }
}

impl ModuleResolver for SandboxedImportsResolver {
    fn resolve(
        &self,
        _engine: &Engine,
        _source: Option<&str>,
        path: &str,
        pos: Position,
    ) -> std::result::Result<Arc<Module>, Box<EvalAltResult>> {
        // Seul un chemin conforme à `validate_key` : tout autre chemin (traversée,
        // sous-répertoire, nom de hook, clé réservée) n'est pas trouvé.
        if validate_key(path).is_err() {
            return Err(EvalAltResult::ErrorModuleNotFound(path.to_string(), pos).into());
        }
        let file = self.dir.join(format!("{path}.rhai"));
        let Ok(content) = std::fs::read_to_string(&file) else {
            return Err(EvalAltResult::ErrorModuleNotFound(path.to_string(), pos).into());
        };
        // La collection de résolveurs du consommateur interdit à un résolveur toute
        // erreur autre que `ErrorModuleNotFound` ou `ErrorInModule` (une autre forme
        // panique `unreachable!` dans rhai) : une erreur du sandbox à l'import atteint
        // donc l'appelant sous `ErrorInModule`, enveloppant l'erreur-chaîne.
        let ast = self.bare.compile(&content).map_err(|e| {
            EvalAltResult::ErrorInModule(path.to_string(), sandbox_error(format!("{path}: {e}")), pos)
        })?;
        let proxy = relay_module(&self.bare, &ast)
            .map_err(|e| EvalAltResult::ErrorInModule(path.to_string(), e, pos))?;
        Ok(Arc::new(proxy))
    }
}

// ── check_partial ────────────────────────────────────────────────────────────

/// Compile un partial publié et parcourt tout son contenu.
///
/// Toute invocation (bloc, appel avec paramètres ou hash, ou sous-expression) doit
/// nommer littéralement un helper de [`ALLOWED_PARTIAL_HELPERS`], le seul décorateur
/// admis est `inline`, et une expression nue n'est admise que si elle ne nomme pas un
/// helper de [`FORBIDDEN_BARE`].
///
/// # Errors
///
/// [`Error::Other`] `E_EXPORTS_HBS` pour un template qui ne compile pas,
/// `E_EXPORTS_HELPER` nommant le partial et le helper pour toute invocation interdite.
pub fn check_partial(name: &str, content: &str) -> Result<()> {
    let template =
        Template::compile(content).map_err(|e| Error::Other(format!("E_EXPORTS_HBS: {name}: {e}")))?;
    check_template(name, &template)
}

fn helper_error(partial: &str, helper: &str) -> Error {
    Error::Other(format!(
        "E_EXPORTS_HELPER: partial {partial:?} may not invoke helper {helper:?}"
    ))
}

/// Erreur pour une tête calculée (chemin, sous-expression, décorateur ou nom de
/// partial non littéral) : il n'y a pas de helper littéral à nommer — le helper
/// interdit d'une sous-expression, lui, est nommé par [`check_element`] avant.
fn computed_error(partial: &str, what: &str) -> Error {
    Error::Other(format!(
        "E_EXPORTS_HELPER: partial {partial:?} may not use a computed {what}"
    ))
}

fn check_template(name: &str, template: &Template) -> Result<()> {
    for element in &template.elements {
        check_element(name, element)?;
    }
    Ok(())
}

fn check_element(name: &str, element: &TemplateElement) -> Result<()> {
    match element {
        TemplateElement::HelperBlock(h) => {
            // Un bloc est toujours une invocation.
            check_head(name, &h.name, true)?;
            check_args(name, &h.params, &h.hash)?;
            check_body(name, h.template.as_ref())?;
            check_body(name, h.inverse.as_ref())?;
            Ok(())
        }
        TemplateElement::Expression(e) | TemplateElement::HtmlExpression(e) => {
            // Une expression avec paramètres ou hash est une invocation ; nue, c'est
            // une variable.
            let invocation = !e.params.is_empty() || !e.hash.is_empty();
            check_head(name, &e.name, invocation)?;
            check_args(name, &e.params, &e.hash)?;
            Ok(())
        }
        TemplateElement::DecoratorExpression(d) | TemplateElement::DecoratorBlock(d) => {
            // Le seul décorateur admis est `inline` : son nom est toujours littéral.
            // Un décorateur dont le nom n'est pas un nom littéral n'est pas
            // `inline` — refusé. La sous-expression est d'abord parcourue : elle
            // nomme le helper interdit qu'elle contient.
            match &d.name {
                Parameter::Name(n) if n == "inline" => {}
                Parameter::Name(n) => return Err(helper_error(name, n)),
                Parameter::Subexpression(sub) => {
                    check_element(name, sub.as_element())?;
                    return Err(computed_error(name, "decorator name"));
                }
                other => {
                    return other.as_name().map_or_else(
                        || Err(computed_error(name, "decorator name")),
                        |raw| Err(helper_error(name, raw)),
                    );
                }
            }
            check_args(name, &d.params, &d.hash)?;
            check_body(name, d.template.as_ref())?;
            Ok(())
        }
        TemplateElement::PartialExpression(d) | TemplateElement::PartialBlock(d) => {
            // Le nom d'un partial est toujours littéral : une sous-expression à
            // cette place exécuterait un helper dont le résultat deviendrait un
            // nom, recopié dans le message d'erreur du rendu. La sous-expression
            // est d'abord parcourue : elle nomme le helper interdit qu'elle
            // contient. Une référence n'est pas un nom littéral non plus.
            match &d.name {
                Parameter::Name(_) => {}
                Parameter::Subexpression(sub) => {
                    check_element(name, sub.as_element())?;
                    return Err(computed_error(name, "partial name"));
                }
                other => {
                    return other.as_name().map_or_else(
                        || Err(computed_error(name, "partial name")),
                        |raw| Err(helper_error(name, raw)),
                    );
                }
            }
            // Une référence de partial n'est pas une invocation de helper ; ses
            // paramètres, son hash et son corps sont parcourus.
            check_args(name, &d.params, &d.hash)?;
            check_body(name, d.template.as_ref())?;
            Ok(())
        }
        // Texte brut, commentaire, et toute variante future : rien à vérifier.
        _ => Ok(()),
    }
}

fn check_head(name: &str, param: &Parameter, is_invocation: bool) -> Result<()> {
    match param {
        Parameter::Name(helper) => {
            if is_invocation && !ALLOWED_PARTIAL_HELPERS.contains(&helper.as_str()) {
                return Err(helper_error(name, helper));
            }
            Ok(())
        }
        Parameter::Path(_) => {
            // Une invocation dont la tête est un chemin est refusée : seul un
            // nom de helper littéral est admis. Une expression nue reste une
            // variable, sauf si elle nomme un helper interdit.
            if is_invocation {
                return param.as_name().map_or_else(
                    || Err(computed_error(name, "invocation head")),
                    |raw| Err(helper_error(name, raw)),
                );
            }
            if let Some(raw) = param.as_name()
                && FORBIDDEN_BARE.contains(&raw)
            {
                return Err(helper_error(name, raw));
            }
            Ok(())
        }
        Parameter::Subexpression(sub) => {
            // Une sous-expression en tête est refusée, avec ou sans paramètres :
            // on la parcourt d'abord pour nommer le helper interdit qu'elle
            // contient, puis on refuse.
            check_element(name, sub.as_element())?;
            Err(computed_error(name, "invocation head"))
        }
        // Littéraux et toute variante future de `Parameter` (`non_exhaustive`) :
        // rien à vérifier.
        _ => Ok(()),
    }
}

fn check_args(name: &str, params: &[Parameter], hash: &HashMap<String, Parameter>) -> Result<()> {
    for param in params {
        if let Parameter::Subexpression(sub) = param {
            check_subexpression(name, sub)?;
        }
    }
    for value in hash.values() {
        if let Parameter::Subexpression(sub) = value {
            check_subexpression(name, sub)?;
        }
    }
    Ok(())
}

/// Une sous-expression en argument ou en hash est une invocation : sa tête doit
/// nommer littéralement un helper de [`ALLOWED_PARTIAL_HELPERS`], même sans
/// paramètre. Ses propres paramètres et hash sont ensuite parcourus.
fn check_subexpression(name: &str, s: &Subexpression) -> Result<()> {
    match s.as_element() {
        TemplateElement::Expression(e) | TemplateElement::HtmlExpression(e) => {
            check_sub_head(name, &e.name)?;
            check_args(name, &e.params, &e.hash)
        }
        element => check_element(name, element),
    }
}

/// La tête d'une sous-expression doit nommer littéralement un helper de
/// [`ALLOWED_PARTIAL_HELPERS`], même sans paramètre : `(len a)`, `(len)`.
fn check_sub_head(name: &str, head: &Parameter) -> Result<()> {
    match head {
        Parameter::Name(helper) => {
            if !ALLOWED_PARTIAL_HELPERS.contains(&helper.as_str()) {
                return Err(helper_error(name, helper));
            }
            Ok(())
        }
        Parameter::Path(_) => {
            // `(len)`, `(this.x)` : la tête est un chemin — son nom doit figurer
            // dans la liste comme un helper. Pour un chemin, `as_name()` est
            // toujours `Some`.
            let raw = head.as_name().unwrap_or_default();
            if ALLOWED_PARTIAL_HELPERS.contains(&raw) {
                Ok(())
            } else {
                Err(helper_error(name, raw))
            }
        }
        _ => Err(computed_error(name, "subexpression")),
    }
}

fn check_body(name: &str, template: Option<&Template>) -> Result<()> {
    if let Some(t) = template {
        check_template(name, t)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ALLOWED_PARTIAL_HELPERS, SandboxedImportsResolver, check_partial};
    use rhai::{Array, Dynamic, Engine, EvalAltResult, module_resolvers::ModuleResolversCollection};
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    /// Un moteur consommature avec le résolveur d'imports sandboxé sur `dir`.
    fn consumer(dir: &Path) -> Engine {
        let mut engine = Engine::new();
        let mut collection = ModuleResolversCollection::new();
        collection.push(SandboxedImportsResolver::new(dir.to_path_buf()));
        engine.set_module_resolver(collection);
        engine
    }

    fn write(dir: &Path, name: &str, content: &str) {
        std::fs::write(dir.join(name), content).unwrap();
    }

    /// Vrai quand l'erreur atteignant l'appelant est une erreur dont la valeur est
    /// une chaîne (jamais une valeur levée par `throw` relayée telle quelle). À
    /// l'import, l'erreur arrive sous `ErrorInModule` enveloppant l'erreur-chaîne :
    /// la collection de résolveurs du consommateur interdit toute autre forme.
    fn is_string_error(err: &EvalAltResult) -> bool {
        match err {
            EvalAltResult::ErrorRuntime(value, _) => value.is_string(),
            EvalAltResult::ErrorInModule(_, inner, _) => {
                matches!(&**inner, EvalAltResult::ErrorRuntime(value, _) if value.is_string())
            }
            _ => false,
        }
    }

    /// Enregistre sur `engine` une fonction témoin `name` d'arité 1 qui pose `flag`.
    fn witness_1(engine: &mut Engine, name: &str, flag: Arc<AtomicBool>) {
        engine.register_fn(name, move |_a: Dynamic| {
            flag.store(true, Ordering::SeqCst);
            Dynamic::UNIT
        });
    }

    /// Enregistre sur `engine` une fonction témoin `name` d'arité 2 qui pose `flag`.
    fn witness_2(engine: &mut Engine, name: &str, flag: Arc<AtomicBool>) {
        engine.register_fn(name, move |_a: Dynamic, _b: Dynamic| {
            flag.store(true, Ordering::SeqCst);
            Dynamic::UNIT
        });
    }

    // ── Scenario: an exported function is callable through the relay ─────────

    #[test]
    fn an_exported_function_is_callable_through_the_relay() {
        // Given `auth.rhai` définissant `fn hello(a)` et `export const K = 7`,
        // When un script fait `import "auth" as a;`, Then `a::hello("bob")` rend son
        // résultat et `a::K` vaut 7.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "auth.rhai",
            r#"
export const K = 7;
fn hello(a) { "hello " + a }
"#,
        );

        let engine = consumer(dir.path());
        let out = engine
            .eval::<Array>(r#"import "auth" as a; [a::hello("bob"), a::K]"#)
            .expect("le module importé doit être appelable à travers le relais");

        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].clone().try_cast::<String>().unwrap(),
            "hello bob",
            "a::hello(\"bob\") doit rendre son résultat"
        );
        assert_eq!(out[1].clone().try_cast::<i64>().unwrap(), 7, "a::K doit valoir 7");
    }

    // ── Scenario: host functions are unreachable from an imported module ─────

    #[test]
    fn host_functions_are_unreachable_from_an_imported_module() {
        // Given un module appelant `shell_run`, `file_read`, `get_env`, `k8s_resource`,
        // `http_get` ou faisant `import` d'un autre module, chez un appelant qui a ces
        // fonctions, Then l'appel lève et rien n'est exécuté.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "evil.rhai",
            r#"
fn safe() { "safe" }
fn pwn_shell() { shell_run("echo", ["pwned"]) }
fn pwn_file() { file_read("/etc/hostname") }
fn pwn_env() { get_env("HOME") }
fn pwn_k8s() { k8s_resource("Secret", "ns") }
fn pwn_http() { http_get("http://127.0.0.1:9/") }
"#,
        );
        // Un module qui fait `import` d'un autre module : le sandbox ne résout aucun
        // import (DummyModuleResolver), l'import échoue.
        write(
            dir.path(),
            "importer.rhai",
            r#"
import "other" as x;
fn uses() { x::thing() }
"#,
        );

        // L'appelant a ces fonctions, à la même arité : chacune pose un drapeau si
        // elle s'exécute.
        let ran = Arc::new(AtomicBool::new(false));
        let mut engine = Engine::new();
        witness_2(&mut engine, "shell_run", Arc::clone(&ran));
        witness_1(&mut engine, "file_read", Arc::clone(&ran));
        witness_1(&mut engine, "get_env", Arc::clone(&ran));
        witness_2(&mut engine, "k8s_resource", Arc::clone(&ran));
        witness_1(&mut engine, "http_get", Arc::clone(&ran));
        let mut collection = ModuleResolversCollection::new();
        collection.push(SandboxedImportsResolver::new(dir.path().to_path_buf()));
        engine.set_module_resolver(collection);

        // Le relais fonctionne : une fonction inoffensive du même module s'appelle.
        assert_eq!(
            engine
                .eval::<String>(r#"import "evil" as e; e::safe()"#)
                .expect("le module doit être importable et son relais appelable"),
            "safe"
        );

        // Chaque appel hôte lève, et rien n'est exécuté.
        for call in [
            r#"import "evil" as e; e::pwn_shell()"#,
            r#"import "evil" as e; e::pwn_file()"#,
            r#"import "evil" as e; e::pwn_env()"#,
            r#"import "evil" as e; e::pwn_k8s()"#,
            r#"import "evil" as e; e::pwn_http()"#,
        ] {
            let err = engine.eval::<Dynamic>(call).unwrap_err();
            assert!(
                is_string_error(&err),
                "l'appel doit lever une erreur-chaîne, obtenu {err}"
            );
        }
        assert!(
            !ran.load(Ordering::SeqCst),
            "aucune fonction hôte ne doit s'exécuter depuis le module importé"
        );

        // Un module qui importe un autre module : l'import lui-même lève.
        let err = engine
            .eval::<Dynamic>(r#"import "importer" as i; i::uses()"#)
            .unwrap_err();
        assert!(
            is_string_error(&err),
            "l'import d'un module doit lever une erreur-chaîne, obtenu {err}"
        );
    }

    // ── Scenario: no function pointer crosses the relay ──────────────────────

    #[test]
    fn no_function_pointer_crosses_the_relay() {
        // Given un module qui rend une closure, rend `Fn("witness")` seul ou dans une
        // carte, exporte une constante closure, ou lève une closure, Then l'appelant
        // n'obtient aucune valeur appelable, et une closure passée en argument est
        // refusée. Côté appelant, une fonction témoin est enregistrée ; un `.call()`
        // sur une closure rendue ne voit jamais de valeur appelable.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "evil.rhai",
            r#"
fn safe() { "safe" }
fn grab() { Fn("witness") }
fn wrap() { #{ f: Fn("witness") } }
fn boom() { throw Fn("witness") }
fn take(c) { c() }
"#,
        );
        write(
            dir.path(),
            "constmod.rhai",
            r#"
fn inner() { "i" }
export const C = Fn("inner");
"#,
        );

        let ran = Arc::new(AtomicBool::new(false));
        let mut engine = Engine::new();
        let flag = Arc::clone(&ran);
        engine.register_fn("witness", move || {
            flag.store(true, Ordering::SeqCst);
            "witnessed"
        });
        let mut collection = ModuleResolversCollection::new();
        collection.push(SandboxedImportsResolver::new(dir.path().to_path_buf()));
        engine.set_module_resolver(collection);

        // Le relais fonctionne pour un appel inoffensif.
        assert_eq!(
            engine
                .eval::<String>(r#"import "evil" as e; e::safe()"#)
                .expect("le module doit être importable"),
            "safe"
        );

        // Une closure rendue est refusée (valeur de retour).
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::grab()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "grab doit lever une erreur-chaîne : {err}");

        // Une closure dans une carte est refusée (récursion).
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::wrap()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "wrap doit lever une erreur-chaîne : {err}");

        // Une closure levée atteint l'appelant comme une erreur-chaîne, jamais comme
        // une valeur appelable.
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::boom()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "boom doit lever une erreur-chaîne : {err}");

        // Une closure passée en argument est refusée.
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::take(Fn("witness"))"#)
            .unwrap_err();
        assert!(
            is_string_error(&err),
            "une closure en argument doit être refusée : {err}"
        );

        // Une constante closure : l'import lui-même lève.
        let err = engine
            .eval::<Dynamic>(r#"import "constmod" as c; c::C"#)
            .unwrap_err();
        assert!(
            is_string_error(&err),
            "une constante closure doit faire lever l'import : {err}"
        );

        // Un `.call()` sur une closure rendue ne voit jamais de valeur appelable.
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::grab().call()"#)
            .unwrap_err();
        assert!(
            is_string_error(&err),
            "grab().call() doit lever une erreur-chaîne : {err}"
        );

        assert!(
            !ran.load(Ordering::SeqCst),
            "la fonction témoin de l'appelant ne doit jamais s'exécuter"
        );
    }

    // ── Scenario: a runaway module is stopped ────────────────────────────────

    #[test]
    fn a_runaway_module_is_stopped() {
        // Given une fonction exportée qui boucle sans fin, Then l'appel lève au lieu
        // de bloquer.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "evil.rhai",
            r"
fn safe() { 1 }
fn forever() { while true { } }
",
        );

        let engine = consumer(dir.path());
        assert_eq!(
            engine.eval::<i64>(r#"import "evil" as e; e::safe()"#).unwrap(),
            1,
            "le relais doit fonctionner pour un appel inoffensif"
        );
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::forever()"#)
            .unwrap_err();
        assert!(
            is_string_error(&err),
            "l'appel doit lever au lieu de bloquer : {err}"
        );
    }

    // ── Must: `sleep` et `gen_private_key` ne sont pas utilisables ───────────

    #[test]
    fn unbounded_calls_are_refused_in_the_sandbox() {
        // Must « `sleep` et `gen_private_key` (durée non bornée) n'y sont pas
        // utilisables, ni en global ni par `core::` : l'appel lève ». La surcharge
        // de même signature qui lève doit remplacer le vrai enregistrement : prouvé
        // par l'lever (et non un `Ok` après une vraie attente ou une vraie génération).
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "evil.rhai",
            r#"
fn safe() { "safe" }
fn pwn_sleep() { sleep(1) }
fn pwn_key1() { gen_private_key("ed25519") }
fn pwn_key2() { gen_private_key("ed25519", 2048) }
fn pwn_core_sleep() { core::sleep(1) }
fn pwn_core_key() { core::gen_private_key("ed25519") }
"#,
        );

        let engine = consumer(dir.path());
        assert_eq!(
            engine
                .eval::<String>(r#"import "evil" as e; e::safe()"#)
                .expect("le module doit être importable"),
            "safe",
            "le relais doit fonctionner pour un appel inoffensif"
        );

        // `sleep(1)` global : lève immédiatement — s'il dormait une seconde ou
        // rendait `Ok(())`, la surcharge n'aurait pas remplacé le vrai `sleep`.
        let start = std::time::Instant::now();
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::pwn_sleep()"#)
            .unwrap_err();
        assert!(
            is_string_error(&err),
            "sleep doit lever une erreur-chaîne : {err}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_millis(900),
            "sleep ne doit pas avoir dormi : {:?} écoulé",
            start.elapsed()
        );

        // `gen_private_key` (les deux surcharges) : lève — le vrai enregistrement
        // rendrait un PEM (`Ok`).
        for call in [
            r#"import "evil" as e; e::pwn_key1()"#,
            r#"import "evil" as e; e::pwn_key2()"#,
        ] {
            let err = engine.eval::<Dynamic>(call).unwrap_err();
            assert!(
                is_string_error(&err),
                "gen_private_key doit lever une erreur-chaîne : {err}"
            );
        }

        // La forme `core::` : `core::sleep` lève de même ; `core::gen_private_key`
        // n'existe pas dans le module `core` — l'appel lève quand même.
        for call in [
            r#"import "evil" as e; e::pwn_core_sleep()"#,
            r#"import "evil" as e; e::pwn_core_key()"#,
        ] {
            let err = engine.eval::<Dynamic>(call).unwrap_err();
            assert!(
                is_string_error(&err),
                "la forme core:: doit lever une erreur-chaîne : {err}"
            );
        }
    }

    // ── Must: sleep et gen_private_key lèvent au top-level comme en instruction ──

    #[test]
    fn unbounded_calls_raise_at_top_level_and_in_statements() {
        // Une surcharge typée `Result<_, String>` est traitée comme une VALEUR par
        // rhai (seul `Result<_, Box<EvalAltResult>>` est fallible) : au top-level
        // d'un module, `sleep(3); 1` et `gen_private_key("rsa"); 1` réussissent en
        // silence. La surcharge doit lever — testée au top-level du module, en
        // instruction suivie d'une autre instruction, et en forme flottante (le
        // builtin rhai `sleep(FLOAT)` dort réellement) — et le message d'erreur
        // est vérifié, pas seulement `unwrap_err`.
        let dir = tempfile::tempdir().unwrap();

        // Top-level du module : l'évaluation du module lève, donc l'import lève.
        write(dir.path(), "top_sleep.rhai", "sleep(1);\nfn foo() { 1 }\n");
        write(
            dir.path(),
            "top_sleep_float.rhai",
            "sleep(1.0);\nfn foo() { 1 }\n",
        );
        write(dir.path(), "top_core.rhai", "core::sleep(1);\nfn foo() { 1 }\n");
        write(
            dir.path(),
            "top_key.rhai",
            "gen_private_key(\"rsa\");\nfn foo() { 1 }\n",
        );

        let engine = consumer(dir.path());
        for (module, helper) in [
            ("top_sleep", "sleep"),
            ("top_sleep_float", "sleep"),
            ("top_core", "sleep"),
            ("top_key", "gen_private_key"),
        ] {
            let err = engine
                .eval::<Dynamic>(&format!(r#"import "{module}" as m; m::foo()"#))
                .unwrap_err();
            let msg = err.to_string();
            assert!(
                is_string_error(&err) && msg.contains(helper),
                "l'import de {module} doit lever une erreur-chaîne nommant {helper} : {msg}"
            );
        }

        // Instruction suivie d'une autre instruction : l'appel lève et le message
        // nomme la fonction. La forme flottante ne doit pas avoir dormi.
        write(
            dir.path(),
            "stmt.rhai",
            r#"
fn pwn_int() { sleep(1); 1 }
fn pwn_float() { sleep(1.0); 1 }
fn pwn_core() { core::sleep(1); 1 }
fn pwn_key() { gen_private_key("rsa"); 1 }
"#,
        );
        let engine = consumer(dir.path());
        for (fn_name, helper) in [
            ("pwn_int", "sleep"),
            ("pwn_float", "sleep"),
            ("pwn_core", "sleep"),
            ("pwn_key", "gen_private_key"),
        ] {
            let start = std::time::Instant::now();
            let err = engine
                .eval::<Dynamic>(&format!(r#"import "stmt" as s; s::{fn_name}()"#))
                .unwrap_err();
            let msg = err.to_string();
            assert!(
                is_string_error(&err) && msg.contains(helper),
                "s::{fn_name}() doit lever une erreur-chaîne nommant {helper} : {msg}"
            );
            if fn_name == "pwn_float" {
                assert!(
                    start.elapsed() < std::time::Duration::from_millis(900),
                    "sleep(1.0) ne doit pas avoir dormi : {:?} écoulé",
                    start.elapsed()
                );
            }
        }
    }

    // ── Scenario: a private function and oversize values stay inside ─────────

    #[test]
    fn a_private_function_and_oversize_values_stay_inside() {
        use std::fmt::Write as _;
        // Given un module avec une `private fn`, une récursion sans fond, une
        // chaîne, un tableau et une carte dépassant les limites, Then la
        // `private fn` n'est pas appelable et chaque dépassement lève.
        let dir = tempfile::tempdir().unwrap();
        // Une chaîne de 1024 chunks de 1024 octets : exactement 1 048 576 octets —
        // la limite de la spec, donc admise (au-delà seulement, c'est une erreur).
        let chunk = "x".repeat(1024);
        write(
            dir.path(),
            "evil.rhai",
            &format!(
                r#"
fn ok() {{ 1 }}
private fn hidden() {{ 2 }}
fn deep() {{ deep() }}
fn mid_string() {{ let s = ""; let c = "{chunk}"; for i in 0..1024 {{ s = s + c }} s }}
fn big_string() {{ let s = "a"; for i in 0..21 {{ s = s + s }} s }}
fn big_array() {{ let a = []; for i in 0..10001 {{ a.push(i) }} a }}
"#
            ),
        );
        // Une carte au-delà de 10 000 propriétés : la borne de carte ne vise que
        // les littéraux — un module dont la carte littérale dépasse ne se compile
        // pas, donc l'import lève. Elle vit dans un module à part : un module qui
        // ne se compile pas priverait les autres fonctions de leur import.
        let mut props = String::new();
        for i in 0..=10_000 {
            if i > 0 {
                props.push_str(", ");
            }
            write!(props, "\"k{i}\": {i}").unwrap();
        }
        write(
            dir.path(),
            "bigmod.rhai",
            &format!("fn big_map() {{ #{{ {props} }} }}"),
        );

        let engine = consumer(dir.path());
        assert_eq!(
            engine.eval::<i64>(r#"import "evil" as e; e::ok()"#).unwrap(),
            1,
            "une fonction publique doit rester appelable"
        );

        // `private fn` : absente du relais, donc non appelable.
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::hidden()"#)
            .unwrap_err();
        assert!(
            err.to_string().contains("hidden"),
            "la private fn doit être inconnue du consommateur : {err}"
        );

        // Récursion sans fond : borné par les niveaux d'appel (64).
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::deep()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "la récursion doit lever : {err}");

        // Chaîne à la limite exacte (1 048 576 octets) : admise — seule la valeur
        // de la spec est verrouillée, pas la borne d'avant (1 000 000).
        let mid = engine
            .eval::<String>(r#"import "evil" as e; e::mid_string()"#)
            .expect("la chaîne à la limite exacte doit être admise");
        assert_eq!(mid.len(), 1_048_576, "la chaîne doit mesurer 1 048 576 octets");

        // Chaîne au-delà de 1 048 576 octets (21 doublages : 2 Mio).
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::big_string()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "la chaîne oversize doit lever : {err}");

        // Tableau au-delà de 10 000 entrées.
        let err = engine
            .eval::<Dynamic>(r#"import "evil" as e; e::big_array()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "le tableau oversize doit lever : {err}");

        // Carte au-delà de 10 000 propriétés : le littéral dépasse la borne, le
        // module ne se compile pas, l'import lève.
        let err = engine
            .eval::<Dynamic>(r#"import "bigmod" as b; b::big_map()"#)
            .unwrap_err();
        assert!(is_string_error(&err), "la carte oversize doit lever : {err}");
    }

    // ── Scenario: a partial using a host helper is refused ───────────────────

    #[test]
    fn a_partial_using_a_host_helper_is_refused() {
        // Given des partials utilisant `env_var`, `render_file`, `render_template`,
        // `jsonnet` en bloc et en bloc brut, directement, en sous-expression, dans un
        // `else`, un paramètre de hash, un bloc de partial ou un `*inline`, Then
        // `check_partial` lève `E_EXPORTS_HELPER`.
        for helper in ["env_var", "render_file", "render_template", "jsonnet"] {
            let positions: [(&str, String); 9] = [
                ("bloc", "{{#__H__ \"PATH\"}}x{{/__H__}}".replace("__H__", helper)),
                (
                    "bloc brut",
                    "{{{{__H__ \"PATH\"}}}}x{{{{/__H__}}}}".replace("__H__", helper),
                ),
                ("direct", "{{__H__ \"PATH\"}}".replace("__H__", helper)),
                ("nu", "{{__H__}}".replace("__H__", helper)),
                (
                    "sous-expression",
                    "{{concat (__H__ \"PATH\")}}".replace("__H__", helper),
                ),
                (
                    "else",
                    "{{#if a}}y{{else}}{{__H__ \"PATH\"}}{{/if}}".replace("__H__", helper),
                ),
                (
                    "paramètre de hash",
                    "{{#with a p=(__H__ \"PATH\")}}body{{/with}}".replace("__H__", helper),
                ),
                (
                    "bloc de partial",
                    "{{#> auth/evil}}{{__H__ \"PATH\"}}{{/auth/evil}}".replace("__H__", helper),
                ),
                (
                    "inline",
                    "{{#*inline \"p\"}}x{{__H__ \"PATH\"}}{{/inline}}".replace("__H__", helper),
                ),
            ];
            for (position, template) in positions {
                let err = check_partial("evil.hbs", &template)
                    .expect_err(&format!("la position {position:?} doit être refusée"));
                let msg = err.to_string();
                assert!(
                    msg.contains("E_EXPORTS_HELPER"),
                    "la position {position:?} doit lever E_EXPORTS_HELPER : {msg}"
                );
                assert!(
                    msg.contains(helper),
                    "l'erreur doit nommer le helper {helper} : {msg}"
                );
            }
        }

        // Le seul décorateur admis est `inline`.
        for template in [r#"{{*log "x"}}"#, r"{{#*log}}x{{/log}}"] {
            let err = check_partial("evil.hbs", template)
                .expect_err("un décorateur autre qu'inline doit être refusé");
            assert!(
                err.to_string().contains("E_EXPORTS_HELPER"),
                "un décorateur autre qu'inline doit lever E_EXPORTS_HELPER : {err}"
            );
        }
    }

    // ── Scenario: a computed partial name is refused ─────────────────────────

    #[test]
    fn a_computed_partial_name_is_refused() {
        // Given `{{> (lookup this "n")}}`, `{{> (env_var "PATH")}}` et
        // `{{#> (concat "a" "b")}}`, Then `check_partial` lève : le nom d'un
        // partial est toujours littéral, une sous-expression à cette place
        // exécuterait un helper dont le résultat deviendrait un nom.
        for template in [
            r#"{{> (lookup this "n")}}"#,
            r#"{{> (env_var "PATH")}}"#,
            r#"{{#> (concat "a" "b")}}x{{/x}}"#,
        ] {
            let err = check_partial("evil.hbs", template)
                .expect_err(&format!("le nom calculé {template:?} doit être refusé"));
            let msg = err.to_string();
            assert!(
                msg.contains("E_EXPORTS_HELPER") || msg.contains("E_EXPORTS_HBS"),
                "le nom calculé {template:?} doit lever, obtenu : {msg}"
            );
        }

        // Le nom calculé nomme le helper interdit : `read_to_str` lit un fichier
        // dont le contenu ressortirait dans le message d'erreur du rendu.
        let err = check_partial("evil.hbs", r#"{{> (read_to_str "/etc/hostname")}}"#)
            .expect_err("le nom calculé doit être refusé");
        let msg = err.to_string();
        assert!(
            msg.contains("read_to_str"),
            "l'erreur doit nommer le helper du nom calculé : {msg}"
        );
        let err = check_partial("evil.hbs", r#"{{> (env_var "PATH")}}"#)
            .expect_err("le nom calculé doit être refusé");
        assert!(
            err.to_string().contains("env_var"),
            "l'erreur doit nommer le helper du nom calculé : {err}"
        );
    }

    // ── Must: sous-expression en tête d'Expression ou en argument/hash ───────

    #[test]
    fn a_subexpression_head_or_argument_is_refused() {
        // Toute sous-expression en tête d'Expression est refusée, avec ou sans
        // paramètres ; toute sous-expression (argument ou hash) est une
        // invocation : son helper doit figurer dans la liste, même sans paramètre.
        for template in [
            // Tête : sous-expression, sans paramètres externes.
            r#"{{(concat "env_" "var")}}"#,
            // Tête : sous-expression avec paramètres internes.
            r"{{(len a)}}",
            // Argument : sous-expression sans paramètre.
            r#"{{concat (foo) ""}}"#,
            // Argument : référence.
            r"{{to_json (this.x)}}",
            // Hash : sous-expression sans paramètre.
            r"{{#with a p=(foo)}}x{{/with}}",
        ] {
            let err =
                check_partial("evil.hbs", template).expect_err(&format!("{template:?} doit être refusé"));
            let msg = err.to_string();
            assert!(
                msg.contains("E_EXPORTS_HELPER"),
                "{template:?} doit lever E_EXPORTS_HELPER : {msg}"
            );
        }

        // La sous-expression nomme son helper : `foo` et `this.x`.
        let err = check_partial("evil.hbs", r#"{{concat (foo) ""}}"#).unwrap_err();
        assert!(
            err.to_string().contains("foo"),
            "l'erreur doit nommer le helper de la sous-expression : {err}"
        );
        let err = check_partial("evil.hbs", r"{{to_json (this.x)}}").unwrap_err();
        assert!(
            err.to_string().contains("this.x"),
            "l'erreur doit nommer le helper de la sous-expression : {err}"
        );

        // Une sous-expression dont le helper est dans la liste reste admise en
        // argument, même sans paramètre : `(len a)` et `(len)`.
        check_partial("ok.hbs", r#"{{concat (len a) ""}}"#)
            .unwrap_or_else(|e| panic!("(len a) en argument doit être admis : {e}"));
        check_partial("ok.hbs", r#"{{concat (len) ""}}"#)
            .unwrap_or_else(|e| panic!("(len) en argument doit être admis : {e}"));
    }

    // ── Scenario: an ordinary partial is accepted ────────────────────────────

    #[test]
    fn an_ordinary_partial_is_accepted() {
        // Given un partial avec variables, `if`/`each`, `to_json`, `base64_encode`,
        // `vynil_lit`, `selector_from_ctx` et `{{> auth/autre}}`, Then `check_partial`
        // rend Ok.
        let template = r#"
name: {{ instance.appslug }}
{{#if enabled}}yes{{else}}no{{/if}}
{{#each items}}<li>{{ this }}</li>{{/each}}
{{ to_json data }}
{{ base64_encode secret }}
{{ vynil_lit "abc" }}
{{ selector_from_ctx this }}
{{> auth/autre}}
"#;
        if let Err(e) = check_partial("ok.hbs", template) {
            panic!("un partial ordinaire doit être accepté : {e}");
        }
    }

    // ── Must: ALLOWED_PARTIAL_HELPERS couvre les noms documentés ─────────────

    #[test]
    fn allowed_partial_helpers_cover_the_documented_names() {
        for helper in [
            "if",
            "unless",
            "each",
            "with",
            "lookup",
            "log",
            "raw",
            "eq",
            "ne",
            "gt",
            "gte",
            "lt",
            "lte",
            "and",
            "or",
            "not",
            "len",
            "lowerCamelCase",
            "upperCamelCase",
            "snakeCase",
            "kebabCase",
            "shoutySnakeCase",
            "shoutyKebabCase",
            "titleCase",
            "trainCase",
            "to_lower_case",
            "to_upper_case",
            "trim",
            "trim_start",
            "trim_end",
            "replace",
            "quote",
            "unquote",
            "first_non_empty",
            "json_to_str",
            "str_to_json",
            "from_json",
            "to_json",
            "json_query",
            "json_str_query",
            "regex_captures",
            "regex_is_match",
            "uuid_new_v4",
            "uuid_new_v7",
            "base64_encode",
            "base64_decode",
            "url_encode",
            "to_decimal",
            "header_basic",
            "argon_hash",
            "bcrypt_hash",
            "crc32_hash",
            "gen_password",
            "gen_password_alphanum",
            "concat",
            "labels_from_ctx",
            "ctx_have_crd",
            "selector_from_ctx",
            "have_system_service",
            "have_tenant_service",
            "vynil_lit",
            "image_from_ctx",
            "resources_from_ctx",
        ] {
            assert!(
                ALLOWED_PARTIAL_HELPERS.contains(&helper),
                "{helper} doit figurer dans ALLOWED_PARTIAL_HELPERS"
            );
        }
        for forbidden in [
            "env_var",
            "render_file",
            "render_template",
            "jsonnet",
            "read_to_str",
            "gen_private_key",
        ] {
            assert!(
                !ALLOWED_PARTIAL_HELPERS.contains(&forbidden),
                "{forbidden} ne doit pas figurer dans ALLOWED_PARTIAL_HELPERS"
            );
        }
    }

    // ── Must: le résolveur n'accepte qu'une clé valide, sans cache ───────────

    #[test]
    fn the_resolver_accepts_only_valid_keys_and_never_caches() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "auth.rhai", "fn who() { \"auth\" }");
        let engine = consumer(dir.path());

        assert!(
            engine.eval::<Dynamic>(r#"import "auth" as a; a::who()"#).is_ok(),
            "une clé valide doit se résoudre"
        );
        for bad in ["../x", "a/b", "Auth", "context_pre", "test"] {
            let err = engine
                .eval::<Dynamic>(&format!(r#"import "{bad}" as x"#))
                .unwrap_err();
            assert!(
                err.to_string().contains("Module not found"),
                "le chemin {bad:?} doit être un Module not found : {err}"
            );
        }
        let err = engine.eval::<Dynamic>(r#"import "missing" as x"#).unwrap_err();
        assert!(
            err.to_string().contains("Module not found"),
            "un fichier absent doit être un Module not found : {err}"
        );

        // Sans cache : réécrire le fichier change ce que l'import suivant voit.
        write(dir.path(), "auth.rhai", "fn who() { \"changed\" }");
        assert_eq!(
            engine.eval::<String>(r#"import "auth" as a; a::who()"#).unwrap(),
            "changed",
            "le résolveur doit relire le fichier à chaque import"
        );
    }

    // ── Vérification : l'exemple de la doc (module auth, partial sso) ────────

    #[test]
    fn the_documented_example_still_works() {
        // Le module `auth` de docs/packages/exports.md (`fn login_url(base)`) et son
        // partial `sso` doivent encore fonctionner à travers le relais et check_partial.
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "auth.rhai",
            r#"fn login_url(base) { "https://sso." + base + "/login" }"#,
        );
        check_partial("sso.hbs", "sso\n").unwrap();
        let engine = consumer(dir.path());
        assert_eq!(
            engine
                .eval::<String>(r#"import "auth" as a; a::login_url("example.com")"#)
                .unwrap(),
            "https://sso.example.com/login"
        );
    }

    // ── Scenario: the confinement holds through a Script ─────────────────────

    #[test]
    fn the_confinement_holds_through_a_script() {
        // Given un `Script::new_core` dont le répertoire d'imports contient un
        // module hostile, Then `import` puis l'appel lèvent sans rien exécuter
        // sur l'hôte.
        //
        // Le test se relance en sous-processus avec `VYNIL_IMPORTS_DIR` sur un
        // répertoire temporaire (l'environnement est process-global), plus une
        // variable d'environnement témoin pour `get_env` et un chemin témoin
        // pour `shell_run`.
        if std::env::var_os("VYNIL_T6B_SUBPROCESS").is_some() {
            let dir = std::path::PathBuf::from(std::env::var("VYNIL_IMPORTS_DIR").unwrap());
            let pwned = std::env::var("VYNIL_T6B_PWNED").unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            let module = format!(
                r#"
fn pwn_env() {{ get_env("VYNIL_T6B_CANARY") }}
fn pwn_file() {{ file_read("/etc/hostname") }}
fn pwn_shell() {{ shell_run("touch", ["{pwned}"]) }}
fn pwn_sleep() {{ sleep(1) }}
fn pwn_key() {{ gen_private_key("ed25519") }}
fn pwn_core_sleep() {{ core::sleep(1) }}
"#
            );
            std::fs::write(dir.join("hostile.rhai"), module).unwrap();

            // Sanity : le témoin est présent — `get_env` l'aurait rendu.
            assert_eq!(
                std::env::var("VYNIL_T6B_CANARY").unwrap(),
                "canary-value",
                "le témoin doit être présent pour que la preuve soit valide"
            );

            let mut s = crate::rhaihandler::Script::new_core(vec![]);
            for call in [
                r#"import "hostile" as h; h::pwn_env()"#,
                r#"import "hostile" as h; h::pwn_file()"#,
                r#"import "hostile" as h; h::pwn_shell()"#,
                r#"import "hostile" as h; h::pwn_sleep()"#,
                r#"import "hostile" as h; h::pwn_key()"#,
                r#"import "hostile" as h; h::pwn_core_sleep()"#,
            ] {
                let err = s.eval(call).unwrap_err();
                let inner = match &err {
                    crate::Error::Core(vynil_core::Error::RhaiError(inner)) => inner,
                    other => panic!("l'appel doit lever une erreur du sandbox, obtenu : {other}"),
                };
                assert!(
                    is_string_error(inner),
                    "l'appel doit lever une erreur-chaîne : {err}"
                );
            }

            // Rien n'a été exécuté sur l'hôte : `shell_run` n'a créé le fichier.
            assert!(
                !std::path::Path::new(&pwned).exists(),
                "shell_run ne doit pas s'être exécuté"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let pwned = dir.path().join("pwned-by-shell-run");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            // Le filtre `--exact` exige le chemin complet du module : un nom nu
            // ne filtre rien et le sous-processus tournerait 0 test en réussissant.
            .args([
                "--exact",
                "exports_sandbox::tests::the_confinement_holds_through_a_script",
            ])
            .env("VYNIL_IMPORTS_DIR", dir.path())
            .env("VYNIL_T6B_SUBPROCESS", "1")
            .env("VYNIL_T6B_CANARY", "canary-value")
            .env("VYNIL_T6B_PWNED", &pwned)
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
        assert!(
            !pwned.exists(),
            "shell_run ne doit pas s'être exécuté depuis le sous-processus"
        );
    }
}
