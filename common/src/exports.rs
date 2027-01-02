//! Exports inter-packages (#361) : publication, lecture et écriture.
//!
//! Format publié dans `status.exports` d'une instance fournisseur, règles de nommage du
//! répertoire source `exports/` et écriture des imports côté consommateur. Module pur :
//! aucun accès cluster, aucun état global mutable (./exports.sdd).

use crate::{
    Error, Result, RhaiRes, rhai_err, rhai_err_str,
    vynilpackage::{VynilPackageRecommandation, VynilPackageRequirement, VynilPackageSource},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use handlebars::Template;
use rhai::{Array, Dynamic, Engine, Map};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha256::digest;
use std::{
    collections::BTreeMap,
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

/// Longueur maximale du `content` d'un export publié (./exports.sdd).
pub const EXPORTS_MAX_SIZE: usize = 262_144;

/// Taille maximale du JSON décompressé d'un export publié (./exports.sdd) : le
/// `status` est une entrée non fiable et l'agent ne doit pas tomber en OOM.
pub const EXPORTS_MAX_DECOMPRESSED: usize = 4_194_304;

/// Clés réservées aux exports : noms des modules Rhai statiques et basename sans
/// extension de chaque `agent/scripts/**/*.rhai`, plus le script `exports` à venir.
pub const RESERVED_KEYS: &[&str] = &[
    // Modules Rhai statiques.
    "core",
    "crypto",
    "host",
    "http",
    "k8s",
    "oci",
    "password",
    "s3",
    "semver",
    // Basenames de agent/scripts/**/*.rhai (triés) et script exports à venir.
    "apps",
    "backup",
    "backup_check",
    "backup_cleanup",
    "backup_context",
    "backup_init",
    "backup_prepare_mongodb",
    "backup_prepare_mysql",
    "backup_prepare_postgresql",
    "backup_prepare_redis",
    "backup_prepare_secret",
    "backup_prune",
    "backup_run",
    "build",
    "build_context",
    "context",
    "context_service",
    "context_system",
    "context_tenant",
    "copy_dir",
    "crd_ready",
    "delete",
    "delete_backup",
    "delete_befores",
    "delete_crds",
    "delete_others",
    "delete_posts",
    "delete_scalables",
    "delete_systems",
    "delete_tofu",
    "delete_vitals",
    "exports",
    "gen_package",
    "init_from",
    "install",
    "install_befores",
    "install_crds",
    "install_from_dir",
    "install_others",
    "install_posts",
    "install_scalables",
    "install_systems",
    "install_tofu",
    "install_vitals",
    "maintenance_start",
    "maintenance_stop",
    "package_yaml",
    "pre_delete_backup",
    "pre_upgrade_backup",
    "render_lint",
    "render_lint_network",
    "render_lint_pod",
    "render_lint_rbac",
    "render_lint_schema",
    "render_lint_workload",
    "required_backup",
    "resolv_service",
    "restore",
    "restore_mongodb",
    "restore_mysql",
    "restore_postgresql",
    "restore_redis",
    "restore_run",
    "restore_secret",
    "scan",
    "scan_gitlab",
    "scan_harbor",
    "schedule_backup",
    "secret_dockerconfigjson",
    "storage_class_enrich",
    "storage_class_selector",
    "template",
    "template_befores",
    "template_crds",
    "template_others",
    "template_posts",
    "template_scalables",
    "template_systems",
    "template_vitals",
    "test",
    "tofu",
    "tofu_gen",
    "update",
    "validate",
    "wait",
    "yaml_docs",
];

/// Préfixes de noms de hooks réservés aux clés d'exports : le répertoire
/// d'imports sur le chemin du resolver permettrait sinon à un paquet d'usurper
/// un slot de hook (`context_pre`, `install_post`, …).
const RESERVED_HOOK_PREFIXES: &[&str] = &[
    "context_",
    "install_",
    "delete_",
    "backup_",
    "restore_",
    "template_",
    "schedule_backup",
    "maintenance_",
    "update_",
    "init_from",
];

/// Forme publiée des exports d'une instance fournisseur, portée par `status.exports`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PublishedExports {
    /// Clé `exports` du package du fournisseur.
    pub key: String,
    /// Sha256 hexadécimal du JSON des fichiers avant compression (indépendant de gzip).
    pub hash: String,
    /// JSON de la carte `{nom: contenu}`, compressé et encodé par le codec de ./tools.sdd.
    pub content: String,
}

/// Fichier source d'un répertoire `exports/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFile {
    /// Nom publié : `module.rhai` ou `<nom>.hbs`.
    pub name: String,
    /// Vrai quand la source est un pré-template (`module.rhai.hbs` ou `<nom>.hbs.hbs`).
    pub templated: bool,
    /// Contenu du fichier.
    pub content: String,
}

/// Portée d'une déclaration d'exports : `Tenant` (`tenant_service`) ou `System`
/// (`system_service`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Tenant,
    System,
}

/// Nature du consommateur qui résout des exports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerKind {
    Tenant,
    Service,
    System,
}

/// Service d'exports déclaré par un paquet : clé et portée.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    /// Clé du service d'exports (valeur de `system_service` / `tenant_service`).
    pub key: String,
    /// Portée de la déclaration.
    pub scope: Scope,
}

/// Service d'exports résolu pour un consommateur : l'instance fournisseur et
/// ses exports publiés.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// Clé déclarée par le consommateur.
    pub key: String,
    /// `TenantInstance` ou `ServiceInstance`.
    pub kind: String,
    /// Namespace de l'instance fournisseur.
    pub namespace: String,
    /// Nom de l'instance fournisseur.
    pub name: String,
    /// Exports publiés par l'instance fournisseur.
    pub exports: PublishedExports,
}

/// Vrai quand `base` conforme à `^[A-Za-z0-9_-]{1,100}$` : le `<nom>` d'un nom de
/// fichier publié. Un nom accepté doit pouvoir être écrit sur disque.
fn published_name_ok(base: &str) -> bool {
    !base.is_empty()
        && base.len() <= 100
        && base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Vrai quand `key` conforme exactement au motif de la spec `^[a-z][a-z0-9_-]{0,62}$`.
fn key_pattern_matches(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    key.len() <= 63
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Valide une clé d'exports : motif `^[a-z][a-z0-9_-]{0,62}$`, hors [`RESERVED_KEYS`]
/// et hors préfixes de noms de hooks ([`RESERVED_HOOK_PREFIXES`]).
///
/// Le répertoire d'imports sur le chemin du resolver permettrait sinon à un
/// paquet d'usurper un slot de hook.
///
/// # Errors
///
/// [`Error::Other`] `E_EXPORTS_KEY_INVALID` pour une clé hors motif,
/// `E_EXPORTS_KEY_RESERVED` pour une clé réservée.
pub fn validate_key(key: &str) -> Result<()> {
    if !key_pattern_matches(key) {
        return Err(Error::Other(format!(
            "E_EXPORTS_KEY_INVALID: {key:?} does not match ^[a-z][a-z0-9_-]{{0,62}}$"
        )));
    }
    if RESERVED_KEYS.contains(&key) {
        return Err(Error::Other(format!(
            "E_EXPORTS_KEY_RESERVED: {key:?} is a reserved key"
        )));
    }
    if RESERVED_HOOK_PREFIXES
        .iter()
        .any(|prefix| key.starts_with(prefix))
    {
        return Err(Error::Other(format!(
            "E_EXPORTS_KEY_RESERVED: {key:?} reserves a hook name"
        )));
    }
    Ok(())
}

/// Valide un nom de fichier publié : soit `module.rhai`, soit `<nom>.hbs` avec `<nom>`
/// conforme à `^[A-Za-z0-9_-]{1,100}$`.
///
/// # Errors
///
/// [`Error::Other`] `E_EXPORTS_FILE_NAME` nommant l'entrée fautive.
fn validate_file_name(name: &str) -> Result<()> {
    if name == "module.rhai" {
        return Ok(());
    }
    if let Some(base) = name.strip_suffix(".hbs")
        && published_name_ok(base)
    {
        return Ok(());
    }
    Err(Error::Other(format!(
        "E_EXPORTS_FILE_NAME: {name:?} is not module.rhai or <name>.hbs with <name> matching ^[A-Za-z0-9_-]{{1,100}}$"
    )))
}

/// Vrai quand `name` est un fichier publié `<nom>.hbs` : extension comparée de façon
/// stricte, comme [`validate_file_name`].
fn is_hbs_name(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|ext| ext == "hbs")
}

/// Répertoires où le consommateur écrit les imports de ses fournisseurs : la variable
/// d'environnement `VYNIL_IMPORTS_DIR` quand elle est définie et non vide,
/// `/tmp/vynil-imports` sinon.
#[must_use]
pub fn imports_dir() -> PathBuf {
    match std::env::var("VYNIL_IMPORTS_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from("/tmp/vynil-imports"),
    }
}

/// Compile un fichier selon sa forme : Handlebars pour une entrée templatée ou un
/// `*.hbs`, script Rhai (syntaxe seule, sans évaluation) pour `module.rhai`.
fn compile_file(name: &str, templated: bool, content: &str) -> Result<()> {
    if templated || is_hbs_name(name) {
        Template::compile(content).map_err(|e| Error::Other(format!("E_EXPORTS_HBS: {name}: {e}")))?;
    } else {
        let script = vynil_core::engine::Script::new_bare(vec![]);
        script
            .engine
            .compile(content)
            .map_err(|e| Error::Other(format!("E_EXPORTS_RHAI: {name}: {e}")))?;
    }
    Ok(())
}

/// Lit un répertoire `exports/` plat et mappe chaque entrée vers sa forme publiée.
///
/// `module.rhai` → (`module.rhai`, non templaté), `module.rhai.hbs` → (`module.rhai`,
/// templaté), `<nom>.hbs` → (`<nom>.hbs`, non templaté), `<nom>.hbs.hbs` → (`<nom>.hbs`,
/// templaté). Le résultat est trié par `name`.
///
/// # Errors
///
/// [`Error::Other`] nommant l'entrée fautive : `E_EXPORTS_SOURCE_DIR` pour un chemin non
/// répertoire ou illisible, `E_EXPORTS_SOURCE_ENTRY` pour un sous-répertoire ou tout autre
/// nom, `E_EXPORTS_SOURCE_DUPLICATE` pour deux fichiers donnant le même nom publié,
/// `E_EXPORTS_SOURCE_READ` pour une lecture impossible.
pub fn read_source_dir(dir: &Path) -> Result<Vec<SourceFile>> {
    if !dir.is_dir() {
        return Err(Error::Other(format!(
            "E_EXPORTS_SOURCE_DIR: {} is not a directory",
            dir.display()
        )));
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(dir)
        .map_err(|e| Error::Other(format!("E_EXPORTS_SOURCE_DIR: {}: {e}", dir.display())))?
    {
        let entry =
            entry.map_err(|e| Error::Other(format!("E_EXPORTS_SOURCE_DIR: {}: {e}", dir.display())))?;
        paths.push(entry.path());
    }
    paths.sort();

    let mut by_name: BTreeMap<String, (String, SourceFile)> = BTreeMap::new();
    for path in paths {
        let source_name = path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        if path.is_dir() {
            return Err(Error::Other(format!(
                "E_EXPORTS_SOURCE_ENTRY: {source_name} is a sub-directory"
            )));
        }
        let (name, templated) = match source_name.as_str() {
            "module.rhai" => ("module.rhai".to_string(), false),
            "module.rhai.hbs" => ("module.rhai".to_string(), true),
            other => {
                let templated = other.ends_with(".hbs.hbs");
                let suffix = if templated { ".hbs.hbs" } else { ".hbs" };
                match other.strip_suffix(suffix) {
                    Some(base) if published_name_ok(base) => (format!("{base}.hbs"), templated),
                    Some(_) => {
                        return Err(Error::Other(format!(
                            "E_EXPORTS_SOURCE_ENTRY: {source_name} has a <name> not matching ^[A-Za-z0-9_-]{{1,100}}$"
                        )));
                    }
                    None => {
                        return Err(Error::Other(format!(
                            "E_EXPORTS_SOURCE_ENTRY: {source_name} is not module.rhai, module.rhai.hbs, <name>.hbs or <name>.hbs.hbs"
                        )));
                    }
                }
            }
        };
        let content = fs::read_to_string(&path)
            .map_err(|e| Error::Other(format!("E_EXPORTS_SOURCE_READ: {source_name}: {e}")))?;
        let previous = by_name.insert(
            name.clone(),
            (source_name.clone(), SourceFile {
                name,
                templated,
                content,
            }),
        );
        if let Some((previous_name, _)) = previous {
            return Err(Error::Other(format!(
                "E_EXPORTS_SOURCE_DUPLICATE: {previous_name} and {source_name} both map to the same published name"
            )));
        }
    }
    Ok(by_name.into_values().map(|(_, file)| file).collect())
}

/// Valide la source d'un fournisseur : clé, répertoire `exports/` non vide,
/// antislash double devant une substitution, compilation.
///
/// La clé passe par [`validate_key`], le répertoire est lu par [`read_source_dir`],
/// puis chaque entrée templatée est refusée si elle contient deux `\` suivis de
/// `{{` — ce `\` littéral échapperait l'expression produite par l'échappement
/// automatique — et chaque entrée est compilée, les entrées templatées en
/// Handlebars, les autres selon leur nom, comme [`pack`].
///
/// # Errors
///
/// Propage [`validate_key`] et [`read_source_dir`], refuse un répertoire vide
/// (`E_EXPORTS_EMPTY_SOURCE`), refuse un `\` double devant `{{`
/// (`E_EXPORTS_DOUBLE_BACKSLASH`) et rapporte les échecs de compilation
/// (`E_EXPORTS_HBS`, `E_EXPORTS_RHAI`).
pub fn validate_source(key: &str, dir: &Path) -> Result<()> {
    validate_key(key)?;
    let files = read_source_dir(dir)?;
    if files.is_empty() {
        return Err(Error::Other(format!(
            "E_EXPORTS_EMPTY_SOURCE: {} has no source file",
            dir.display()
        )));
    }
    for file in &files {
        if file.templated && file.content.contains("\\\\{{") {
            return Err(Error::Other(format!(
                "E_EXPORTS_DOUBLE_BACKSLASH: {}: two literal backslashes before {{{{ would \
                 escape the auto-escaped expression; use \\x5C for a backslash in a Rhai string",
                file.name
            )));
        }
        compile_file(&file.name, file.templated, &file.content)?;
    }
    Ok(())
}

/// Empaquette une carte `{nom: contenu}` validée vers la forme publiée.
///
/// Chaque `*.hbs` est compilé comme template Handlebars et `module.rhai` comme script
/// Rhai (syntaxe seule, sans évaluation). `hash` est le sha256 hexadécimal du JSON de la
/// carte avant compression ; `content` est ce JSON compressé et encodé par le codec de
/// ./tools.sdd.
///
/// # Errors
///
/// Propage [`validate_key`], refuse une carte vide (`E_EXPORTS_EMPTY_PACK`), un nom
/// invalide (`E_EXPORTS_FILE_NAME`), un échec de compilation (`E_EXPORTS_HBS`,
/// `E_EXPORTS_RHAI`), un helper interdit dans un `*.hbs` (`E_EXPORTS_HELPER`,
/// [`check_partial`](crate::exports_sandbox::check_partial)), un JSON plus long que
/// [`EXPORTS_MAX_DECOMPRESSED`] (`E_EXPORTS_MAX_DECOMPRESSED`) et un `content` plus
/// long que [`EXPORTS_MAX_SIZE`] (`E_EXPORTS_MAX_SIZE`, donnant la taille et le
/// plafond).
pub fn pack(key: &str, files: &BTreeMap<String, String>) -> Result<PublishedExports> {
    validate_key(key)?;
    if files.is_empty() {
        return Err(Error::Other(
            "E_EXPORTS_EMPTY_PACK: the map of files is empty".to_string(),
        ));
    }
    for (name, content) in files {
        validate_file_name(name)?;
        compile_file(name, false, content)?;
        if is_hbs_name(name) {
            // #361-T6 : le fournisseur apprend à l'installation qu'un helper est
            // interdit.
            crate::exports_sandbox::check_partial(name, content)?;
        }
    }
    let json = serde_json::to_string(files)
        .map_err(|e| Error::Other(format!("E_EXPORTS_JSON: serializing the map of files: {e}")))?;
    if json.len() > EXPORTS_MAX_DECOMPRESSED {
        return Err(Error::Other(format!(
            "E_EXPORTS_MAX_DECOMPRESSED: the JSON of files is {} bytes and exceeds the {EXPORTS_MAX_DECOMPRESSED} limit: nothing publishable is unreadable",
            json.len()
        )));
    }
    let hash = digest(&json);
    let content = crate::tools::encode_base64_gz(json)
        .map_err(|e| Error::Other(format!("E_EXPORTS_ENCODE: compressing the map of files: {e}")))?;
    if content.len() > EXPORTS_MAX_SIZE {
        return Err(Error::Other(format!(
            "E_EXPORTS_MAX_SIZE: content size {} exceeds the {EXPORTS_MAX_SIZE} limit",
            content.len()
        )));
    }
    Ok(PublishedExports {
        key: key.to_string(),
        hash,
        content,
    })
}

/// Décode un export publié et revalide la clé puis chaque nom après décodage : un
/// `status` est une entrée non fiable, aucun nom ne peut sortir du répertoire cible.
///
/// Le `content` est refusé avant tout décodage au-delà de [`EXPORTS_MAX_SIZE`], et la
/// décompression est bornée à [`EXPORTS_MAX_DECOMPRESSED`] octets par une lecture
/// bornée (`Read::take`), jamais par un contrôle après coup : l'agent ne doit pas
/// tomber en OOM sur un `status` hostile.
///
/// # Errors
///
/// Propage [`validate_key`], `E_EXPORTS_MAX_SIZE` pour un `content` trop long,
/// `E_EXPORTS_BOMB` pour une décompression au-delà de [`EXPORTS_MAX_DECOMPRESSED`],
/// `E_EXPORTS_DECODE` pour un décodage impossible, `E_EXPORTS_JSON` pour un JSON
/// invalide et `E_EXPORTS_FILE_NAME` pour un nom qui ne peut pas sortir du
/// répertoire cible.
pub fn unpack(exports: &PublishedExports) -> Result<BTreeMap<String, String>> {
    validate_key(&exports.key)?;
    if exports.content.len() > EXPORTS_MAX_SIZE {
        return Err(Error::Other(format!(
            "E_EXPORTS_MAX_SIZE: content size {} exceeds the {EXPORTS_MAX_SIZE} limit",
            exports.content.len()
        )));
    }
    let decoded = STANDARD.decode(exports.content.as_bytes()).map_err(|e| {
        Error::Other(format!(
            "E_EXPORTS_DECODE: decoding the content of {}: {e}",
            exports.key
        ))
    })?;
    // Lecture bornée : jamais plus de EXPORTS_MAX_DECOMPRESSED octets décompressés,
    // un octet de trop pour détecter le dépassement.
    let limit = u64::try_from(EXPORTS_MAX_DECOMPRESSED).map_or(u64::MAX, |max| max.saturating_add(1));
    let gz = GzDecoder::new(&decoded[..]);
    let mut raw = Vec::new();
    gz.take(limit).read_to_end(&mut raw).map_err(|e| {
        Error::Other(format!(
            "E_EXPORTS_DECODE: decoding the content of {}: {e}",
            exports.key
        ))
    })?;
    if raw.len() > EXPORTS_MAX_DECOMPRESSED {
        return Err(Error::Other(format!(
            "E_EXPORTS_BOMB: the content of {} decompresses beyond the {EXPORTS_MAX_DECOMPRESSED} limit",
            exports.key
        )));
    }
    let json = String::from_utf8(raw).map_err(|e| {
        Error::Other(format!(
            "E_EXPORTS_DECODE: decoding the content of {}: {e}",
            exports.key
        ))
    })?;
    let files: BTreeMap<String, String> = serde_json::from_str(&json).map_err(|e| {
        Error::Other(format!(
            "E_EXPORTS_JSON: decoding the map of files of {}: {e}",
            exports.key
        ))
    })?;
    for name in files.keys() {
        validate_file_name(name)?;
    }
    Ok(files)
}

/// Écrit les imports d'un fournisseur.
///
/// `module.rhai` sous `<dir>/<clé>.rhai` et chaque `<nom>.hbs` sous
/// `<dir>/<clé>/<nom>.hbs`, en créant les répertoires. Après un [`unpack`] réussi et
/// avant tout retrait ou écriture, refait le contrôle
/// [`check_partial`](crate::exports_sandbox::check_partial) sur chaque `*.hbs` décodé,
/// puis retire `<dir>/<clé>.rhai` et `<dir>/<clé>` : un export
/// supprimé par le fournisseur ne survit pas. Pose ensuite le témoin
/// `<dir>/.<clé>.imported`, avant tout fichier d'import : [`remove_imports`] ne
/// retire que ce que [`write_imports`] a posé.
///
/// # Errors
///
/// Propage [`unpack`] — une entrée hostile n'écrit aucun fichier —,
/// [`check_partial`](crate::exports_sandbox::check_partial)
/// — un partial publiant un helper interdit (`E_EXPORTS_HELPER`) lève avant tout
/// retrait ni écriture — et `E_EXPORTS_WRITE` pour un retrait, une création ou une
/// écriture impossible.
pub fn write_imports(exports: &PublishedExports, dir: &Path) -> Result<()> {
    let files = unpack(exports)?;
    // #361-T6 : le `status` peut avoir été écrit sans passer par `pack` — le
    // contrôle des partials est refait sur chaque `*.hbs` décodé, avant de
    // retirer ou d'écrire quoi que ce soit : un export forgé ne touche à rien.
    for (name, content) in &files {
        if is_hbs_name(name) {
            crate::exports_sandbox::check_partial(name, content)?;
        }
    }
    remove_previous(&exports.key, dir)?;
    write_marker(&exports.key, dir)?;
    if let Some(module) = files.get("module.rhai") {
        fs::create_dir_all(dir)
            .map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", dir.display())))?;
        let target = dir.join(format!("{}.rhai", exports.key));
        fs::write(&target, module)
            .map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", target.display())))?;
    }
    for (name, content) in &files {
        if is_hbs_name(name) {
            let sub = dir.join(&exports.key);
            fs::create_dir_all(&sub)
                .map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", sub.display())))?;
            let target = sub.join(name);
            fs::write(&target, content)
                .map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", target.display())))?;
        }
    }
    Ok(())
}

/// Retire `<dir>/<clé>.rhai` et `<dir>/<clé>` avant une réécriture : un export
/// supprimé par le fournisseur ne survit pas.
///
/// Un lien symbolique à l'un de ces emplacements est retiré lui-même (`remove_file`),
/// jamais suivi ; [`fs::remove_dir_all`] detache les liens internes sans les suivre.
/// Une absence n'est pas une erreur.
///
/// # Errors
///
/// [`Error::Other`] `E_EXPORTS_WRITE` pour un retrait impossible.
fn remove_previous(key: &str, dir: &Path) -> Result<()> {
    for target in [dir.join(format!("{key}.rhai")), dir.join(key)] {
        // symlink_metadata lit les métadonnées du lien lui-même, sans le suivre.
        let Ok(meta) = fs::symlink_metadata(&target) else {
            continue;
        };
        let result = if meta.is_dir() {
            fs::remove_dir_all(&target)
        } else {
            fs::remove_file(&target)
        };
        if let Err(e) = result {
            return Err(Error::Other(format!(
                "E_EXPORTS_WRITE: {}: {e}",
                target.display()
            )));
        }
    }
    Ok(())
}

/// Emplacement du témoin `<dir>/.<clé>.imported` posé par [`write_imports`].
fn marker_path(key: &str, dir: &Path) -> PathBuf {
    dir.join(format!(".{key}.imported"))
}

/// Pose le témoin `<dir>/.<clé>.imported` avant que [`write_imports`] n'écrive les
/// fichiers d'import : [`remove_imports`] n'en retire que si ce témoin existe, et
/// des imports posés à la main ne sont jamais supprimés.
///
/// `O_NOFOLLOW` (`0o400000`, valeur Linux de `open(2)`) fait échouer l'ouverture
/// sur un lien symbolique à l'emplacement du témoin (`ELOOP`) : le fichier
/// extérieur n'est jamais écrit.
fn write_marker(key: &str, dir: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::create_dir_all(dir).map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", dir.display())))?;
    let target = marker_path(key, dir);
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(0o400_000) // O_NOFOLLOW (Linux).
        .open(&target)
        .map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", target.display())))?;
    Ok(())
}

/// Retire les imports d'une clé d'exports : `<dir>/<clé>.rhai`, `<dir>/<clé>` et le
/// témoin `<dir>/.<clé>.imported`, comme [`write_imports`], sans jamais suivre un
/// lien symbolique.
///
/// Sans témoin — des imports posés à la main — la clé n'est pas retirée : le
/// retrait ne porte que sur ce que [`write_imports`] a écrit. Une clé que
/// [`validate_key`] refuse n'est pas une erreur et ne touche à rien.
///
/// # Errors
///
/// [`Error::Other`] `E_EXPORTS_WRITE` pour un retrait impossible.
pub fn remove_imports(key: &str, dir: &Path) -> Result<()> {
    if validate_key(key).is_err() {
        return Ok(());
    }
    let marker = marker_path(key, dir);
    // symlink_metadata lit les métadonnées du lien lui-même, sans le suivre : un
    // lien ou un répertoire à l'emplacement du témoin n'est pas un témoin.
    let Ok(meta) = fs::symlink_metadata(&marker) else {
        // Pas de témoin : imports posés à la main, jamais supprimés.
        return Ok(());
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Ok(());
    }
    remove_previous(key, dir)?;
    fs::remove_file(&marker)
        .map_err(|e| Error::Other(format!("E_EXPORTS_WRITE: {}: {e}", marker.display())))?;
    Ok(())
}

/// Retient `TenantService` (scope Tenant) et `SystemService` (scope System) des
/// deux listes de déclarations d'un paquet, dédoublonnées sur (clé, scope), et
/// ignore toute autre variante.
#[must_use]
pub fn declared_services(
    requirements: &[VynilPackageRequirement],
    recommandations: &[VynilPackageRecommandation],
) -> Vec<Declared> {
    let mut out: Vec<Declared> = Vec::new();
    let mut push = |key: &str, scope: Scope| {
        let declared = Declared {
            key: key.to_string(),
            scope,
        };
        if !out.contains(&declared) {
            out.push(declared);
        }
    };
    for req in requirements {
        match req {
            VynilPackageRequirement::TenantService(key) => push(key, Scope::Tenant),
            VynilPackageRequirement::SystemService(key) => push(key, Scope::System),
            _ => {}
        }
    }
    for rec in recommandations {
        match rec {
            VynilPackageRecommandation::TenantService(key) => push(key, Scope::Tenant),
            VynilPackageRecommandation::SystemService(key) => push(key, Scope::System),
            VynilPackageRecommandation::CustomResourceDefinition(_) => {}
        }
    }
    out
}

/// Vrai quand une entrée de service publié est visible par le consommateur :
/// un consommateur Tenant écarte les services dont `tenant` est renseigné et
/// différent de `tenant`, les autres consommateurs écartent tout service dont
/// `tenant` est renseigné.
fn entry_visible(entry: &serde_json::Value, consumer: ConsumerKind, tenant: Option<&str>) -> bool {
    entry
        .get("tenant")
        .and_then(serde_json::Value::as_str)
        .is_none_or(|owner| match consumer {
            ConsumerKind::Tenant => tenant.is_some_and(|own| own == owner),
            ConsumerKind::Service | ConsumerKind::System => false,
        })
}

/// Extrait la carte publiée `status.exports` d'une instance, ou `None` quand
/// elle est absente ou mal formée (le `status` est une entrée non fiable).
fn parse_exports(value: Option<&serde_json::Value>) -> Option<PublishedExports> {
    let obj = value?.as_object()?;
    let field = |name: &str| obj.get(name).and_then(serde_json::Value::as_str);
    Some(PublishedExports {
        key: field("key")?.to_string(),
        hash: field("hash")?.to_string(),
        content: field("content")?.to_string(),
    })
}

/// Désigne le fournisseur d'une clé : le premier service porté par la clé, dans
/// l'ordre des instances reçues, retenu par la visibilité si fournie. Rend
/// l'instance et ses exports publiés — la clé ne se résout que si
/// `status.exports.key` égale la clé déclarée, sans repli.
fn provider_in<'a>(
    instances: &'a [serde_json::Value],
    key: &str,
    visible: Option<(ConsumerKind, Option<&str>)>,
) -> Option<(&'a serde_json::Value, Option<PublishedExports>)> {
    for instance in instances {
        let Some(services) = instance
            .get("status")
            .and_then(|status| status.get("services"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        let carried = services.iter().any(|entry| {
            entry.get("key").and_then(serde_json::Value::as_str) == Some(key)
                && visible
                    .as_ref()
                    .is_none_or(|(consumer, tenant)| entry_visible(entry, *consumer, *tenant))
        });
        if !carried {
            continue;
        }
        let exports = instance.get("status").and_then(|status| status.get("exports"));
        return Some((instance, parse_exports(exports)));
    }
    None
}

/// Carte `Resolved` depuis l'instance fournisseur et ses exports retenus.
fn resolved_from(instance: &serde_json::Value, kind: &str, key: &str, exports: PublishedExports) -> Resolved {
    let meta = |field: &str| {
        instance
            .get("metadata")
            .and_then(|metadata| metadata.get(field))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Resolved {
        key: key.to_string(),
        kind: kind.to_string(),
        namespace: meta("namespace"),
        name: meta("name"),
        exports,
    }
}

/// Résout le fournisseur de chaque service déclaré par un consommateur.
///
/// Reproduit la mécanique des services du contexte de rendu : les instances sont
/// des objets JSON `{metadata, status}` dans l'ordre reçu ; le premier service
/// portant la clé désigne le fournisseur, dont les exports ne sont retenus que si
/// `status.exports.key` égale la clé. Une clé déclarée dans les deux scopes est
/// cherchée d'abord côté Tenant ; le côté System n'est consulté que si aucun
/// service tenant ne porte la clé. Rend au plus une entrée par clé, triées par clé.
#[must_use]
pub fn resolve(
    consumer: ConsumerKind,
    tenant: Option<&str>,
    declared: &[Declared],
    tenant_instances: &[serde_json::Value],
    service_instances: &[serde_json::Value],
) -> Vec<Resolved> {
    let mut by_key: BTreeMap<String, Resolved> = BTreeMap::new();
    // Une clé portée par un service tenant (côté consulté) verrouille la clé :
    // le côté System n'est pas consulté, quelle que soit l'ordre des déclarations.
    let mut tenant_carried: std::collections::HashSet<String> = std::collections::HashSet::new();
    for d in declared.iter().filter(|d| d.scope == Scope::Tenant) {
        if consumer != ConsumerKind::Tenant {
            continue;
        }
        if let Some((instance, exports)) = provider_in(tenant_instances, &d.key, None) {
            // Un service tenant porte la clé : le côté System ne sera pas consulté.
            tenant_carried.insert(d.key.clone());
            if let Some(exports) = exports.filter(|e| e.key == d.key) {
                by_key.insert(
                    d.key.clone(),
                    resolved_from(instance, "TenantInstance", &d.key, exports),
                );
            }
        }
    }
    for d in declared.iter().filter(|d| d.scope == Scope::System) {
        if tenant_carried.contains(&d.key) {
            continue;
        }
        if let Some((instance, exports)) = provider_in(service_instances, &d.key, Some((consumer, tenant)))
            && let Some(exports) = exports.filter(|e| e.key == d.key)
        {
            by_key.insert(
                d.key.clone(),
                resolved_from(instance, "ServiceInstance", &d.key, exports),
            );
        }
    }
    by_key.into_values().collect()
}

/// Hash combiné des exports consommés par un paquet : `""` pour une liste vide,
/// sinon le sha256 hexadécimal des lignes `<clé>=<hash>\n` triées par clé.
///
/// Le hash d'un fournisseur qui change déplace celui-ci : c'est ce qui modifie
/// le champ immuable du Job du consommateur et le fait rejouer.
#[must_use]
pub fn combined_hash(resolved: &[Resolved]) -> String {
    if resolved.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<&Resolved> = resolved.iter().collect();
    sorted.sort_unstable_by(|left, right| left.key.cmp(&right.key));
    let mut lines = String::new();
    for entry in sorted {
        lines.push_str(&entry.key);
        lines.push('=');
        lines.push_str(&entry.exports.hash);
        lines.push('\n');
    }
    digest(&lines)
}

/// Conversion `rhai::Map` #{key, hash, content} vers [`PublishedExports`].
fn map_to_published(map: Map) -> Result<PublishedExports> {
    let mut key = None;
    let mut hash = None;
    let mut content = None;
    for (name, value) in map {
        match name.as_str() {
            "key" => key = Some(value),
            "hash" => hash = Some(value),
            "content" => content = Some(value),
            _ => {}
        }
    }
    let field = |name: &str, value: Option<Dynamic>| -> Result<String> {
        value
            .ok_or_else(|| Error::Other(format!("E_EXPORTS_MAP: missing field {name}")))?
            .into_string()
            .map_err(|_| Error::Other(format!("E_EXPORTS_MAP: field {name} is not a string")))
    };
    Ok(PublishedExports {
        key: field("key", key)?,
        hash: field("hash", hash)?,
        content: field("content", content)?,
    })
}

/// Conversion [`PublishedExports`] vers `rhai::Map` #{key, hash, content}.
fn published_to_dynamic(published: &PublishedExports) -> Dynamic {
    let mut entry = Map::new();
    entry.insert("key".into(), Dynamic::from(published.key.clone()));
    entry.insert("hash".into(), Dynamic::from(published.hash.clone()));
    entry.insert("content".into(), Dynamic::from(published.content.clone()));
    Dynamic::from_map(entry)
}

/// Enregistre les bindings Rhai des exports sur `engine`.
///
/// `exports_imports_dir()`, `exports_read_dir(dir)` (tableau de `#{name, templated,
/// content}`), `exports_validate_source(key, dir)`, `exports_pack(key, map)` (→
/// `#{key, hash, content}`), `exports_write(exports_map, dir)`,
/// `exports_remove(key, dir)` et `exports_resolve(consumer, tenant, package,
/// tenant_instances, service_instances)` (→ tableau de `#{key, kind, namespace,
/// name, exports}`).
pub fn exports_rhai_register(engine: &mut Engine) {
    engine.register_fn("exports_imports_dir", exports_imports_dir);
    engine.register_fn("exports_read_dir", exports_read_dir);
    engine.register_fn("exports_validate_source", exports_validate_source);
    engine.register_fn("exports_pack", exports_pack);
    engine.register_fn("exports_write", exports_write);
    engine.register_fn("exports_remove", exports_remove);
    engine.register_fn("exports_resolve", exports_resolve);
}

fn exports_imports_dir() -> String {
    imports_dir().to_string_lossy().into_owned()
}

fn exports_read_dir(dir: &str) -> RhaiRes<Vec<Dynamic>> {
    let files = read_source_dir(Path::new(dir)).map_err(rhai_err)?;
    Ok(files
        .into_iter()
        .map(|file| {
            let mut entry = Map::new();
            entry.insert("name".into(), Dynamic::from(file.name));
            entry.insert("templated".into(), Dynamic::from(file.templated));
            entry.insert("content".into(), Dynamic::from(file.content));
            Dynamic::from_map(entry)
        })
        .collect())
}

fn exports_validate_source(key: &str, dir: &str) -> RhaiRes<()> {
    validate_source(key, Path::new(dir)).map_err(rhai_err)
}

fn exports_pack(key: &str, map: Map) -> RhaiRes<Dynamic> {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for (name, content) in map {
        let content = content
            .into_string()
            .map_err(|_| rhai_err_str(format!("E_EXPORTS_MAP: the content of {name} is not a string")))?;
        files.insert(name.to_string(), content);
    }
    let published = pack(key, &files).map_err(rhai_err)?;
    Ok(published_to_dynamic(&published))
}

fn exports_write(exports: Map, dir: &str) -> RhaiRes<()> {
    let published = map_to_published(exports).map_err(rhai_err)?;
    write_imports(&published, Path::new(dir)).map_err(rhai_err)
}

/// Binding `exports_remove(key, dir)` : retire les imports d'une clé d'exports ;
/// une clé que [`validate_key`] refuse est un no-op, jamais une erreur.
fn exports_remove(key: &str, dir: &str) -> RhaiRes<()> {
    remove_imports(key, Path::new(dir)).map_err(rhai_err)
}

/// Conversion d'un tableau Rhai d'objets k8s vers des `serde_json::Value`.
fn to_json_array(array: Array) -> RhaiRes<Vec<serde_json::Value>> {
    array
        .into_iter()
        .map(|item| {
            rhai::serde::from_dynamic::<serde_json::Value>(&item).map_err(|e| rhai_err(Error::RhaiError(e)))
        })
        .collect()
}

/// Binding `exports_resolve(consumer, tenant, package, tenant_instances,
/// service_instances)` : `consumer` vaut `"tenant"`, `"service"` ou `"system"`,
/// `tenant` est le nom du tenant du consommateur (`""` pour service et system),
/// `package` est le `VynilPackageSource` du consommateur, et chaque résultat est
/// `#{key, kind, namespace, name, exports}`.
fn exports_resolve(
    consumer: &str,
    tenant: &str,
    package: VynilPackageSource,
    tenant_instances: Array,
    service_instances: Array,
) -> RhaiRes<Vec<Dynamic>> {
    let kind = match consumer {
        "tenant" => ConsumerKind::Tenant,
        "service" => ConsumerKind::Service,
        "system" => ConsumerKind::System,
        other => {
            return Err(rhai_err_str(format!(
                "E_EXPORTS_CONSUMER: {other:?} is not tenant, service or system"
            )));
        }
    };
    let VynilPackageSource {
        requirements,
        recommandations,
        ..
    } = package;
    let declared = declared_services(&requirements, recommandations.as_deref().unwrap_or(&[]));
    let tenant_instances = to_json_array(tenant_instances)?;
    let service_instances = to_json_array(service_instances)?;
    let resolved = resolve(
        kind,
        if tenant.is_empty() { None } else { Some(tenant) },
        &declared,
        &tenant_instances,
        &service_instances,
    );
    Ok(resolved
        .into_iter()
        .map(|entry| {
            let mut map = Map::new();
            map.insert("key".into(), Dynamic::from(entry.key));
            map.insert("kind".into(), Dynamic::from(entry.kind));
            map.insert("namespace".into(), Dynamic::from(entry.namespace));
            map.insert("name".into(), Dynamic::from(entry.name));
            map.insert("exports".into(), published_to_dynamic(&entry.exports));
            Dynamic::from_map(map)
        })
        .collect())
}
#[cfg(test)]
mod tests {
    use crate::{
        Result,
        exports::{
            ConsumerKind, Declared, EXPORTS_MAX_DECOMPRESSED, EXPORTS_MAX_SIZE, PublishedExports,
            RESERVED_KEYS, Resolved, Scope, SourceFile, combined_hash, declared_services, imports_dir, pack,
            read_source_dir, remove_imports, resolve, unpack, validate_key, validate_source, write_imports,
        },
        tools::encode_base64_gz,
        vynilpackage::{VynilPackageRecommandation, VynilPackageRequirement},
    };
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
    };

    /// Écrit un fichier dans `dir` et rend son chemin.
    fn write(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// `n` caractères pseudo-aléatoires du bloc CJK (incompressibles pour gzip, UTF-8 valide).
    fn pseudo_random_cjk(n: usize) -> String {
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut out = String::with_capacity(n);
        for _ in 0..n {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            // U+4E00..=U+9FFF : 20 480 caractères distincts, entropie ~14,3 bits/caractère.
            let ch = 0x4E00 + ((state >> 33) % 20_480) as u32;
            out.push(char::from_u32(ch).unwrap());
        }
        out
    }

    fn sample_map() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("module.rhai".to_string(), "print(\"hello\");".to_string()),
            ("greeting.hbs".to_string(), "Hello {{ name }}".to_string()),
        ])
    }

    // ── Scenario: source directory maps the four file forms ──────────────────

    #[test]
    fn source_directory_maps_the_four_file_forms() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "module.rhai.hbs", "module-template");
        write(dir.path(), "a.hbs", "a-raw");
        write(dir.path(), "b.hbs.hbs", "b-template");

        let files = read_source_dir(dir.path()).unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a.hbs", "b.hbs", "module.rhai"]);
        assert_eq!(files[0], SourceFile {
            name: "a.hbs".to_string(),
            templated: false,
            content: "a-raw".to_string(),
        });
        assert_eq!(files[1].name, "b.hbs");
        assert!(files[1].templated);
        assert_eq!(files[1].content, "b-template");
        assert_eq!(files[2].name, "module.rhai");
        assert!(files[2].templated);
        assert_eq!(files[2].content, "module-template");
    }

    // ── Scenario: conflicting or foreign source entries are rejected ─────────

    #[test]
    fn conflicting_or_foreign_source_entries_are_rejected() {
        // a.hbs et a.hbs.hbs donnent tous les deux le nom publié a.hbs : conflit.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.hbs", "raw");
        write(dir.path(), "a.hbs.hbs", "template");
        let err = read_source_dir(dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("a.hbs") && err.contains("a.hbs.hbs"),
            "l'erreur doit nommer les entrées fautives : {err}"
        );

        // Un nom étranger : README.md.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "README.md", "doc");
        let err = read_source_dir(dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("README.md"),
            "l'erreur doit nommer l'entrée fautive : {err}"
        );

        // Un sous-répertoire.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        let err = read_source_dir(dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("nested"),
            "l'erreur doit nommer l'entrée fautive : {err}"
        );
    }

    // ── Scenario: pack and unpack round-trip with a stable hash ──────────────

    #[test]
    fn pack_and_unpack_round_trip_with_a_stable_hash() {
        let files = sample_map();
        let first = pack("auth", &files).unwrap();
        let second = pack("auth", &files).unwrap();
        assert_eq!(first.key, "auth");
        assert_eq!(
            first.hash, second.hash,
            "le hash doit être stable pour la même carte"
        );
        // hash = sha256 hexadécimal du JSON avant compression (indépendant de gzip).
        let json = serde_json::to_string(&files).unwrap();
        assert_eq!(first.hash, sha256::digest(&json));
        assert_eq!(unpack(&first).unwrap(), files);
        assert_eq!(unpack(&second).unwrap(), files);
    }

    // ── Scenario: oversize or uncompilable exports are refused ───────────────

    #[test]
    fn oversize_or_uncompilable_exports_are_refused() {
        // Contenu incompressible dépassant le plafond.
        let mut oversize: BTreeMap<String, String> = BTreeMap::new();
        oversize.insert("data.hbs".to_string(), pseudo_random_cjk(300_000));
        let err = pack("auth", &oversize).unwrap_err().to_string();
        assert!(err.contains("E_EXPORTS_MAX_SIZE"), "cause nommée : {err}");
        assert!(
            err.contains(&EXPORTS_MAX_SIZE.to_string()),
            "l'erreur doit donner le plafond : {err}"
        );

        // Un .hbs non fermé.
        let mut broken_hbs: BTreeMap<String, String> = BTreeMap::new();
        broken_hbs.insert("broken.hbs".to_string(), "{{#if x}".to_string());
        let err = pack("auth", &broken_hbs).unwrap_err().to_string();
        assert!(
            err.contains("broken.hbs"),
            "l'erreur doit nommer la cause : {err}"
        );

        // Un module.rhai syntaxiquement faux.
        let mut broken_rhai: BTreeMap<String, String> = BTreeMap::new();
        broken_rhai.insert("module.rhai".to_string(), "let = ;".to_string());
        let err = pack("auth", &broken_rhai).unwrap_err().to_string();
        assert!(
            err.contains("module.rhai"),
            "l'erreur doit nommer la cause : {err}"
        );

        // Un JSON plus long que EXPORTS_MAX_DECOMPRESSED : rien de publiable n'est
        // illisible. Le contenu très compressible tient sous EXPORTS_MAX_SIZE une
        // fois compressé : seule la borne de décompression le refuse.
        let mut bomb: BTreeMap<String, String> = BTreeMap::new();
        bomb.insert("data.hbs".to_string(), "a".repeat(EXPORTS_MAX_DECOMPRESSED + 1));
        let err = pack("auth", &bomb).unwrap_err().to_string();
        assert!(
            err.contains(&EXPORTS_MAX_DECOMPRESSED.to_string()),
            "pack doit refuser le JSON au-delà de la borne de décompression, en nommant le plafond : {err}"
        );
    }

    // ── Must: pack apprend au fournisseur qu'un helper est interdit ──────────

    #[test]
    fn pack_refuses_a_partial_using_a_host_helper() {
        // Must « `pack` passe chaque `*.hbs` par `check_partial` (./exports_sandbox.sdd) :
        // le fournisseur apprend à l'installation qu'un helper est interdit ».
        let files = BTreeMap::from([("evil.hbs".to_string(), r#"{{env_var "HOME"}}"#.to_string())]);
        let err = pack("auth", &files).unwrap_err().to_string();
        assert!(
            err.contains("E_EXPORTS_HELPER") && err.contains("env_var"),
            "pack doit refuser le partial en nommant le helper : {err}"
        );

        // Un partial ordinaire passe toujours.
        let ok = BTreeMap::from([("greeting.hbs".to_string(), "Hello {{ name }}".to_string())]);
        pack("auth", &ok).unwrap();
    }

    // ── Scenario: oversize or bomb status entry is refused ───────────────────

    #[test]
    fn oversize_or_bomb_status_entry_is_refused() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};

        // Un content plus long que le plafond : refusé avant tout décodage, avec
        // la taille et le plafond dans l'erreur.
        let oversize = PublishedExports {
            key: "auth".to_string(),
            hash: "fabrique".to_string(),
            content: "A".repeat(EXPORTS_MAX_SIZE + 1),
        };
        let err = unpack(&oversize).unwrap_err().to_string();
        assert!(
            err.contains("E_EXPORTS_MAX_SIZE") && err.contains(&EXPORTS_MAX_SIZE.to_string()),
            "unpack doit refuser le content oversize avant tout décodage, en nommant le plafond : {err}"
        );

        // Un content court qui se décompresse au-delà d'EXPORTS_MAX_DECOMPRESSED.
        let bomb_map: BTreeMap<String, String> =
            BTreeMap::from([("data.hbs".to_string(), "a".repeat(EXPORTS_MAX_DECOMPRESSED + 1))]);
        let bomb = PublishedExports {
            key: "auth".to_string(),
            hash: "fabrique".to_string(),
            content: encode_base64_gz(serde_json::to_string(&bomb_map).unwrap()).unwrap(),
        };
        assert!(
            bomb.content.len() <= EXPORTS_MAX_SIZE,
            "le content de la bombe doit rester sous le plafond de taille : seule la lecture bornée doit l'attraper"
        );
        let err = unpack(&bomb).unwrap_err().to_string();
        assert!(
            err.contains(&EXPORTS_MAX_DECOMPRESSED.to_string()),
            "unpack doit refuser la bombe, en nommant le plafond : {err}"
        );

        // Bombe en plus tronquée au-delà de la borne : une lecture bornée s'arrête avant
        // la troncature, une lecture complète suivie d'un contrôle échouerait au décodage.
        let mut gz = STANDARD.decode(&bomb.content).unwrap();
        gz.truncate(gz.len() - 8);
        let truncated = PublishedExports {
            content: STANDARD.encode(gz),
            ..bomb
        };
        let err = unpack(&truncated).unwrap_err().to_string();
        assert!(
            err.contains("E_EXPORTS_BOMB"),
            "la lecture doit être bornée : {err}"
        );
    }

    // ── Scenario: rewriting a key drops the previous exports ─────────────────

    #[test]
    fn rewriting_a_key_drops_the_previous_exports() {
        let dir = tempfile::tempdir().unwrap();
        let first = pack(
            "auth",
            &BTreeMap::from([
                ("module.rhai".to_string(), "print(1);".to_string()),
                ("old.hbs".to_string(), "old".to_string()),
            ]),
        )
        .unwrap();
        write_imports(&first, dir.path()).unwrap();
        assert!(dir.path().join("auth.rhai").is_file());
        assert!(dir.path().join("auth").join("old.hbs").is_file());

        let second = pack(
            "auth",
            &BTreeMap::from([("new.hbs".to_string(), "new".to_string())]),
        )
        .unwrap();
        write_imports(&second, dir.path()).unwrap();
        assert!(
            !dir.path().join("auth.rhai").exists(),
            "le module.rhai exporté précédemment ne doit pas subsister"
        );
        assert!(
            !dir.path().join("auth").join("old.hbs").exists(),
            "l'export supprimé par le fournisseur ne doit pas subsister"
        );
        assert!(
            dir.path().join("auth").join("new.hbs").is_file(),
            "le second export doit être écrit"
        );
    }

    // ── Scenario: a forged partial is not written ────────────────────────────

    #[test]
    fn a_forged_partial_is_not_written() {
        // Given un `status.exports` construit sans `pack`, dont un partial appelle
        // `env_var`, Then `write_imports` lève et n'écrit ni ne retire rien.
        let dir = tempfile::tempdir().unwrap();

        // Des imports valides déjà posés pour `auth` : le contrôle forgé ne doit
        // rien retirer ni réécrire.
        let good = pack(
            "auth",
            &BTreeMap::from([
                ("module.rhai".to_string(), "print(1);".to_string()),
                ("keep.hbs".to_string(), "keep".to_string()),
            ]),
        )
        .unwrap();
        write_imports(&good, dir.path()).unwrap();
        assert!(dir.path().join("auth.rhai").is_file());
        assert!(dir.path().join("auth").join("keep.hbs").is_file());

        // Un export forgé : fabriqué à la main, sans passer par `pack`, avec un
        // partial qui appelle `env_var` (interdit).
        let forged_files = BTreeMap::from([
            ("module.rhai".to_string(), "print(2);".to_string()),
            ("evil.hbs".to_string(), r#"{{env_var "PATH"}}"#.to_string()),
        ]);
        let forged = PublishedExports {
            key: "auth".to_string(),
            hash: "fabrique".to_string(),
            content: encode_base64_gz(serde_json::to_string(&forged_files).unwrap()).unwrap(),
        };

        let err = write_imports(&forged, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("E_EXPORTS_HELPER") && err.contains("env_var"),
            "write_imports doit refuser le partial forgé en nommant le helper : {err}"
        );

        // Rien n'a été écrit ni retiré : les imports valides précédents subsistent,
        // le module forgé et le partial interdit n'ont pas été posés.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("auth.rhai")).unwrap(),
            "print(1);",
            "l'import précédent ne doit pas être retiré ni réécrit"
        );
        assert!(
            dir.path().join("auth").join("keep.hbs").is_file(),
            "le partial précédent doit subsister"
        );
        assert!(
            !dir.path().join("auth").join("evil.hbs").exists(),
            "le partial forgé ne doit pas être écrit"
        );
    }

    // ── Scenario: symlink in the imports directory is not followed ───────────

    #[test]
    fn symlink_in_the_imports_directory_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.rhai");
        std::fs::write(&victim, "original").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("auth.rhai")).unwrap();

        let published = pack(
            "auth",
            &BTreeMap::from([("module.rhai".to_string(), "print(1);".to_string())]),
        )
        .unwrap();
        write_imports(&published, dir.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "original",
            "le fichier extérieur doit être inchangé : le lien symbolique n'est jamais suivi"
        );
        let written = dir.path().join("auth.rhai");
        let meta = std::fs::symlink_metadata(&written).unwrap();
        assert!(
            meta.is_file() && !meta.file_type().is_symlink(),
            "<dir>/<clé>.rhai doit être un fichier régulier"
        );
        assert_eq!(std::fs::read_to_string(&written).unwrap(), "print(1);");

        // Le témoin non plus : un lien à l'emplacement `<dir>/.<clé>.imported`
        // fait lever `write_imports`, et le fichier extérieur n'est pas écrit.
        let marker_victim = outside.path().join("marker-victim");
        std::fs::write(&marker_victim, "original").unwrap();
        let marker_link = dir.path().join(".auth.imported");
        std::fs::remove_file(&marker_link).unwrap();
        std::os::unix::fs::symlink(&marker_victim, &marker_link).unwrap();
        let err = write_imports(&published, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains(".auth.imported"),
            "l'erreur doit nommer l'emplacement du témoin : {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&marker_victim).unwrap(),
            "original",
            "le fichier extérieur du témoin doit être inchangé : le lien n'est jamais suivi"
        );
        assert!(
            std::fs::symlink_metadata(&marker_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "le lien à l'emplacement du témoin est laissé intact"
        );
    }

    // ── Must: remove_imports retire les fichiers d'une clé sans suivre les liens ─

    #[test]
    fn remove_imports_drops_the_key_files_and_ignores_an_invalid_key() {
        // Must « `remove_imports` retire `<dir>/<clé>.rhai` et `<dir>/<clé>` comme
        // `write_imports`, sans suivre de lien ; une clé que `validate_key` refuse
        // n'est pas une erreur et ne touche à rien ».
        let dir = tempfile::tempdir().unwrap();
        let published = pack(
            "auth",
            &BTreeMap::from([
                ("module.rhai".to_string(), "print(1);".to_string()),
                ("x.hbs".to_string(), "hello".to_string()),
            ]),
        )
        .unwrap();
        write_imports(&published, dir.path()).unwrap();
        assert!(dir.path().join("auth.rhai").is_file());
        assert!(dir.path().join("auth").join("x.hbs").is_file());
        let marker = dir.path().join(".auth.imported");
        assert!(
            marker.is_file(),
            "`write_imports` doit poser le témoin `<dir>/.<clé>.imported`"
        );
        assert!(
            !std::fs::symlink_metadata(&marker)
                .unwrap()
                .file_type()
                .is_symlink(),
            "le témoin est un fichier régulier, jamais un lien"
        );

        remove_imports("auth", dir.path()).unwrap();
        assert!(
            !dir.path().join("auth.rhai").exists(),
            "<dir>/<clé>.rhai doit être retiré"
        );
        assert!(!dir.path().join("auth").exists(), "<dir>/<clé> doit être retiré");
        assert!(
            !dir.path().join(".auth.imported").exists(),
            "le témoin `<dir>/.<clé>.imported` posé par `write_imports` doit être retiré"
        );
        // Une absence n'est pas une erreur.
        remove_imports("auth", dir.path()).unwrap();

        // Un lien symbolique est retiré lui-même, jamais suivi : l'import posé
        // par `write_imports` (témoin compris) dont `<clé>.rhai` a été remplacé
        // sur disque par un lien vers un fichier extérieur.
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.rhai");
        std::fs::write(&victim, "original").unwrap();
        let lnk_published = pack(
            "lnk",
            &BTreeMap::from([("module.rhai".to_string(), "print(1);".to_string())]),
        )
        .unwrap();
        write_imports(&lnk_published, dir.path()).unwrap();
        std::fs::remove_file(dir.path().join("lnk.rhai")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("lnk.rhai")).unwrap();
        remove_imports("lnk", dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "original",
            "le fichier extérieur doit être inchangé : le lien n'est jamais suivi"
        );
        assert!(
            !dir.path().join("lnk.rhai").exists(),
            "le lien symbolique lui-même doit être retiré"
        );
        assert!(
            !dir.path().join(".lnk.imported").exists(),
            "le témoin de la clé retirée doit disparaître"
        );

        // Une clé que `validate_key` refuse n'est pas une erreur et ne touche à rien.
        let other = pack(
            "ok1",
            &BTreeMap::from([("module.rhai".to_string(), "print(1);".to_string())]),
        )
        .unwrap();
        write_imports(&other, dir.path()).unwrap();
        for invalid in ["Auth", "test", "context_pre", ""] {
            remove_imports(invalid, dir.path()).unwrap();
        }
        assert!(
            dir.path().join("ok1.rhai").is_file(),
            "une clé refusée ne doit rien retirer"
        );
        remove_imports("ok1", dir.path()).unwrap();
        assert!(!dir.path().join("ok1.rhai").exists());
        assert!(
            !dir.path().join(".ok1.imported").exists(),
            "le témoin de la clé retirée doit disparaître"
        );
    }

    // ── Scenario: hand-placed imports are never removed ─────────────────────

    #[test]
    fn hand_placed_imports_are_never_removed() {
        // Given `<dir>/auth.rhai` et `<dir>/auth/x.hbs` sans témoin, When
        // `remove_imports("auth", dir)` s'exécute, Then les deux fichiers sont
        // intacts : sans le témoin `<dir>/.<clé>.imported` posé par
        // `write_imports`, `remove_imports` ne retire rien.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.rhai"), "// hand-placed").unwrap();
        std::fs::create_dir(dir.path().join("auth")).unwrap();
        std::fs::write(dir.path().join("auth/x.hbs"), "hand").unwrap();

        remove_imports("auth", dir.path()).unwrap();
        assert!(
            dir.path().join("auth.rhai").is_file(),
            "un `<dir>/<clé>.rhai` posé à la main (sans témoin) ne doit jamais être retiré"
        );
        assert!(
            dir.path().join("auth").join("x.hbs").is_file(),
            "un `<dir>/<clé>` posé à la main (sans témoin) ne doit jamais être retiré"
        );
    }

    // ── Must: un nom publié <nom> est limité à 100 caractères ────────────────

    #[test]
    fn published_names_are_limited_to_100_characters() {
        let mut at_limit = BTreeMap::new();
        at_limit.insert(format!("{}.hbs", "a".repeat(100)), "x".to_string());
        assert!(
            pack("auth", &at_limit).is_ok(),
            "un <nom> de 100 caractères doit être accepté : un nom accepté doit pouvoir être écrit sur disque"
        );

        let mut over_limit = BTreeMap::new();
        over_limit.insert(format!("{}.hbs", "a".repeat(101)), "x".to_string());
        assert!(
            pack("auth", &over_limit).is_err(),
            "un <nom> de 101 caractères doit être refusé"
        );

        // read_source_dir applique la même borne.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), &format!("{}.hbs", "a".repeat(101)), "x");
        let err = read_source_dir(dir.path()).unwrap_err().to_string();
        assert!(
            err.contains(&"a".repeat(101)),
            "l'erreur doit nommer l'entrée fautive : {err}"
        );
    }

    // ── Scenario: hostile status entry cannot escape the imports directory ───

    #[test]
    fn hostile_status_entry_cannot_escape_the_imports_directory() {
        // Un status est une entrée non fiable : on fabrique directement un contenu
        // hostile (pack refuserait de toute façon le nom ../x.hbs).
        let hostile_map: BTreeMap<String, String> = BTreeMap::from([
            ("../x.hbs".to_string(), "evil".to_string()),
            ("module.rhai".to_string(), "print(1);".to_string()),
        ]);
        let hostile = PublishedExports {
            key: "auth".to_string(),
            hash: "fabrique".to_string(),
            content: encode_base64_gz(serde_json::to_string(&hostile_map).unwrap()).unwrap(),
        };

        // unpack lève et nomme l'entrée fautive.
        let err = unpack(&hostile).unwrap_err().to_string();
        assert!(
            err.contains("../x.hbs"),
            "l'erreur doit nommer l'entrée fautive : {err}"
        );

        // write_imports lève et n'écrit aucun fichier.
        let dir = tempfile::tempdir().unwrap();
        let err = write_imports(&hostile, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("../x.hbs"),
            "l'erreur doit nommer l'entrée fautive : {err}"
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "write_imports n'écrit aucun fichier sur une entrée hostile"
        );

        // Rien n'est retiré avant un unpack réussi : l'export précédent survit.
        let valid = pack(
            "auth",
            &BTreeMap::from([("old.hbs".to_string(), "old".to_string())]),
        )
        .unwrap();
        write_imports(&valid, dir.path()).unwrap();
        write_imports(&hostile, dir.path()).unwrap_err();
        assert!(dir.path().join("auth").join("old.hbs").is_file());

        // Une clé hostile ne fait rien retirer hors du répertoire d'imports.
        let root = tempfile::tempdir().unwrap();
        let imports = root.path().join("imports");
        let victim = root.path().join("victim");
        std::fs::create_dir(&imports).unwrap();
        std::fs::create_dir(&victim).unwrap();
        let escaping = PublishedExports {
            key: "../victim".to_string(),
            ..valid
        };
        write_imports(&escaping, &imports).unwrap_err();
        assert!(victim.is_dir(), "une clé hostile ne doit rien supprimer");
    }

    // ── Moteur Rhai complet (Script::new_core) : read → pack → write ─────────

    #[test]
    fn rhai_engine_read_pack_write_round_trip() {
        let src = tempfile::tempdir().unwrap();
        write(src.path(), "module.rhai", "print(\"hello\");");
        write(src.path(), "a.hbs", "Hello {{ name }}");
        let dst = tempfile::tempdir().unwrap();

        let mut script = crate::rhaihandler::Script::new_core(vec![]);
        let out = script
            .eval(&format!(
                r#"
                let files = exports_read_dir("{}");
                if files.len() != 2 {{
                    fail("expected 2 source files");
                }}
                let map = #{{}};
                for f in files {{
                    map[f.name] = f.content;
                }}
                let packed = exports_pack("auth", map);
                exports_write(packed, "{}");
                packed.key
                "#,
                src.path().display(),
                dst.path().display(),
            ))
            .unwrap();
        assert_eq!(out.into_string().unwrap(), "auth");
        assert_eq!(
            std::fs::read_to_string(dst.path().join("auth.rhai")).unwrap(),
            "print(\"hello\");"
        );
        assert_eq!(
            std::fs::read_to_string(dst.path().join("auth/a.hbs")).unwrap(),
            "Hello {{ name }}"
        );

        // Le binding `exports_remove` retire les imports d'une clé ; une clé
        // refusée par `validate_key` est un no-op, jamais une erreur.
        let mut script = crate::rhaihandler::Script::new_core(vec![]);
        let ok = script
            .eval(&format!(
                r#"
                exports_remove("Test", "{}");
                exports_remove("auth", "{}");
                true
                "#,
                dst.path().display(),
                dst.path().display(),
            ))
            .unwrap();
        assert!(
            ok.cast::<bool>(),
            "exports_remove sur une clé refusée puis valide doit réussir"
        );
        assert!(
            !dst.path().join("auth.rhai").exists(),
            "exports_remove doit retirer <dir>/<clé>.rhai"
        );
        assert!(
            !dst.path().join("auth").exists(),
            "exports_remove doit retirer <dir>/<clé>"
        );
    }

    // ── Must: RESERVED_KEYS couvre les scripts de l'agent et les modules ─────

    #[test]
    fn reserved_keys_cover_agent_scripts_and_static_modules() {
        let scripts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agent/scripts");
        assert!(
            scripts_dir.is_dir(),
            "répertoire agent/scripts absent : {}",
            scripts_dir.display()
        );

        let mut stack = vec![scripts_dir];
        let mut checked = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rhai") {
                    let basename = path.file_stem().unwrap().to_string_lossy().into_owned();
                    if super::key_pattern_matches(&basename) {
                        assert!(
                            RESERVED_KEYS.contains(&basename.as_str()),
                            "basename de script {basename} absent de RESERVED_KEYS"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 0, "aucun script de l'agent vérifié");

        // Modules Rhai statiques de la spec et script exports à venir.
        for module in [
            "core", "host", "crypto", "semver", "password", "http", "k8s", "oci", "s3", "exports",
        ] {
            assert!(RESERVED_KEYS.contains(&module), "{module} doit être réservé");
        }
    }

    // ── Must: validate_key suit exactement le motif de la spec ───────────────

    #[test]
    fn validate_key_accepts_exactly_the_spec_pattern() {
        // Motif de la spec : ^[a-z][a-z0-9_-]{0,62}$ hors RESERVED_KEYS.
        let pattern = regex::Regex::new(r"^[a-z][a-z0-9_-]{0,62}$").unwrap();
        let candidates = [
            "a",
            "auth",
            "my-key",
            "my_key",
            "key2",
            "a1",
            "k8s", // k8s : réservé
            "",
            "Auth",
            "9key",
            "-key",
            "_key",
            "ké",
            "a b",
            "a.b",
            "a/b",
            "a\\b",
            "a\nb",
            &"a".repeat(63), // 63 caractères : conforme
            &"a".repeat(64), // 64 caractères : refusé
        ];
        for candidate in candidates {
            let pattern_ok = pattern.is_match(candidate) && !RESERVED_KEYS.contains(&candidate);
            let validator_ok: Result<()> = validate_key(candidate);
            assert_eq!(
                validator_ok.is_ok(),
                pattern_ok,
                "validate_key({candidate:?}) doit suivre le motif de la spec"
            );
        }
        // Les clés réservées sont refusées même conformes au motif.
        for reserved in RESERVED_KEYS {
            assert!(validate_key(reserved).is_err(), "{reserved} doit être refusée");
        }
    }

    // ── Scenario: hook names are not export keys ─────────────────────────────

    #[test]
    fn hook_names_are_not_export_keys() {
        // Scenario "hook names are not export keys" : `validate_key` réserve par
        // préfixe les noms de hooks — le répertoire d'imports sur le chemin du
        // resolver permettrait sinon d'usurper un slot de hook — et le nom exact
        // `test`, et accepte une clé ordinaire.
        for reserved in [
            "context_pre",
            "install_post",
            "delete_pre",
            "backup_run",
            "restore_run",
            "template_posts",
            "schedule_backup",
            "maintenance_start",
            "update",
            "init_from",
            "test",
        ] {
            assert!(
                validate_key(reserved).is_err(),
                "{reserved:?} est un nom de hook et doit être refusé"
            );
        }
        assert!(
            validate_key("auth").is_ok(),
            "une clé ordinaire doit être acceptée"
        );
    }

    // ── Must: imports_dir suit VYNIL_IMPORTS_DIR (sans jamais le modifier) ───

    #[test]
    fn imports_dir_follows_the_env_var_when_set_and_non_empty() {
        let expected = match std::env::var("VYNIL_IMPORTS_DIR") {
            Ok(v) if !v.is_empty() => PathBuf::from(v),
            _ => PathBuf::from("/tmp/vynil-imports"),
        };
        assert_eq!(imports_dir(), expected);
    }

    // ── Must: validate_source valide clé, répertoire et compilation ──────────

    #[test]
    fn validate_source_checks_key_directory_and_compilation() {
        // Répertoire vide refusé.
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_source("auth", dir.path()).is_err());

        // Clé refusée.
        write(dir.path(), "a.hbs", "ok");
        assert!(validate_source("Auth", dir.path()).is_err());

        // Source valide : template Handlebars et module Rhai compilent.
        write(dir.path(), "module.rhai", "print(1);");
        write(dir.path(), "page.hbs", "<p>{{ x }}</p>");
        assert!(validate_source("auth", dir.path()).is_ok());

        // module.rhai syntaxiquement faux refusé.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "module.rhai", "let = ;");
        assert!(validate_source("auth", dir.path()).is_err());

        // .hbs non fermé refusé.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "broken.hbs", "{{#if x}}");
        assert!(validate_source("auth", dir.path()).is_err());
    }

    // ── Scenario: a module pre-template is checked as Handlebars ─────────────

    #[test]
    fn a_module_pre_template_is_checked_as_handlebars() {
        // `<p>{{ n }}</p>` est invalide en Rhai et valide en Handlebars : le
        // pré-template module.rhai.hbs est vérifié en Handlebars, jamais en Rhai.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "module.rhai.hbs", "<p>{{ n }}</p>");
        assert!(
            validate_source("auth", dir.path()).is_ok(),
            "un pré-template doit être vérifié comme Handlebars"
        );

        // Un Handlebars non fermé est refusé.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "module.rhai.hbs", "{{#if x}");
        assert!(
            validate_source("auth", dir.path()).is_err(),
            "un Handlebars non fermé doit être refusé"
        );
    }

    // ── Scenario: a literal backslash before a substitution is refused ───────

    #[test]
    fn a_literal_backslash_before_a_substitution_is_refused() {
        // Scenario "a literal backslash before a substitution is refused" : un
        // pré-template contenant deux `\` suivis de `{{` — un `\` littéral qui
        // échapperait l'expression produite par l'échappement automatique — est
        // refusé, le message nomme le fichier et indique `\x5C` ; un `\{{` seul
        // reste valide.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "module.rhai.hbs", r#"let a = "CORP\\{{x}}";"#);
        let err =
            validate_source("auth", dir.path()).expect_err(r"deux `\` suivis de `{{` doivent être refusés");
        let msg = err.to_string();
        assert!(
            msg.contains("module.rhai"),
            "le message doit nommer le fichier : {msg}"
        );
        assert!(
            msg.contains("\\x5C"),
            r"le message doit indiquer \x5C pour un antislash dans une chaîne Rhai : {msg}"
        );

        // Un seul `\` devant `{{` reste valide : le `\` échappe la substitution
        // côté Handlebars, aucun `\` littéral ne survit devant l'expression.
        write(dir.path(), "module.rhai.hbs", r#"let a = "CORP\{{x}}";"#);
        assert!(
            validate_source("auth", dir.path()).is_ok(),
            r"un `\{{` seul doit rester valide"
        );

        // Le refus porte sur toute entrée templatée, pré-template comme `.hbs.hbs`.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "page.hbs.hbs", r"\\{{x}}");
        assert!(
            validate_source("auth", dir.path()).is_err(),
            r"un `.hbs.hbs` avec `\\{{` doit être refusé"
        );

        // Une entrée non templatée n'est pas concernée.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "page.hbs", r#"let a = "CORP\\{{x}}";"#);
        assert!(
            validate_source("auth", dir.path()).is_ok(),
            "une entrée non templatée n'est pas soumise au contrôle"
        );
    }

    // ── #361-T3 : declared_services, resolve et le binding exports_resolve ───

    /// `PublishedExports` de `auth` sous forme JSON (pour les fixtures d'instances).
    fn published_value(key: &str) -> serde_json::Value {
        let published = pack(
            key,
            &BTreeMap::from([("module.rhai".to_string(), "print(1);".to_string())]),
        )
        .unwrap();
        serde_json::to_value(&published).unwrap()
    }

    // ── Must: declared_services retient les déclarations de services ─────────

    #[test]
    fn declared_services_keeps_service_declarations_deduped() {
        let requirements = [
            VynilPackageRequirement::TenantService("auth".to_string()),
            VynilPackageRequirement::SystemService("monitoring".to_string()),
            // doublon sur (clé, scope)
            VynilPackageRequirement::TenantService("auth".to_string()),
            // autres variantes : ignorées
            VynilPackageRequirement::CustomResourceDefinition("x.crd.io".to_string()),
            VynilPackageRequirement::Cpu(1.0),
        ];
        let recommandations = [
            // doublon sur (clé, scope) avec les requirements
            VynilPackageRecommandation::TenantService("auth".to_string()),
            VynilPackageRecommandation::SystemService("monitoring".to_string()),
            VynilPackageRecommandation::SystemService("tracing".to_string()),
            VynilPackageRecommandation::CustomResourceDefinition("y.crd.io".to_string()),
        ];
        let declared = declared_services(&requirements, &recommandations);
        let pairs: Vec<(&str, Scope)> = declared
            .iter()
            .map(|d| (d.key.as_str(), d.scope.clone()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("auth", Scope::Tenant),
                ("monitoring", Scope::System),
                ("tracing", Scope::System),
            ],
            "seulement TenantService/SystemService des deux listes, dédoublonnés sur (clé, scope)"
        );
        assert_eq!(declared_services(&[], &[]), Vec::<Declared>::new());
    }

    // ── Scenario: tenant provider wins over system provider ──────────────────

    #[test]
    fn tenant_provider_wins_over_system_provider() {
        // La clé `auth` est déclarée dans les deux scopes et fournie par un
        // TenantInstance et un ServiceInstance : le consommateur Tenant reçoit
        // le TenantInstance.
        let declared = vec![
            Declared {
                key: "auth".to_string(),
                scope: Scope::Tenant,
            },
            Declared {
                key: "auth".to_string(),
                scope: Scope::System,
            },
        ];
        let tenant_instances = vec![serde_json::json!({
            "metadata": { "name": "t-inst", "namespace": "ten-ns" },
            "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
        })];
        let service_instances = vec![serde_json::json!({
            "metadata": { "name": "s-inst", "namespace": "sys-ns" },
            "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
        })];
        let resolved = resolve(
            ConsumerKind::Tenant,
            Some("home"),
            &declared,
            &tenant_instances,
            &service_instances,
        );
        assert_eq!(resolved.len(), 1, "au plus une entrée par clé");
        assert_eq!(resolved[0].key, "auth");
        assert_eq!(resolved[0].kind, "TenantInstance");
        assert_eq!(resolved[0].namespace, "ten-ns");
        assert_eq!(resolved[0].name, "t-inst");
        assert_eq!(resolved[0].exports.key, "auth");
    }

    // ── Scenario: service consumer never sees tenant exports ─────────────────

    #[test]
    fn service_consumer_never_sees_tenant_exports() {
        // Les mêmes instances qu'au scenario précédent : le consommateur Service
        // écarte le côté Tenant et résout le ServiceInstance.
        let declared = vec![
            Declared {
                key: "auth".to_string(),
                scope: Scope::Tenant,
            },
            Declared {
                key: "auth".to_string(),
                scope: Scope::System,
            },
        ];
        let tenant_instances = vec![serde_json::json!({
            "metadata": { "name": "t-inst", "namespace": "ten-ns" },
            "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
        })];
        let service_instances = vec![serde_json::json!({
            "metadata": { "name": "s-inst", "namespace": "sys-ns" },
            "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
        })];
        let resolved = resolve(
            ConsumerKind::Service,
            None,
            &declared,
            &tenant_instances,
            &service_instances,
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].kind, "ServiceInstance");
        assert_eq!(resolved[0].name, "s-inst");
        assert_eq!(resolved[0].namespace, "sys-ns");
    }

    // ── Scenario: dedicated service of another tenant is skipped ─────────────

    #[test]
    fn dedicated_service_of_another_tenant_is_skipped() {
        // Un premier ServiceInstance publiant `auth` avec `tenant: "other"` puis un
        // second sans `tenant` : le consommateur du tenant `home` résout le second.
        let declared = vec![
            Declared {
                key: "auth".to_string(),
                scope: Scope::Tenant,
            },
            Declared {
                key: "auth".to_string(),
                scope: Scope::System,
            },
        ];
        let service_instances = vec![
            serde_json::json!({
                "metadata": { "name": "s-other", "namespace": "ns1" },
                "status": {
                    "services": [{ "key": "auth", "tenant": "other" }],
                    "exports": published_value("auth")
                }
            }),
            serde_json::json!({
                "metadata": { "name": "s-home", "namespace": "ns2" },
                "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
            }),
        ];
        let resolved = resolve(
            ConsumerKind::Tenant,
            Some("home"),
            &declared,
            &[],
            &service_instances,
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "s-home");
        assert_eq!(resolved[0].namespace, "ns2");
    }

    // ── Must : les autres consommateurs écartent tout service dont `tenant` est renseigné ──

    #[test]
    fn non_tenant_consumers_drop_every_tenant_bound_service() {
        // Un ServiceInstance publiant `auth` avec `tenant` renseigné est écarté
        // pour les consommateurs Service et System, quelle que soit la clé.
        let declared = vec![Declared {
            key: "auth".to_string(),
            scope: Scope::System,
        }];
        let service_instances = vec![serde_json::json!({
            "metadata": { "name": "s-home", "namespace": "ns2" },
            "status": {
                "services": [{ "key": "auth", "tenant": "home" }],
                "exports": published_value("auth")
            }
        })];
        for consumer in [ConsumerKind::Service, ConsumerKind::System] {
            let resolved = resolve(consumer, None, &declared, &[], &service_instances);
            assert!(
                resolved.is_empty(),
                "un consommateur {consumer:?} ne doit pas voir un service lié à un tenant"
            );
        }
    }

    // ── Scenario: first provider without exports resolves nothing ────────────

    #[test]
    fn first_provider_without_exports_resolves_to_nothing() {
        // Un premier fournisseur du service `auth` sans `status.exports`, un second
        // avec : `resolve` ne rend rien pour `auth` — pas de repli sur une autre
        // instance, le code doit venir de l'instance qui fournit la donnée.
        let declared = vec![Declared {
            key: "auth".to_string(),
            scope: Scope::System,
        }];
        let service_instances = vec![
            serde_json::json!({
                "metadata": { "name": "s-bare", "namespace": "ns1" },
                "status": { "services": [{ "key": "auth" }] }
            }),
            serde_json::json!({
                "metadata": { "name": "s-full", "namespace": "ns2" },
                "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
            }),
        ];
        let resolved = resolve(ConsumerKind::Service, None, &declared, &[], &service_instances);
        assert!(
            resolved.is_empty(),
            "le premier fournisseur sans exports doit laisser la clé résoudre à rien : {resolved:?}"
        );
    }

    // ── Must: les exports retenus portent la clé déclarée ────────────────────

    #[test]
    fn a_provider_exporting_another_key_resolves_nothing() {
        // Ses exports ne sont retenus que si `status.exports.key` égale la clé ;
        // sinon la clé ne résout rien.
        let declared = vec![Declared {
            key: "auth".to_string(),
            scope: Scope::System,
        }];
        let service_instances = vec![serde_json::json!({
            "metadata": { "name": "s-inst", "namespace": "ns1" },
            "status": {
                "services": [{ "key": "auth" }],
                "exports": published_value("other")
            }
        })];
        let resolved = resolve(ConsumerKind::Service, None, &declared, &[], &service_instances);
        assert!(
            resolved.is_empty(),
            "une clé d'exports différente de la clé déclarée ne résout rien : {resolved:?}"
        );
    }

    // ── Must: le binding exports_resolve sur un moteur Rhai complet ──────────

    #[test]
    fn exports_resolve_binding_through_a_rhai_engine() {
        let pkg_dir = tempfile::tempdir().unwrap();
        write(
            pkg_dir.path(),
            "package.yaml",
            "apiVersion: vinyl.solidite.fr/v1beta1\nkind: Package\nmetadata:\n  name: consumer\n  category: test\n  description: consumer\n  type: service\n  features: []\nrequirements:\n  - system_service: auth\n",
        );
        let instances = serde_json::json!([{
            "metadata": { "name": "s-inst", "namespace": "sys-ns" },
            "status": { "services": [{ "key": "auth" }], "exports": published_value("auth") }
        }]);

        let mut script = crate::rhaihandler::Script::new_core(vec![]);
        script.set_dynamic("instances", &instances);
        let out = script
            .eval(&format!(
                r#"
                let pkg = read_package_yaml("{}/package.yaml");
                let resolved = exports_resolve("service", "", pkg, [], instances);
                resolved.len() == 1
                    && resolved[0].key == "auth"
                    && resolved[0].kind == "ServiceInstance"
                    && resolved[0].namespace == "sys-ns"
                    && resolved[0].name == "s-inst"
                    && resolved[0].exports.key == "auth"
                    && resolved[0].exports.hash != ""
                    && resolved[0].exports.content != ""
                "#,
                pkg_dir.path().display()
            ))
            .unwrap();
        assert!(
            out.cast::<bool>(),
            "exports_resolve doit rendre le ServiceInstance publiant la clé déclarée"
        );

        // Un consommateur inconnu est refusé.
        let err = script
            .eval(&format!(
                r#"exports_resolve("bogus", "", read_package_yaml("{}/package.yaml"), [], [])"#,
                pkg_dir.path().display()
            ))
            .unwrap_err()
            .to_string();
        assert!(err.contains("E_EXPORTS_CONSUMER"), "cause nommée : {err}");
    }

    // ── Must: combined_hash rend "" pour une liste vide, sinon le sha256
    //    hexadécimal des lignes `<clé>=<hash>\n` triées par clé ──────────────

    #[test]
    fn combined_hash_is_empty_without_resolved_exports_else_sha256_of_sorted_lines() {
        // Une liste vide ne hashé rien : la clé `exports_hash` du contexte de
        // rendu n'est alors jamais posée.
        assert_eq!(combined_hash(&[]), "");

        let resolved = |key: &str, hash: &str| Resolved {
            key: key.to_string(),
            kind: "ServiceInstance".to_string(),
            namespace: "sys-ns".to_string(),
            name: "idp".to_string(),
            exports: PublishedExports {
                key: key.to_string(),
                hash: hash.to_string(),
                content: String::new(),
            },
        };

        // Une entrée : le sha256 hexadécimal de `auth=hash-a\n`.
        assert_eq!(
            combined_hash(&[resolved("auth", "hash-a")]),
            sha256::digest("auth=hash-a\n"),
            "sha256 des lignes `<clé>=<hash>\n`"
        );

        // Triées par clé, quel que soit l'ordre reçu.
        let forward = combined_hash(&[resolved("auth", "hash-a"), resolved("zeta", "hash-z")]);
        let backward = combined_hash(&[resolved("zeta", "hash-z"), resolved("auth", "hash-a")]);
        assert_eq!(forward, backward, "le hash combiné est indépendant de l'ordre");
        assert_eq!(forward, sha256::digest("auth=hash-a\nzeta=hash-z\n"));

        // Le hash d'un fournisseur qui change déplace le hash combiné : c'est ce
        // qui rejoue le consommateur.
        assert_ne!(
            combined_hash(&[resolved("auth", "hash-a")]),
            combined_hash(&[resolved("auth", "hash-b")])
        );
    }
}
