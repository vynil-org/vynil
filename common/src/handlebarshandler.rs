use crate::RhaiRes;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use handlebars::handlebars_helper;
pub use handlebars::{
    Path as HbsPath, PathSeg,
    template::{Parameter, Template, TemplateElement},
};
pub use serde_json::Value;
use tracing::warn;

/// Helpers Handlebars spécifiques à vynil (en plus de `vynil_core::hbs::CORE_HBS_HELPERS`).
pub const VYNIL_HBS_HELPERS: &[&str] = &[
    "selector_from_ctx",
    "labels_from_ctx",
    "ctx_have_crd",
    "have_system_service",
    "have_tenant_service",
    "image_from_ctx",
    "resources_from_ctx",
    "render_template",
    "render_file",
    "vynil_lit",
];

/// Vrai si `name` est un helper natif (core générique OU contextuel vynil).
#[must_use]
pub fn is_native_hbs_helper(name: &str) -> bool {
    vynil_core::hbs::CORE_HBS_HELPERS.contains(&name) || VYNIL_HBS_HELPERS.contains(&name)
}

// ── Contextual helpers (vynil-specific, stay in common) ────────────────────────

handlebars_helper!(selector: |ctx: Value, {comp:str=""}| {
    let mut sel = ctx
        .get("instance")
        .and_then(|v| v.get("selector"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !comp.is_empty() {
        sel.insert("app.kubernetes.io/component".into(), Value::from(comp));
    }
    sel
});
handlebars_helper!(labels: |ctx: Value, {comp:str=""}| {
    let mut sel = ctx
        .get("instance")
        .and_then(|v| v.get("labels"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !comp.is_empty() {
        sel.insert("app.kubernetes.io/component".into(), Value::from(comp));
    }
    sel
});
handlebars_helper!(have_crd: |ctx: Value, name: String| {
    ctx.get("cluster")
        .and_then(|v| v.get("crds"))
        .and_then(Value::as_array)
        .is_some_and(|crds| crds.iter().any(|crd| *crd == name))
});
handlebars_helper!(have_system_service: |ctx: Value, name: String| {
    ctx.get("cluster")
        .and_then(|v| v.get("services"))
        .and_then(Value::as_array)
        .is_some_and(|services| {
            services
                .iter()
                .any(|s| s.get("key") == Some(&Value::String(name.clone())))
        })
});
handlebars_helper!(have_tenant_service: |ctx: Value, name: String| {
    ctx.get("tenant")
        .and_then(|v| v.get("services"))
        .and_then(Value::as_array)
        .is_some_and(|services| {
            services
                .iter()
                .any(|s| s.get("key") == Some(&Value::String(name.clone())))
        })
});

handlebars_helper!(render_template: |template: String, data: Value| {
    let mut hbs = HandleBars::new();
    hbs.render(&template, &data).unwrap_or_else(|e| {
        warn!("handlebars::render_template failed with: {:?}",e);
        String::new()
    })
});

// Variante de `render_template` pour le moteur restreint : le gabarit imbriqué est lui aussi
// rendu par un moteur restreint, sinon il rouvrirait les helpers qui touchent à l'hôte.
handlebars_helper!(render_template_restricted: |template: String, data: Value| {
    let mut hbs = HandleBars::new_restricted();
    hbs.render(&template, &data).unwrap_or_else(|e| {
        warn!("handlebars::render_template failed with: {:?}",e);
        String::new()
    })
});

handlebars_helper!(render_file: |file: String, data: Value| {
    let mut hbs = HandleBars::new();
    match std::fs::read_to_string(file.clone()) {
        Ok(template) => {
            hbs.render_named(&file, &template, &data).unwrap_or_else(|e| {
                warn!("handlebars::render_file failed to render with: {:?}",e);
                String::new()
            })
        },
        Err(e) => {
            warn!("handlebars::render_file failed to read {file} with: {:?}", e);
            String::new()
        }
    }
});

// ── Helper d'échappement des exports (#361-T2b) ───────────────────────────────
//
// `escape_for_template` remplace chaque ligne d'une valeur substituée contenant
// un caractère de template par un appel à `vynil_lit`, qui rend au re-rendu côté
// consommateur le texte base64 standard qu'elle reçoit. Un helper par caractère
// casserait l'indentation des partials indentés et rendrait le rendu quadratique.

handlebars_helper!(vynil_lit: |encoded: String| {
    let decoded = STANDARD.decode(encoded.as_str()).map_err(|e| {
        handlebars::RenderError::from(handlebars::RenderErrorReason::NestedError(
            format!("vynil_lit: base64 invalide : {e}").into(),
        ))
    })?;
    String::from_utf8(decoded).map_err(|e| {
        handlebars::RenderError::from(handlebars::RenderErrorReason::NestedError(
            format!("vynil_lit: décodage non UTF-8 : {e}").into(),
        ))
    })?
});

// ── Newtype wrapper around vynil_core::HandleBars ──────────────────────────────

#[derive(Clone, Debug)]
pub struct HandleBars<'a>(pub vynil_core::hbs::HandleBars<'a>);

impl<'a> std::ops::Deref for HandleBars<'a> {
    type Target = vynil_core::hbs::HandleBars<'a>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for HandleBars<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl HandleBars<'_> {
    /// Échappement des valeurs substituées pour un export `.hbs` (#361-T2b) :
    /// chaque valeur rendue par `{{x}}` ou un helper en `{{ }}` est découpée sur
    /// ses fins de ligne ; une ligne contenant `{`, `\`, `"`, `'`, le backtick ou
    /// `$` est remplacée en entier par `{{vynil_lit "<base64 standard de la
    /// ligne>"}}`, qui rend la ligne décodée au re-rendu côté consommateur. Les
    /// autres lignes et les fins de ligne restent brutes — le découpage est un
    /// `split('\n')`, pas `lines()`, pour préserver le reste à l'octet, `\r`
    /// compris — pour que l'indentation des partials s'applique et que la taille
    /// du rendu reste linéaire. `{{{x}}}` et le texte littéral du gabarit ne
    /// passent pas par la fonction d'échappement ; l'auteur du pré-template en
    /// répond. Un moteur sur lequel cette méthode n'est pas appelée ne change pas.
    pub fn escape_for_template(&mut self) {
        self.engine_mut().register_escape_fn(|s: &str| -> String {
            let mut out = String::with_capacity(s.len());
            for (idx, line) in s.split('\n').enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                if line.contains(['{', '\\', '"', '\'', '`', '$']) {
                    out.push_str("{{vynil_lit \"");
                    out.push_str(&STANDARD.encode(line));
                    out.push_str("\"}}");
                } else {
                    out.push_str(line);
                }
            }
            out
        });
    }

    /// Échappement des valeurs substituées pour `module.rhai` (#361-T2b) : dans
    /// chaque valeur rendue par `{{x}}` ou un helper en `{{ }}`, chaque caractère
    /// traité devient un `\xNN` — `\` devient `\x5C`, `"` devient `\x22`, `{`
    /// devient `\x7B`, le backtick `\x60`, `$` `\x24`, le saut de ligne `\x0A`
    /// et le retour chariot `\x0D`. La valeur tient dans une chaîne Rhai entre
    /// guillemets doubles sans sortie de chaîne ni interpolation, et la sortie ne
    /// contient jamais `"` : un `\` écrit par l'auteur juste avant la substitution
    /// (un `\\` du pré-template) ne peut pas s'apparier avec un anti-slash
    /// d'échappement pour refermer la chaîne. Le mappage de `{` est indispensable :
    /// un `$` littéral du module devant la valeur (`cost=${{v}}` dans une chaîne
    /// backtick) ouvrirait sinon une interpolation `${…}` de Rhai sur la valeur du
    /// fournisseur.
    /// Deux écarts aux règles de la spec, tous deux imposés par le parseur Rhai et
    /// signalés au spec-driver :
    /// - `'` n'est pas mappé : Rhai refuse `\'` (`MalformedEscapeSequence`) et un
    ///   module rendu avec ce mappage ne compile pas ; `'` n'a aucun sens syntaxique
    ///   en Rhai et passe tel quel.
    /// - les chaînes backtick de Rhai sont brutes (aucune séquence d'échappement) :
    ///   `\x60` et `\x24` y restent littéraux, donc une valeur dans un backtick ne
    ///   ressort pas à l'octet — mais elle ne ferme pas la chaîne ni n'interpole.
    ///   Le contrat d'auteur reste « la valeur entre guillemets doubles », et un
    ///   `\` littéral juste avant une substitution est refusé à la publication
    ///   (`validate_source`, ./exports.sdd).
    ///
    /// Un moteur sur lequel cette méthode n'est pas appelée ne change pas.
    pub fn escape_for_module(&mut self) {
        self.engine_mut().register_escape_fn(|s: &str| -> String {
            let mut out = String::with_capacity(s.len());
            for ch in s.chars() {
                match ch {
                    '\\' => out.push_str("\\x5C"),
                    '"' => out.push_str("\\x22"),
                    '{' => out.push_str("\\x7B"),
                    '`' => out.push_str("\\x60"),
                    '$' => out.push_str("\\x24"),
                    '\n' => out.push_str("\\x0A"),
                    '\r' => out.push_str("\\x0D"),
                    _ => out.push(ch),
                }
            }
            out
        });
    }

    /// Enregistre les partials importés des exports inter-packages (#361-T3) :
    /// pour chaque sous-répertoire `<clé>` de `dir`, chaque `<nom>.hbs` est
    /// enregistré sous le nom `<clé>/<nom>`, de sorte que `{{> <clé>/<nom> …}}`
    /// se résolve. Un `dir` absent est un no-op ; un fichier qui ne compile pas
    /// est journalisé en warning et sauté.
    pub fn register_imports(&mut self, dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            // `dir` absent : rien à importer.
            return;
        };
        let mut keys: Vec<std::path::PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_dir())
            .collect();
        keys.sort();
        for key_dir in keys {
            let Some(key) = key_dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(&key_dir) else {
                continue;
            };
            let mut paths: Vec<std::path::PathBuf> = files
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect();
            paths.sort();
            for path in paths {
                let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                    continue;
                };
                // Seul un `<nom>.hbs` est un partial importé ; le `module.rhai`
                // d'un export passe par le resolver Rhai, pas ici.
                let Some(base) = name.strip_suffix(".hbs") else {
                    continue;
                };
                let Ok(content) = std::fs::read_to_string(&path) else {
                    warn!("exports imports: cannot read {}: skipped", path.display());
                    continue;
                };
                if let Err(e) = self.rhai_register_template(format!("{key}/{base}"), content) {
                    warn!("exports imports: {}: {e}", path.display());
                }
            }
        }
    }

    /// Moteur complet : tous les helpers de vynil, `render_file` compris.
    /// Charge les partials importés depuis le répertoire d'exports
    /// (`exports::imports_dir()`, #361-T3) : tout `new_hbs()` — celui des paquets
    /// compris — connaît les partials importés.
    #[must_use]
    pub fn new() -> HandleBars<'static> {
        let mut hbs = Self::with_base(vynil_core::hbs::HandleBars::new(), true);
        hbs.register_imports(&crate::exports::imports_dir());
        hbs
    }

    /// Moteur de @new privé des helpers qui touchent à l'hôte (voir la spec de ce module) :
    /// les mêmes helpers de vynil, sauf `render_file`, et sans `jsonnet` (son `importstr`
    /// lit n'importe quel fichier) ni les helpers réseau (`http_get`,
    /// `gitignore_io`). `render_template` imbriqué reste restreint.
    #[must_use]
    pub fn new_restricted() -> HandleBars<'static> {
        let mut inner = vynil_core::hbs::HandleBars::new_restricted();
        // `http_get` et `gitignore_io` (feature `http_attohttpc` de `handlebars_misc_helpers`,
        // ouvrant des connexions sortantes) sont désactivés dans `common/Cargo.toml` ; on les
        // désenregistre quand même, au cas où un autre crate du graphe réactive la feature.
        for helper in ["jsonnet", "http_get", "gitignore_io"] {
            inner.engine_mut().unregister_helper(helper);
        }
        Self::with_base(inner, false)
    }

    /// Ajoute les helpers de vynil à `inner`. `host_file_render` vrai : `render_template` et
    /// `render_file` au moteur complet ; faux : `render_template` au moteur restreint seulement.
    fn with_base(
        mut inner: vynil_core::hbs::HandleBars<'static>,
        host_file_render: bool,
    ) -> HandleBars<'static> {
        let engine = inner.engine_mut();
        engine.register_helper("labels_from_ctx", Box::new(labels));
        engine.register_helper("ctx_have_crd", Box::new(have_crd));
        engine.register_helper("selector_from_ctx", Box::new(selector));
        engine.register_helper("have_system_service", Box::new(have_system_service));
        engine.register_helper("have_tenant_service", Box::new(have_tenant_service));
        engine.register_helper("vynil_lit", Box::new(vynil_lit));
        if host_file_render {
            engine.register_helper("render_template", Box::new(render_template));
            engine.register_helper("render_file", Box::new(render_file));
        } else {
            engine.register_helper("render_template", Box::new(render_template_restricted));
        }
        let _ = engine.register_script_helper("image_from_ctx",
            "let root = params[0];let name = params[1];\n\
            let im = root[\"instance\"][\"images\"][name];\n\
            let tag = if (\"tag\" in im && im[\"tag\"] != ()) {im[\"tag\"]} else {root[\"instance\"][\"package\"][\"app_version\"]};
            `${im[\"registry\"]}/${im[\"repository\"]}:${tag}`");
        let _ = engine.register_script_helper(
            "resources_from_ctx",
            "let root = params[0]?[\"instance\"]?[\"resources\"]; let name = params[1];\n\
            let res = #{}; let req = #{}; let lim = #{};\n\
            let v = root?[name]?[\"requests\"]?[\"cpu\"]; if v != () { req[\"cpu\"] = v; }\n\
            let v = root?[name]?[\"requests\"]?[\"memory\"]; if v != () { req[\"memory\"] = v; }\n\
            let v = root?[name]?[\"limits\"]?[\"cpu\"]; if v != () { lim[\"cpu\"] = v; }\n\
            let v = root?[name]?[\"limits\"]?[\"memory\"]; if v != () { lim[\"memory\"] = v; }\n\
            if req.len() != 0 { res[\"requests\"] = req; }\n\
            if lim.len() != 0 { res[\"limits\"] = lim; }\n\
            res",
        );
        HandleBars(inner)
    }
}

pub fn handlebars_rhai_register(engine: &mut rhai::Engine) {
    engine
        .register_type_with_name::<HandleBars<'_>>("HandleBars")
        .register_fn("new_hbs", HandleBars::new)
        .register_fn(
            "register_template",
            |h: &mut HandleBars, name: String, template: String| -> RhaiRes<()> {
                h.rhai_register_template(name, template)
            },
        )
        .register_fn(
            "register_partial_dir",
            |h: &mut HandleBars, directory: String| -> RhaiRes<()> { h.rhai_register_partial_dir(directory) },
        )
        .register_fn(
            "register_helper_dir",
            |h: &mut HandleBars, directory: String| -> RhaiRes<()> { h.rhai_register_helper_dir(directory) },
        )
        .register_fn(
            "render_from",
            |h: &mut HandleBars, template: String, data: rhai::Map| -> RhaiRes<String> {
                h.rhai_render(template, data)
            },
        )
        .register_fn(
            "render_named",
            |h: &mut HandleBars, name: String, template: String, data: rhai::Map| -> RhaiRes<String> {
                h.rhai_render_named(name, template, data)
            },
        )
        .register_fn("escape_for_template", |h: &mut HandleBars| {
            h.escape_for_template();
        })
        .register_fn("escape_for_module", |h: &mut HandleBars| h.escape_for_module());
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── rhai_render: conversion rhai::Map → contexte Handlebars ──────────────

    #[test]
    fn test_rhai_render_scalar_values() {
        let mut hbs = HandleBars::new();
        let mut map = rhai::Map::new();
        map.insert("num".into(), rhai::Dynamic::from(42_i64));
        map.insert("msg".into(), rhai::Dynamic::from("hello"));
        map.insert("flag".into(), rhai::Dynamic::from(true));
        assert_eq!(hbs.rhai_render("{{num}}".into(), map.clone()).unwrap(), "42");
        assert_eq!(hbs.rhai_render("{{msg}}".into(), map.clone()).unwrap(), "hello");
        assert_eq!(hbs.rhai_render("{{flag}}".into(), map).unwrap(), "true");
    }

    #[test]
    fn test_rhai_render_nested_map() {
        let mut hbs = HandleBars::new();
        let mut inner = rhai::Map::new();
        inner.insert("port".into(), rhai::Dynamic::from(8080_i64));
        inner.insert("host".into(), rhai::Dynamic::from("localhost"));
        let mut outer = rhai::Map::new();
        outer.insert("svc".into(), rhai::Dynamic::from_map(inner));
        let result = hbs
            .rhai_render("{{svc.host}}:{{svc.port}}".into(), outer)
            .unwrap();
        assert_eq!(result, "localhost:8080");
    }

    #[test]
    fn test_rhai_render_named_basic() {
        let mut hbs = HandleBars::new();
        let mut map = rhai::Map::new();
        map.insert("v".into(), rhai::Dynamic::from("ok"));
        let result = hbs
            .rhai_render_named("t".into(), "result: {{v}}".into(), map)
            .unwrap();
        assert_eq!(result, "result: ok");
    }

    // ── Built-in helpers ──────────────────────────────────────────────────────

    #[test]
    fn test_helper_gen_password_length_and_classes() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({});
        let p = hbs.render("{{gen_password 24}}", &data).unwrap();
        assert_eq!(p.chars().count(), 24);
        assert!(p.chars().any(|c| c.is_ascii_lowercase()));
        assert!(p.chars().any(|c| c.is_ascii_uppercase()));
        assert!(p.chars().any(|c| c.is_ascii_digit()));
    }

    #[test]
    fn test_helper_gen_password_symbols_disabled() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({});
        let p = hbs.render("{{gen_password 32 symbols=0}}", &data).unwrap();
        assert_eq!(p.chars().count(), 32);
        assert!(p.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn test_helper_gen_private_key_ed25519() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({});
        let result = hbs.render("{{gen_private_key \"ed25519\"}}", &data).unwrap();
        assert!(result.contains("-----BEGIN PRIVATE KEY-----"));
    }

    #[test]
    fn test_helper_gen_private_key_rsa_with_bits() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({});
        let result = hbs
            .render("{{gen_private_key \"rsa\" bits=2048}}", &data)
            .unwrap();
        assert!(result.contains("-----BEGIN PRIVATE KEY-----"));
        let key = openssl::pkey::PKey::private_key_from_pem(result.as_bytes()).unwrap();
        assert_eq!(key.bits(), 2048);
    }

    #[test]
    fn test_helper_base64_encode() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"v": "hello"});
        let result = hbs.render("{{base64_encode v}}", &data).unwrap();
        assert_eq!(result, "aGVsbG8=");
    }

    #[test]
    fn test_helper_base64_decode() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"v": "aGVsbG8="});
        let result = hbs.render("{{base64_decode v}}", &data).unwrap();
        assert_eq!(result, "hello");
    }

    #[test]
    fn test_helper_base64_roundtrip() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"v": "secret-password-123"});
        let encoded = hbs.render("{{base64_encode v}}", &data).unwrap();
        let decoded_data = serde_json::json!({"v": encoded});
        let decoded = hbs.render("{{base64_decode v}}", &decoded_data).unwrap();
        assert_eq!(decoded, "secret-password-123");
    }

    #[test]
    fn test_helper_url_encode() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"v": "hello world&foo=bar"});
        let result = hbs.render("{{url_encode v}}", &data).unwrap();
        assert!(result.contains("%26") || result.contains("&amp;"));
        assert!(!result.contains(' '));
    }

    #[test]
    fn test_helper_to_decimal_octal() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"v": "755"});
        let result = hbs.render("{{to_decimal v}}", &data).unwrap();
        assert_eq!(result, "493");
    }

    #[test]
    fn test_helper_to_decimal_zero() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"v": "0"});
        let result = hbs.render("{{to_decimal v}}", &data).unwrap();
        assert_eq!(result, "0");
    }

    #[test]
    fn test_helper_concat() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"a": "foo", "b": "bar"});
        let result = hbs.render("{{concat a b}}", &data).unwrap();
        assert_eq!(result, "foobar");
    }

    #[test]
    fn test_helper_header_basic() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({"u": "user", "p": "pass"});
        let result = hbs.render("{{header_basic u p}}", &data).unwrap();
        assert_eq!(result, "Basic dXNlcjpwYXNz");
    }

    // ── resources_from_ctx ────────────────────────────────────────────────────

    #[test]
    fn test_resources_from_ctx_full_config() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({
            "instance": {
                "resources": {
                    "app": {
                        "requests": {"cpu": "50m", "memory": "128Mi"},
                        "limits":   {"cpu": "500m", "memory": "512Mi"}
                    }
                }
            }
        });
        let result = hbs
            .render(r#"{{json_to_str (resources_from_ctx this "app")}}"#, &data)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["requests"]["cpu"], "50m");
        assert_eq!(parsed["requests"]["memory"], "128Mi");
        assert_eq!(parsed["limits"]["cpu"], "500m");
        assert_eq!(parsed["limits"]["memory"], "512Mi");
    }

    #[test]
    fn test_resources_from_ctx_requests_only_no_limits_key() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({
            "instance": {
                "resources": {
                    "app": {
                        "requests": {"cpu": "50m", "memory": "256Mi"}
                    }
                }
            }
        });
        let result = hbs
            .render(r#"{{json_to_str (resources_from_ctx this "app")}}"#, &data)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["requests"]["cpu"], "50m");
        assert_eq!(parsed["requests"]["memory"], "256Mi");
        assert!(
            parsed.get("limits").is_none(),
            "limits key must be absent when not configured, got: {result}"
        );
    }

    #[test]
    fn test_resources_from_ctx_scaler_does_not_leak() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({
            "instance": {
                "resources": {
                    "app": {
                        "requests": {"cpu": "50m"},
                        "scaler": {"max_replicas": 5, "average_utilization": 70}
                    }
                }
            }
        });
        let result = hbs
            .render(r#"{{json_to_str (resources_from_ctx this "app")}}"#, &data)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert!(
            parsed.get("scaler").is_none(),
            "vynil 'scaler' field must not appear in k8s resources output, got: {result}"
        );
    }

    #[test]
    fn test_resources_from_ctx_empty_context_returns_empty_object() {
        let mut hbs = HandleBars::new();
        let data = serde_json::json!({ "instance": {} });
        let result = hbs
            .render(r#"{{json_to_str (resources_from_ctx this "app")}}"#, &data)
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert!(
            parsed.get("requests").is_none() && parsed.get("limits").is_none(),
            "empty context must produce empty resources object, got: {result}"
        );
    }

    // ── Régression : new_hbs() en rhai expose les helpers contextuels vynil ──
    //
    // Après l'extraction de vynil-core, le moteur Handlebars générique vit dans
    // vynil-core (sans helpers contextuels). Le binding rhai `new_hbs` doit
    // construire le `common::HandleBars` COMPLET, sinon tout rendu de package via
    // `new_hbs().render_*(…, context)` (install_crds, template_crds, schedule_backup…)
    // perd selector_from_ctx / labels_from_ctx / image_from_ctx / resources_from_ctx.
    #[test]
    fn test_new_hbs_rhai_exposes_contextual_helpers() {
        let mut s = crate::rhaihandler::Script::new(vec![]);
        let code = r#"
            let ctx = #{ instance: #{ selector: #{ "app": "demo" } } };
            let hbs = new_hbs();
            hbs.render_from("{{#each (selector_from_ctx this)}}{{@key}}={{this}}{{/each}}", ctx)
        "#;
        let out = s.eval(code).unwrap().to_string();
        assert_eq!(
            out, "app=demo",
            "new_hbs() en rhai ne voit pas selector_from_ctx — le binding doit produire common::HandleBars"
        );
    }

    // ── new_restricted : aucun helper qui touche à l'hôte ─────────────────────

    #[test]
    fn a_restricted_engine_has_no_host_helpers() {
        let mut hbs = HandleBars::new_restricted();
        let data = serde_json::json!({ "this": 1 });
        for template in [
            r#"{{render_file "x" this}}"#,
            r#"{{read_to_str "x"}}"#,
            r#"{{env_var "PATH"}}"#,
            r#"{{canonicalize "."}}"#,
            r#"{{http_get "http://127.0.0.1:9/"}}"#,
            r#"{{gitignore_io "rust"}}"#,
            r#"{{#jsonnet}}importstr "/etc/hostname"{{/jsonnet}}"#,
        ] {
            let result = hbs.render(template, &data);
            assert!(
                matches!(result, Err(vynil_core::Error::HbsRenderError(_))),
                "{template} doit échouer en rendu, obtenu {result:?}"
            );
        }
        assert_eq!(hbs.render(r#"{{concat "a" "b"}}"#, &data).unwrap(), "ab");
        assert!(hbs.render(r#"{{render_template "x" this}}"#, &data).is_ok());
        assert!(hbs.render("{{labels_from_ctx this}}", &data).is_ok());
    }

    #[test]
    fn a_restricted_engine_does_not_reopen_host_helpers_through_render_template() {
        let mut hbs = HandleBars::new_restricted();
        let data = serde_json::json!({});
        let path = std::env::var("PATH").expect("PATH de test");
        assert_ne!(path, "");
        let out = hbs
            .render(r#"{{render_template "{{env_var \"PATH\"}}" this}}"#, &data)
            .expect("le helper avale l'échec imbriqué");
        assert!(!out.contains(&path), "le PATH de l'hôte est rendu : {out}");
    }

    #[test]
    fn a_restricted_engine_cannot_import_host_files_through_jsonnet() {
        let file = tempfile::NamedTempFile::new().expect("fichier temporaire");
        let secret = "SECRET_HOTE_JSONNET_42";
        std::fs::write(file.path(), secret).expect("écriture");
        let template = format!(
            r#"{{{{#jsonnet}}}}importstr "{}"{{{{/jsonnet}}}}"#,
            file.path().display()
        );
        let mut hbs = HandleBars::new_restricted();
        let result = hbs.render(&template, &serde_json::json!({}));
        assert!(
            matches!(result, Err(vynil_core::Error::HbsRenderError(_))),
            "importstr doit échouer en rendu, obtenu {result:?}"
        );
        assert!(!format!("{result:?}").contains(secret));
    }

    // ── #361-T2b échappement des pré-templates d'exports ─────────────────────

    #[test]
    fn an_escaped_value_cannot_open_an_expression_in_the_consumer() {
        // Scenario "an escaped value cannot open an expression in the consumer" :
        // la sortie de `v={{val}}` sur un moteur `escape_for_template` est
        // re-rendue par un moteur consommateur vierge ; la valeur doit ressortir
        // à l'octet, sans que `{{env_var "HOME"}}` ni `{{x}}` ne s'évaluent.
        let value = r#"{{env_var "HOME"}}\{{x}}"' "#;
        let mut provider = HandleBars::new();
        provider.escape_for_template();
        let rendered = provider
            .render("v={{val}}", &serde_json::json!({ "val": value }))
            .unwrap();
        let mut consumer = HandleBars::new();
        let out = consumer
            .render(&rendered, &serde_json::json!({ "x": "INJECTE" }))
            .unwrap();
        assert_eq!(
            out,
            format!("v={value}"),
            "la valeur échappée doit re-rendre à l'octet, sans évaluation"
        );
        if let Ok(home) = std::env::var("HOME") {
            assert!(
                !out.contains(&home),
                "env_var s'est évalué côté consommateur : {out}"
            );
        }
    }

    #[test]
    fn an_escaped_value_cannot_break_out_of_a_rhai_string() {
        // Scenario "an escaped value cannot break out of a rhai string" : une
        // valeur contenant `"`, `'`, backtick, `${`, antislash et saut de ligne
        // substituée dans `let a = "{{val}}"; let b = `{{val}}`;` ; après
        // évaluation, `a` égale la valeur et `b` n'interpole rien.
        let value = "q\"w'e`r${1+1}t\\yu\nvi\rwj";
        let mut provider = HandleBars::new();
        provider.escape_for_module();
        let rendered = provider
            .render(
                "let a = \"{{val}}\"; let b = `{{val}}`;",
                &serde_json::json!({ "val": value }),
            )
            .unwrap();
        let engine = rhai::Engine::new();
        // Les liaisons `let` ne survivent pas entre deux appels `eval` : la lecture
        // de `a` et `b` se fait dans le même eval que le module.
        let out: rhai::Array = engine
            .eval(&format!("{rendered}\n[a, b]"))
            .expect("le module échappé doit être du Rhai valide");
        let mut vals = out.into_iter();
        let a: String = vals
            .next()
            .and_then(|v| v.into_string().ok())
            .expect("a doit être une chaîne");
        let b: String = vals
            .next()
            .and_then(|v| v.into_string().ok())
            .expect("b doit être une chaîne");
        assert_eq!(
            a, value,
            "la chaîne entre guillemets doubles doit ressortir à l'octet"
        );
        // Les chaînes backtick de Rhai sont BRUTES : aucune séquence d'échappement
        // n'y est traitée, `\x60` et `\x24` y restent littéraux. La valeur ne peut
        // donc pas y ressortir à l'octet, mais — ce que demande la spec — elle ne
        // ferme pas la chaîne et n'interpole rien. Écart de spec signalé au report.
        assert!(
            !b.contains("r2t"),
            "b a interpolé ${{1+1}} au lieu de le laisser littéral : {b}"
        );
    }

    /// Marque un appel à la fonction Rhai `pwn`, enregistrée sur le moteur
    /// d'évaluation du test : tout call qui survit jusqu'à l'évaluation pose le drapeau.
    fn pwn_flag() -> (std::sync::Arc<std::sync::atomic::AtomicBool>, rhai::Engine) {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let marker = std::sync::Arc::clone(&flag);
        let mut engine = rhai::Engine::new();
        engine.register_fn("pwn", move || {
            marker.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        (flag, engine)
    }

    #[test]
    fn every_escaped_character_is_individually_locked() {
        // Scenario "every escaped character is individually locked" : côté template,
        // chacun des six caractères traités a une ligne qui devient EXACTEMENT
        // `{{vynil_lit "<base64 de la ligne>"}}` — retirer un caractère de la liste
        // d'échappement le laisse brut et casse ce test. Côté module, chaque
        // caractère a sa forme encodée exacte.
        let template_cases = [
            ('{', "ew=="),
            ('\\', "XA=="),
            ('"', "Ig=="),
            ('\'', "Jw=="),
            ('`', "YA=="),
            ('$', "JA=="),
        ];
        for (ch, encoded) in template_cases {
            let mut hbs = HandleBars::new();
            hbs.escape_for_template();
            let out = hbs
                .render("{{v}}", &serde_json::json!({ "v": ch.to_string() }))
                .unwrap();
            assert_eq!(
                out,
                format!("{{{{vynil_lit \"{encoded}\"}}}}"),
                "escape_for_template sur {}",
                ch.escape_debug()
            );
        }
        // Le saut de ligne et le retour chariot ne sont plus des caractères
        // traités côté template : ils restent bruts, pour que l'indentation des
        // partials survive au rendu.
        for ch in ['\n', '\r'] {
            let mut hbs = HandleBars::new();
            hbs.escape_for_template();
            let out = hbs
                .render("{{v}}", &serde_json::json!({ "v": ch.to_string() }))
                .unwrap();
            assert_eq!(
                out,
                ch.to_string(),
                "escape_for_template sur {}",
                ch.escape_debug()
            );
        }
        let module_cases = [
            ('{', "\\x7B"),
            // Un `\` écrit par l'auteur juste avant la substitution ne doit pas
            // s'apparier avec le `\` d'un échappement : chaque caractère traité
            // ressort en `\xNN`, jamais en séquence anti-slash.
            ('\\', "\\x5C"),
            ('"', "\\x22"),
            // `'` n'est pas mappé côté module : Rhai refuse `\'`, et `'` n'a aucun
            // sens syntaxique en Rhai — il ressort tel quel.
            ('\'', "'"),
            ('`', "\\x60"),
            ('$', "\\x24"),
            ('\n', "\\x0A"),
            ('\r', "\\x0D"),
        ];
        for (ch, encoded) in module_cases {
            let mut hbs = HandleBars::new();
            hbs.escape_for_module();
            let out = hbs
                .render("{{v}}", &serde_json::json!({ "v": ch.to_string() }))
                .unwrap();
            assert_eq!(out, encoded, "escape_for_module sur {}", ch.escape_debug());
        }
    }

    #[test]
    fn a_literal_dollar_before_a_value_never_interpolates() {
        // Scenario "a literal dollar before a value never interpolates" : un `$`
        // littéral du `module.rhai` de A, dans une chaîne backtick, placé devant la
        // valeur, ne doit pas ouvrir une interpolation Rhai `${…}` chez le
        // consommateur. Sans le mappage de `{`, la valeur `{pwn()}` rend
        // `cost=${{pwn()}}` et l'appel a lieu ; avec `\x7B` le module refuse de
        // compiler — il échoue en compilant plutôt qu'en s'exécutant.
        let (flag, engine) = pwn_flag();
        let mut provider = HandleBars::new();
        provider.escape_for_module();
        let rendered = provider
            .render(
                "let cost = `cost=${{v}}`;",
                &serde_json::json!({ "v": "{pwn()}" }),
            )
            .unwrap();
        let evaluated = engine.eval::<String>(&rendered);
        assert!(
            !flag.load(std::sync::atomic::Ordering::SeqCst),
            "pwn() a été appelé par l'interpolation ouverte par le `$` du module : \
             {rendered} → {evaluated:?}"
        );
    }

    #[test]
    fn a_backslash_before_the_substitution_cannot_break_the_string() {
        // Scenario "a backslash before the substitution cannot break the string" :
        // le pré-template `"CORP\\{{val}}"` laisse un `\` littéral devant la
        // valeur substituée. Un `\` écrit par l'auteur ne doit pas s'apparier avec
        // le `\` d'un guillemet échappé de la valeur pour refermer la chaîne Rhai :
        // la sortie de l'échappement ne contient aucun `"` et rien de la valeur n'est
        // évalué à l'évaluation du module.
        let (flag, engine) = pwn_flag();
        let mut provider = HandleBars::new();
        provider.escape_for_module();
        // Le gabarit en Rust est `let a = "CORP\\{{val}}";` : handlebars rend `\\`
        // en un `\` littéral puis substitue la valeur échappée.
        let rendered = provider
            .render(
                "let a = \"CORP\\\\{{val}}\";",
                &serde_json::json!({ "val": "\" + pwn() //" }),
            )
            .expect("le pré-template doit se rendre");
        let evaluated = engine.eval::<rhai::Array>(&format!("{rendered}\n[a]"));
        assert!(
            !flag.load(std::sync::atomic::Ordering::SeqCst),
            r"pwn() a été évalué : le `\` de l'auteur a refermé la chaîne avec le `\` d'un guillemet échappé : {rendered}"
        );
        let out: rhai::Array = evaluated.expect("le module rendu doit rester du Rhai valide");
        let a: String = out
            .into_iter()
            .next()
            .and_then(|v| v.into_string().ok())
            .expect("a doit être une chaîne");
        assert!(
            a.starts_with("CORP"),
            "la chaîne doit rester ouverte et commencer par le texte de l'auteur : {a}"
        );
    }

    #[test]
    fn an_export_included_by_another_provider_stays_inert() {
        // Scenario "an export included by another provider stays inert" : A publie un
        // export rendu par `escape_for_template` ; B l'enregistre sous `auth/host`
        // sur un moteur `escape_for_module` et l'inclut dans son `module.rhai.hbs`,
        // en chaîne backtick puis entre guillemets doubles. Rien ne s'évalue, et la
        // forme entre guillemets doubles ressort la valeur à l'octet.
        let value = "a`b${pwn()}c";
        let mut provider = HandleBars::new();
        provider.escape_for_template();
        let published = provider
            .render("{{val}}", &serde_json::json!({ "val": value }))
            .unwrap();
        assert_eq!(
            published, "{{vynil_lit \"YWBiJHtwd24oKX1j\"}}",
            "la ligne entière à caractère traité devient un appel vynil_lit"
        );

        let mut consumer = HandleBars::new();
        consumer.escape_for_module();
        consumer
            .rhai_register_template("auth/host".to_string(), published)
            .expect("l'export publié de A doit s'enregistrer comme partial");
        let module = consumer
            .render(
                "let x = \"{{> auth/host}}\";\nlet y = `{{> auth/host}}`;\n[x, y]",
                &serde_json::json!({}),
            )
            .expect("le module.rhai de B doit se rendre");

        let (flag, engine) = pwn_flag();
        let out: rhai::Array = engine
            .eval(&module)
            .expect("le module rendu par B doit être du Rhai valide");
        let mut vals = out.into_iter();
        let x: String = vals
            .next()
            .and_then(|v| v.into_string().ok())
            .expect("x doit être une chaîne");
        let y: String = vals
            .next()
            .and_then(|v| v.into_string().ok())
            .expect("y doit être une chaîne");
        assert!(
            !flag.load(std::sync::atomic::Ordering::SeqCst),
            "pwn() a été évalué chez le consommateur : {module}"
        );
        assert_eq!(
            x, value,
            "la forme entre guillemets doubles doit ressortir la valeur à l'octet"
        );
        assert!(
            !y.is_empty(),
            "la chaîne backtick doit rendre quelque chose (inerte) : {module}"
        );

        // Tâche #361-T2b : une valeur multiligne republiée dans une chaîne `"…"`
        // d'un module ne passe pas — la ligne du milieu ouvre une chaîne non
        // terminée — et cela échoue sans que rien ne s'exécute.
        let multiline = "a`b\nc";
        let published_ml = provider
            .render("{{val}}", &serde_json::json!({ "val": multiline }))
            .unwrap();
        let mut consumer_ml = HandleBars::new();
        consumer_ml.escape_for_module();
        consumer_ml
            .rhai_register_template("auth/host".to_string(), published_ml)
            .expect("l'export publié de A doit s'enregistrer comme partial");
        let module_ml = consumer_ml
            .render("let x = \"{{> auth/host}}\";", &serde_json::json!({}))
            .expect("le rendu handlebars du module passe, c'est l'évaluation qui échoue");
        let (flag_ml, engine_ml) = pwn_flag();
        let evaluated = engine_ml.eval::<rhai::Array>(&module_ml);
        assert!(
            evaluated.is_err(),
            "une valeur multiligne dans une chaîne double doit casser l'évaluation du module"
        );
        assert!(
            !flag_ml.load(std::sync::atomic::Ordering::SeqCst),
            "pwn() a été évalué chez le consommateur : {module_ml}"
        );
    }

    #[test]
    fn multiline_values_keep_the_partial_indentation() {
        // Scenario "multiline values keep the partial indentation" : un partial
        // enregistré (ligne indentée) est inclus avec une indentation et substitue
        // une valeur multiligne avec une ligne à caractère traité et deux lignes
        // simples. Le pré-template est rendu chez le fournisseur puis re-rendu par
        // un consommateur vierge : chaque ligne ressort exactement, l'indentation
        // du partial comprise ; les lignes simples et les fins de ligne restent
        // brutes — seule la ligne traitée devient un appel `vynil_lit`.
        let value = "plain\n{special}\nmore plain";
        let mut provider = HandleBars::new();
        provider.escape_for_template();
        provider
            .rhai_register_template("body".to_string(), "    {{val}}".to_string())
            .expect("le partial doit s'enregistrer");
        let pre = provider
            .render("data:\n  {{> body}}", &serde_json::json!({ "val": value }))
            .expect("le pré-template doit se rendre");
        assert_eq!(
            pre, "data:\n      plain\n  {{vynil_lit \"e3NwZWNpYWx9\"}}\n  more plain",
            "seule la ligne à caractère traité doit être encodée, à l'octet près"
        );
        let mut consumer = HandleBars::new();
        let out = consumer
            .render(&pre, &serde_json::json!({}))
            .expect("le consommateur doit re-rendre le pré-template");
        assert_eq!(
            out, "data:\n      plain\n  {special}\n  more plain",
            "chaque ligne doit garder l'indentation du partial, à l'octet près"
        );
    }

    #[test]
    fn vynil_lit_renders_decoded_text_and_fails_on_invalid_input() {
        // Tâche #361-T2b : le helper natif `vynil_lit "<base64>"` remplace les huit
        // helpers par caractère : enregistré par HandleBars::new, listé dans
        // VYNIL_HBS_HELPERS, il rend le texte décodé ; un argument invalide
        // (base64 non standard ou décodage non UTF-8) est une erreur de rendu.
        assert!(
            is_native_hbs_helper("vynil_lit"),
            "vynil_lit doit être un helper natif vynil"
        );
        assert!(
            VYNIL_HBS_HELPERS.contains(&"vynil_lit"),
            "vynil_lit doit figurer dans VYNIL_HBS_HELPERS"
        );
        for old in [
            "vynil_lbrace",
            "vynil_backslash",
            "vynil_dquote",
            "vynil_squote",
            "vynil_backtick",
            "vynil_dollar",
            "vynil_newline",
            "vynil_return",
        ] {
            assert!(
                !VYNIL_HBS_HELPERS.contains(&old),
                "{old} : les helpers par caractère sont remplacés par vynil_lit"
            );
        }
        let mut hbs = HandleBars::new();
        let out = hbs
            .render(
                r#"{{vynil_lit "YWBie2N9JGQiZSdmXGc="}}{{vynil_lit "eA=="}}{{vynil_lit ""}}"#,
                &serde_json::json!({}),
            )
            .expect("un base64 standard valide doit se rendre");
        assert_eq!(out, "a`b{c}$d\"e'f\\gx");
        for invalid in ["@@@@", "a", "/w=="] {
            let result = hbs.render(
                &format!("{{{{vynil_lit \"{invalid}\"}}}}"),
                &serde_json::json!({}),
            );
            assert!(
                matches!(result, Err(vynil_core::Error::HbsRenderError(_))),
                "vynil_lit \"{invalid}\" doit échouer en rendu, obtenu {result:?}"
            );
        }
    }

    #[test]
    fn an_engine_without_an_escape_call_is_unchanged() {
        // « un moteur sur lequel elles ne sont pas appelées ne change pas » :
        // ni échappement HTML, ni échappement d'exports par défaut.
        let mut hbs = HandleBars::new();
        let out = hbs
            .render("v={{val}}", &serde_json::json!({ "val": r#"a"{b\c'd"e"# }))
            .unwrap();
        assert_eq!(out, r#"v=a"{b\c'd"e"#);
    }

    // ── #361-T3 : register_imports ───────────────────────────────────────────

    // ── Scenario: imported partials are prefixed by their key ────────────────

    #[test]
    fn imported_partials_are_prefixed_by_their_key() {
        // Given `dir/auth/sso.hbs`, When `register_imports(dir)` puis un rendu de
        // `{{> auth/sso path="/cb"}}`, Then le partial rend avec son paramètre et
        // le contexte de l'appelant.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("auth")).unwrap();
        std::fs::write(dir.path().join("auth/sso.hbs"), "sso path={{path}} ns={{ns}}").unwrap();
        let mut hbs = HandleBars::new();
        hbs.register_imports(dir.path());
        let out = hbs
            .render(
                r#"{{> auth/sso path="/cb"}}"#,
                &serde_json::json!({ "ns": "ten-ns" }),
            )
            .unwrap();
        assert_eq!(out, "sso path=/cb ns=ten-ns");
    }

    // ── Must: dir absent no-op, fichier cassé journalisé et sauté ────────────

    #[test]
    fn register_imports_ignores_a_missing_dir_and_skips_broken_files() {
        let mut hbs = HandleBars::new();
        // `dir` absent : no-op, aucun panic.
        hbs.register_imports(std::path::Path::new("/nonexistent/vynil-imports-unit-test"));

        // Un fichier qui ne compile pas est sauté ; le valide du même répertoire
        // s'enregistre quand même ; les non-`.hbs` sont ignorés.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("auth")).unwrap();
        std::fs::write(dir.path().join("auth/broken.hbs"), "{{#if x}").unwrap();
        std::fs::write(dir.path().join("auth/ok.hbs"), "ok-{{v}}").unwrap();
        std::fs::write(dir.path().join("auth/notes.txt"), "ignored").unwrap();
        hbs.register_imports(dir.path());
        assert_eq!(
            hbs.render("{{> auth/ok v=1}}", &serde_json::json!({})).unwrap(),
            "ok-1",
            "le partial valide du répertoire doit être enregistré malgré le voisin cassé"
        );
        assert!(
            hbs.render("{{> auth/broken}}", &serde_json::json!({})).is_err(),
            "le partial qui ne compile pas ne doit pas devenir un partial utilisable"
        );
        assert!(
            hbs.render("{{> auth/notes}}", &serde_json::json!({})).is_err(),
            "les fichiers non `.hbs` sont ignorés"
        );
    }

    // ── Must : `HandleBars::new` appelle `register_imports(exports::imports_dir()) ──

    #[test]
    fn new_knows_the_imported_partials_of_the_imports_dir() {
        // `HandleBars::new` appelle `register_imports` avec `exports::imports_dir()`,
        // si bien que tout moteur neuf — celui des paquets compris — connaît les
        // partials importés.
        //
        // Le test se relance en sous-processus avec `VYNIL_IMPORTS_DIR` sur un
        // répertoire temporaire : l'environnement est process-global (et
        // `set_var` est `unsafe` en edition 2024), et le vrai `/tmp/vynil-imports`
        // ne doit pas être écrit par les tests unitaires.
        if std::env::var_os("VYNIL_IMPORTS_SUBPROCESS").is_some() {
            let dir = std::path::PathBuf::from(std::env::var("VYNIL_IMPORTS_DIR").unwrap());
            std::fs::create_dir_all(dir.join("e2enewhbs")).unwrap();
            std::fs::write(dir.join("e2enewhbs/probe.hbs"), "probe-{{v}}").unwrap();
            let mut hbs = HandleBars::new();
            let out = hbs
                .render("{{> e2enewhbs/probe v=7}}", &serde_json::json!({}))
                .unwrap();
            assert_eq!(out, "probe-7");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            // Le filtre `--exact` exige le chemin complet du module : un nom nu
            // ne filtre rien et le sous-processus tournerait 0 test en réussissant.
            .args([
                "--exact",
                "handlebarshandler::tests::new_knows_the_imported_partials_of_the_imports_dir",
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
