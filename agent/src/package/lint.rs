use clap::{Args, ValueEnum};
use common::{
    Result,
    vynilpackage::{VynilPackageRequirement, VynilPackageSource, VynilPackageType, read_package_yaml},
};
use std::{collections::HashSet, path::PathBuf};

#[derive(ValueEnum, Clone, Debug)]
pub enum OutputFormat {
    #[value(name = "text")]
    Text,
    #[value(name = "json")]
    Json,
}

#[derive(ValueEnum, Clone, Debug)]
pub enum LevelFilter {
    #[value(name = "all")]
    All,
    #[value(name = "warn")]
    Warn,
    #[value(name = "error")]
    Error,
}

#[derive(Args, Debug)]
pub struct Parameters {
    /// Package directory
    #[arg(
        short = 'p',
        long = "package-dir",
        env = "PACKAGE_DIRECTORY",
        default_value = "/tmp/package"
    )]
    pub package_dir: PathBuf,

    /// Configuration directory
    #[arg(short = 'c', long = "config-dir", env = "CONFIG_DIR", default_value = ".")]
    pub config_dir: PathBuf,

    /// Agent script directory (used to resolve shared imports like lib/)
    #[arg(
        short = 's',
        long = "script-dir",
        env = "SCRIPT_DIRECTORY",
        value_name = "SCRIPT_DIRECTORY",
        default_value = "./agent/scripts"
    )]
    pub script_dir: Option<PathBuf>,

    /// Output format
    #[arg(long = "format", default_value = "text")]
    pub format: OutputFormat,

    /// Minimum level to display
    #[arg(long = "level", default_value = "all")]
    pub level: LevelFilter,

    /// `JUnit` output file
    #[arg(long = "junit-output-filename", env = "JUNIT_OUTPUT_FILENAME")]
    pub junit_output_filename: Option<PathBuf>,
}

const fn expected_dirs(pkg_type: &VynilPackageType) -> &[&str] {
    match pkg_type {
        VynilPackageType::System => &["systems", "crds", "scripts", "handlebars"],
        VynilPackageType::Service => &[
            "vitals",
            "scalables",
            "others",
            "befores",
            "posts",
            "handlebars",
            "scripts",
            "crds",
        ],
        VynilPackageType::Tenant => &[
            "vitals",
            "scalables",
            "others",
            "befores",
            "posts",
            "handlebars",
            "scripts",
        ],
    }
}

/// Flag directories that are valid for other package usages but not this one.
fn check_unexpected_dirs(
    package_dir: &std::path::Path,
    package: &VynilPackageSource,
    expected_set: &HashSet<&str>,
    collector: &mut crate::linting::LintResultCollector,
) {
    if let Ok(entries) = std::fs::read_dir(package_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && let Some(dir_name) = path.file_name().and_then(|n| n.to_str())
                && !dir_name.starts_with('.')
                && !expected_set.contains(dir_name)
            {
                // Check if it's a known directory for other types
                let all_known = [
                    "systems",
                    "crds",
                    "vitals",
                    "scalables",
                    "others",
                    "befores",
                    "posts",
                    "pods",
                    "handlebars",
                    "scripts",
                ];
                if all_known.contains(&dir_name) {
                    collector.add(crate::linting::LintFinding {
                        rule: "package/unexpected-dir".to_string(),
                        level: crate::linting::LintLevel::Warn,
                        file: PathBuf::from(dir_name),
                        line: None,
                        column: None,
                        message: format!(
                            "Directory '{}' is not expected for {:?} packages",
                            dir_name, package.metadata.usage
                        ),
                    });
                }
            }
        }
    }
}

/// Run every HBS-related check over the package directories.
///
/// # Errors
///
/// Returns a [`common::Error`] when directory walks or template checks fail at OS level.
fn run_hbs_checks(
    package_dir: &std::path::Path,
    package: &VynilPackageSource,
    config: &crate::linting::LintConfig,
    collector: &mut crate::linting::LintResultCollector,
) -> Result<()> {
    let mut hbs_checker = crate::linting::hbs_checker::HbsChecker::new(package_dir, package, config);

    if let Ok(entries) = std::fs::read_dir(package_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_hbs_files(&path, package_dir, &mut hbs_checker, collector)?;
            }
        }
    }

    if let Ok(entries) = std::fs::read_dir(package_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_rhai_files_for_values(&path, &mut hbs_checker)?;
            }
        }
    }

    collector.extend(hbs_checker.finalize());
    Ok(())
}

/// Run Rhai checks over package directories and inline scripts, then finalize.
///
/// # Errors
///
/// Returns a [`common::Error`] when directory walks fail at OS level.
fn run_rhai_checks(
    rhai_checker: &mut crate::linting::rhai_checker::RhaiChecker,
    package_dir: &std::path::Path,
    package: &VynilPackageSource,
    collector: &mut crate::linting::LintResultCollector,
) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir(package_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_rhai_files(&path, package_dir, rhai_checker, collector)?;
            }
        }
    }

    // Check inline Rhai scripts embedded in package.yaml (value_script, prefly requirements)
    // These run in the operator context (full API) — no import resolution expected.
    if let Some(script) = &package.value_script.clone() {
        let virtual_path = PathBuf::from("package.yaml#value_script");
        let findings = rhai_checker.check_file(&virtual_path, script);
        for finding in findings {
            collector.add(finding);
        }
    }
    for req in &package.requirements.clone() {
        if let VynilPackageRequirement::Prefly { script, name } = req {
            let virtual_path = PathBuf::from(format!("package.yaml#prefly({name})"));
            let findings = rhai_checker.check_file(&virtual_path, script);
            for finding in findings {
                collector.add(finding);
            }
        }
    }

    collector.extend(rhai_checker.finalize());
    Ok(())
}

/// Le finding `package/invalid-manifest` du gate de parse : la position vient d'une
/// redésérialisation du texte du manifeste par la même voie que `read_package_yaml`,
/// seule façon de retrouver le `Location` que `serde_yaml::Error` porte (l'erreur
/// remontée par `read_package_yaml` est déjà aplatie en chaîne).
fn invalid_manifest_finding(
    manifest_path: &std::path::Path,
    error: &common::Error,
) -> crate::linting::LintFinding {
    let (line, column) = std::fs::read_to_string(manifest_path)
        .ok()
        .and_then(|text| {
            let result: Result<VynilPackageSource, serde_yaml::Error> =
                serde_yaml::with::singleton_map_recursive::deserialize(serde_yaml::Deserializer::from_str(
                    &text,
                ));
            result.err().and_then(|e| e.location())
        })
        .map_or((None, None), |loc| (Some(loc.line()), Some(loc.column())));

    crate::linting::LintFinding {
        rule: "package/invalid-manifest".to_string(),
        level: crate::linting::LintLevel::Error,
        file: PathBuf::from("package.yaml"),
        line,
        column,
        message: format!("Failed to parse package.yaml: {error}"),
    }
}

pub fn run(args: &Parameters) -> Result<()> {
    let mut collector = crate::linting::LintResultCollector::new();
    let _config = crate::linting::LintConfig::load(&args.package_dir);

    // Check 1: Missing manifest
    let manifest_path = args.package_dir.join("package.yaml");
    if !manifest_path.exists() {
        collector.add(crate::linting::LintFinding {
            rule: "package/missing-manifest".to_string(),
            level: crate::linting::LintLevel::Error,
            file: PathBuf::from("package.yaml"),
            line: None,
            column: None,
            message: "package.yaml is missing".to_string(),
        });
        collector.prefix_files(&args.package_dir);
        let level_filter = level_filter_to_lint_level(&args.level);
        println!("{}", format_output(&collector, &args.format, level_filter));
        return Err(common::Error::YamlError("Missing package manifest".to_string()));
    }

    let package = match read_package_yaml(&manifest_path) {
        Ok(pkg) => pkg,
        Err(e) => {
            collector.add(invalid_manifest_finding(&manifest_path, &e));
            collector.prefix_files(&args.package_dir);
            let level_filter = level_filter_to_lint_level(&args.level);
            println!("{}", format_output(&collector, &args.format, level_filter));
            return Err(common::Error::YamlError("Invalid package manifest".to_string()));
        }
    };

    // Check 2: Invalid manifest (missing required fields + option schemas)
    check_manifest_fields(&package, &manifest_path, &mut collector);

    let expected = expected_dirs(&package.metadata.usage);
    let expected_set: HashSet<&str> = expected.iter().copied().collect();

    check_unexpected_dirs(&args.package_dir, &package, &expected_set, &mut collector);

    // Check HBS files
    let config = crate::linting::LintConfig::load(&args.package_dir);
    run_hbs_checks(&args.package_dir, &package, &config, &mut collector)?;

    // Check Rhai files
    let mut rhai_checker = crate::linting::rhai_checker::RhaiChecker::new(
        &args.package_dir,
        &args.config_dir,
        args.script_dir.as_deref(),
        &package,
        &config,
    );

    run_rhai_checks(&mut rhai_checker, &args.package_dir, &package, &mut collector)?;

    // Directives en ligne : point unique d'application, après les deux familles de
    // checkers et avant @prefix_files. La source d'un finding est le texte du script
    // inline pour les identités virtuelles du manifeste, sinon le fichier lu sous
    // package_dir ; illisible (répertoire compris) → None → le finding tient.
    collector.apply_inline_disables(|file| {
        let text = file.to_string_lossy();
        if text == "package.yaml#value_script" {
            return package.value_script.clone();
        }
        if let Some(name) = text
            .strip_prefix("package.yaml#prefly(")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            return package.requirements.iter().find_map(|req| {
                if let VynilPackageRequirement::Prefly {
                    script,
                    name: req_name,
                } = req
                    && req_name == name
                {
                    Some(script.clone())
                } else {
                    None
                }
            });
        }
        std::fs::read_to_string(args.package_dir.join(file)).ok()
    });

    collector.prefix_files(&args.package_dir);

    let level_filter = level_filter_to_lint_level(&args.level);
    println!("{}", format_output(&collector, &args.format, level_filter));

    if let Some(junit_path) = &args.junit_output_filename {
        let junit_xml = collector.to_junit();
        std::fs::write(junit_path, junit_xml)
            .map_err(|e| common::Error::YamlError(format!("Failed to write JUnit output: {e}")))?;
    }

    if collector.has_errors() {
        Err(common::Error::YamlError("Linting failed with errors".to_string()))
    } else {
        Ok(())
    }
}

fn check_manifest_fields(
    package: &VynilPackageSource,
    manifest_path: &std::path::Path,
    collector: &mut crate::linting::LintResultCollector,
) {
    let manifest = PathBuf::from("package.yaml");
    let empty_fields: Vec<&str> = [
        ("name", package.metadata.name.is_empty()),
        ("category", package.metadata.category.is_empty()),
        ("description", package.metadata.description.is_empty()),
        ("apiVersion", package.apiVersion.is_empty()),
        ("kind", package.kind.is_empty()),
    ]
    .into_iter()
    .filter_map(|(field, empty)| if empty { Some(field) } else { None })
    .collect();

    for field in empty_fields {
        collector.add(crate::linting::LintFinding {
            rule: "package/invalid-manifest".to_string(),
            level: crate::linting::LintLevel::Error,
            file: manifest.clone(),
            line: None,
            column: None,
            message: format!("Missing required field: {field}"),
        });
    }
    check_options(package, manifest_path, collector);
    check_prerelease_versions(package, manifest_path, collector);
}

fn is_prerelease(version: &str) -> bool {
    let lower = version.to_lowercase();
    lower.contains("alpha") || lower.contains("beta") || lower.contains("rc")
}

fn find_line_with_key(manifest_path: &std::path::Path, key: &str) -> Option<usize> {
    let content = std::fs::read_to_string(manifest_path).ok()?;
    let search = format!("{key}:");
    content.lines().enumerate().find_map(|(i, line)| {
        if line.trim_start().starts_with(&search) {
            Some(i.saturating_add(1))
        } else {
            None
        }
    })
}

fn find_image_tag_line(manifest_path: &std::path::Path, image_name: &str) -> Option<usize> {
    let content = std::fs::read_to_string(manifest_path).ok()?;
    let mut in_images = false;
    let mut images_indent = 0usize;
    let mut in_image = false;
    let mut entry_indent = 0usize;
    let image_key = format!("{image_name}:");

    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len().saturating_sub(trimmed.len());

        if !in_images {
            if trimmed == "images:" {
                in_images = true;
                images_indent = indent;
            }
        } else if !in_image {
            if indent <= images_indent {
                break;
            }
            if trimmed.starts_with(&image_key) {
                in_image = true;
                entry_indent = indent;
            }
        } else {
            if indent <= entry_indent {
                break;
            }
            if trimmed.starts_with("tag:") {
                return Some(i.saturating_add(1));
            }
        }
    }
    None
}

fn check_prerelease_versions(
    package: &VynilPackageSource,
    manifest_path: &std::path::Path,
    collector: &mut crate::linting::LintResultCollector,
) {
    let manifest = PathBuf::from("package.yaml");
    if let Some(app_version) = &package.metadata.app_version
        && is_prerelease(app_version)
    {
        collector.add(crate::linting::LintFinding {
            rule: "package/prerelease-version".to_string(),
            level: crate::linting::LintLevel::Warn,
            file: manifest.clone(),
            line: find_line_with_key(manifest_path, "app_version"),
            column: None,
            message: format!("app_version '{app_version}' contains a pre-release marker (alpha/beta/rc)"),
        });
    }
    if let Some(images) = &package.images {
        for (name, image) in images {
            if let Some(tag) = &image.tag
                && is_prerelease(tag)
            {
                collector.add(crate::linting::LintFinding {
                    rule: "package/prerelease-version".to_string(),
                    level: crate::linting::LintLevel::Warn,
                    file: manifest.clone(),
                    line: find_image_tag_line(manifest_path, name),
                    column: None,
                    message: format!(
                        "Image '{name}' tag '{tag}' contains a pre-release marker (alpha/beta/rc)"
                    ),
                });
            }
        }
    }
}

fn check_options(
    package: &VynilPackageSource,
    manifest_path: &std::path::Path,
    collector: &mut crate::linting::LintResultCollector,
) {
    let manifest = PathBuf::from("package.yaml");
    let line_numbers = crate::linting::find_option_line_numbers(manifest_path);
    let Some(options) = &package.options else { return };
    for (key, val) in options {
        let line = line_numbers.get(key).copied();
        if !val.is_object() {
            collector.add(crate::linting::LintFinding {
                rule: "package/invalid-option-schema".to_string(),
                level: crate::linting::LintLevel::Error,
                file: manifest.clone(),
                line,
                column: None,
                message: format!("Option '{key}': must be an OpenAPI schema object, got scalar value"),
            });
            continue;
        }
        let json_str = serde_json::to_string(val).unwrap_or_default();
        if let Err(e) = serde_json::from_str::<common::vynilpackage::Schema>(&json_str) {
            collector.add(crate::linting::LintFinding {
                rule: "package/invalid-option-schema".to_string(),
                level: crate::linting::LintLevel::Error,
                file: manifest.clone(),
                line,
                column: None,
                message: format!("Option '{key}': invalid OpenAPI schema: {e}"),
            });
            continue;
        }
        let Some(obj) = val.as_object() else {
            continue;
        };
        let has_type_indicator = obj.contains_key("type")
            || obj.contains_key("$ref")
            || obj.contains_key("oneOf")
            || obj.contains_key("anyOf")
            || obj.contains_key("allOf");
        if !has_type_indicator {
            collector.add(crate::linting::LintFinding {
                rule: "package/invalid-option-schema".to_string(),
                level: crate::linting::LintLevel::Error,
                file: manifest.clone(),
                line,
                column: None,
                message: format!("Option '{key}': missing 'type' field in OpenAPI schema"),
            });
        }
        if !obj.contains_key("description") {
            collector.add(crate::linting::LintFinding {
                rule: "package/option-missing-description".to_string(),
                level: crate::linting::LintLevel::Info,
                file: manifest.clone(),
                line,
                column: None,
                message: format!("Option '{key}': no description provided"),
            });
        }
        if obj.get("type").and_then(|t| t.as_str()) == Some("object") && obj.contains_key("properties") {
            collector.add(crate::linting::LintFinding {
                rule: "package/object-properties-unsupported".to_string(),
                level: crate::linting::LintLevel::Warn,
                file: manifest.clone(),
                line,
                column: None,
                message: format!(
                    "Option '{key}': nested 'properties' sub-schema is not supported for type:object; use a flat 'default:' map at the option root instead"
                ),
            });
        }
    }
}

fn format_output(
    collector: &crate::linting::LintResultCollector,
    format: &OutputFormat,
    level_filter: crate::linting::LintLevel,
) -> String {
    match format {
        OutputFormat::Json => collector.to_json(level_filter),
        OutputFormat::Text => collector.to_text(level_filter),
    }
}

const fn level_filter_to_lint_level(filter: &LevelFilter) -> crate::linting::LintLevel {
    match filter {
        LevelFilter::All => crate::linting::LintLevel::Info,
        LevelFilter::Warn => crate::linting::LintLevel::Warn,
        LevelFilter::Error => crate::linting::LintLevel::Error,
    }
}

fn scan_rhai_files(
    dir: &std::path::Path,
    package_dir: &std::path::Path,
    rhai_checker: &mut crate::linting::rhai_checker::RhaiChecker,
    collector: &mut crate::linting::LintResultCollector,
) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_rhai_files(&path, package_dir, rhai_checker, collector)?;
            } else if path.extension().and_then(|e| e.to_str()) == Some("rhai")
                && let Ok(source) = std::fs::read_to_string(&path)
                && let Ok(rel_path) = path.strip_prefix(package_dir)
            {
                let findings = rhai_checker.check_file(rel_path, &source);
                for finding in findings {
                    collector.add(finding);
                }
            }
        }
    }
    Ok(())
}

fn scan_rhai_files_for_values(
    dir: &std::path::Path,
    hbs_checker: &mut crate::linting::hbs_checker::HbsChecker,
) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_rhai_files_for_values(&path, hbs_checker)?;
            } else if path.extension().and_then(|e| e.to_str()) == Some("rhai")
                && let Ok(source) = std::fs::read_to_string(&path)
            {
                hbs_checker.scan_rhai_for_values(&source);
                hbs_checker.scan_rhai_for_partials(&source);
                hbs_checker.scan_rhai_for_images(&source);
                hbs_checker.scan_rhai_for_resources(&source);
            }
        }
    }
    Ok(())
}

fn scan_hbs_files(
    dir: &std::path::Path,
    package_dir: &std::path::Path,
    hbs_checker: &mut crate::linting::hbs_checker::HbsChecker,
    collector: &mut crate::linting::LintResultCollector,
) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                scan_hbs_files(&path, package_dir, hbs_checker, collector)?;
            } else if path.extension().and_then(|e| e.to_str()) == Some("hbs")
                && let Ok(source) = std::fs::read_to_string(&path)
                && let Ok(rel_path) = path.strip_prefix(package_dir)
            {
                let findings = hbs_checker.check_file(rel_path, &source);
                for finding in findings {
                    collector.add(finding);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::vynilpackage::{VynilPackageMeta, VynilPackageSource, VynilPackageType};

    fn make_valid_package() -> VynilPackageSource {
        VynilPackageSource {
            apiVersion: "vynil.solidite.fr/v1".to_string(),
            kind: "Package".to_string(),
            metadata: VynilPackageMeta {
                name: "test".to_string(),
                category: "apps".to_string(),
                description: "A test package".to_string(),
                app_version: None,
                usage: VynilPackageType::Tenant,
                features: vec![],
                backup_affinity: None,
            },
            requirements: vec![],
            recommandations: None,
            options: None,
            images: None,
            resources: None,
            value_script: None,
            exports: None,
        }
    }

    #[test]
    fn check_manifest_fields_valid_has_no_errors() {
        let package = make_valid_package();
        let mut collector = crate::linting::LintResultCollector::new();
        check_manifest_fields(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
    }

    #[test]
    fn check_manifest_fields_empty_name_is_error() {
        let mut package = make_valid_package();
        package.metadata.name = String::new();
        let mut collector = crate::linting::LintResultCollector::new();
        check_manifest_fields(&package, std::path::Path::new(""), &mut collector);
        assert!(collector.has_errors());
    }

    #[test]
    fn check_manifest_fields_empty_api_version_is_error() {
        let mut package = make_valid_package();
        package.apiVersion = String::new();
        let mut collector = crate::linting::LintResultCollector::new();
        check_manifest_fields(&package, std::path::Path::new(""), &mut collector);
        assert!(collector.has_errors());
    }

    #[test]
    fn check_manifest_fields_empty_kind_is_error() {
        let mut package = make_valid_package();
        package.kind = String::new();
        let mut collector = crate::linting::LintResultCollector::new();
        check_manifest_fields(&package, std::path::Path::new(""), &mut collector);
        assert!(collector.has_errors());
    }

    #[test]
    fn check_options_scalar_reports_key_name() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert("my_opt".to_string(), serde_json::json!(42));
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(collector.has_errors());
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(
            text.contains("my_opt"),
            "error message must mention the option key"
        );
    }

    #[test]
    fn check_options_two_invalid_options_produce_two_findings() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert("bad_a".to_string(), serde_json::json!(42));
        options.insert("bad_b".to_string(), serde_json::json!("not_an_object"));
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("bad_a"));
        assert!(text.contains("bad_b"));
    }

    #[test]
    fn check_options_valid_openapi_schema_passes() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "my_string".to_string(),
            serde_json::json!({"type": "string", "description": "A string option"}),
        );
        options.insert("my_int".to_string(), serde_json::json!({"type": "integer"}));
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
    }

    #[test]
    fn check_options_missing_type_is_error() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert("no_type".to_string(), serde_json::json!({"default": false}));
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(collector.has_errors());
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("no_type"));
        assert!(text.contains("type"));
    }

    #[test]
    fn check_options_one_of_passes_without_type() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "poly".to_string(),
            serde_json::json!({"oneOf": [{"type": "string"}, {"type": "integer"}]}),
        );
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
    }

    #[test]
    fn check_options_missing_description_is_info() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert("no_desc".to_string(), serde_json::json!({"type": "string"}));
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("no_desc"));
        assert!(text.contains("description"));
    }

    #[test]
    fn check_options_with_description_no_info() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "with_desc".to_string(),
            serde_json::json!({"type": "string", "description": "A value"}),
        );
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(!text.contains("with_desc"));
    }

    #[test]
    fn check_options_none_options_passes() {
        let package = make_valid_package();
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
    }

    #[test]
    fn check_prerelease_versions_clean_app_version_no_warn() {
        let mut package = make_valid_package();
        package.metadata.app_version = Some("1.2.3".to_string());
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(!text.contains("prerelease-version"));
    }

    #[test]
    fn check_prerelease_versions_alpha_app_version_warns() {
        let mut package = make_valid_package();
        package.metadata.app_version = Some("1.0.0-alpha.1".to_string());
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("package/prerelease-version"));
        assert!(text.contains("1.0.0-alpha.1"));
    }

    #[test]
    fn check_prerelease_versions_beta_app_version_warns() {
        let mut package = make_valid_package();
        package.metadata.app_version = Some("2.0-beta".to_string());
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("package/prerelease-version"));
    }

    #[test]
    fn check_prerelease_versions_rc_app_version_warns() {
        let mut package = make_valid_package();
        package.metadata.app_version = Some("3.1.0-rc2".to_string());
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("package/prerelease-version"));
    }

    #[test]
    fn check_prerelease_versions_uppercase_beta_warns() {
        let mut package = make_valid_package();
        package.metadata.app_version = Some("1.0-BETA".to_string());
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("package/prerelease-version"));
    }

    #[test]
    fn check_prerelease_versions_none_app_version_no_warn() {
        let package = make_valid_package();
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(!text.contains("prerelease-version"));
    }

    #[test]
    fn check_prerelease_versions_image_tag_alpha_warns() {
        use common::vynilpackage::Image;
        let mut package = make_valid_package();
        let mut images = std::collections::BTreeMap::new();
        images.insert("app".to_string(), Image {
            tag: Some("v1.0-alpha".to_string()),
            registry: "docker.io".to_string(),
            repository: "myapp".to_string(),
        });
        package.images = Some(images);
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(text.contains("package/prerelease-version"));
        assert!(text.contains("app"));
        assert!(text.contains("v1.0-alpha"));
    }

    #[test]
    fn check_prerelease_versions_image_tag_stable_no_warn() {
        use common::vynilpackage::Image;
        let mut package = make_valid_package();
        let mut images = std::collections::BTreeMap::new();
        images.insert("app".to_string(), Image {
            tag: Some("1.25.3".to_string()),
            registry: "docker.io".to_string(),
            repository: "myapp".to_string(),
        });
        package.images = Some(images);
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(!text.contains("prerelease-version"));
    }

    #[test]
    fn check_prerelease_versions_image_tag_none_no_warn() {
        use common::vynilpackage::Image;
        let mut package = make_valid_package();
        let mut images = std::collections::BTreeMap::new();
        images.insert("app".to_string(), Image {
            tag: None,
            registry: "docker.io".to_string(),
            repository: "myapp".to_string(),
        });
        package.images = Some(images);
        let mut collector = crate::linting::LintResultCollector::new();
        check_prerelease_versions(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(!text.contains("prerelease-version"));
    }

    #[test]
    fn check_manifest_fields_invalid_option_schema_is_error() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert("bad".to_string(), serde_json::json!(42));
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_manifest_fields(&package, std::path::Path::new(""), &mut collector);
        assert!(collector.has_errors());
    }

    #[test]
    fn check_options_object_with_nested_properties_warns() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "solver_settings".to_string(),
            serde_json::json!({
                "type": "object",
                "description": "Solver settings",
                "properties": {
                    "ingress_class": { "type": "string", "default": "traefik" }
                }
            }),
        );
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(
            text.contains("solver_settings"),
            "warning must mention the option key"
        );
        assert!(text.contains("properties"), "warning must mention 'properties'");
    }

    #[test]
    fn check_options_object_with_flat_default_passes() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "solver_settings".to_string(),
            serde_json::json!({
                "type": "object",
                "description": "Solver settings",
                "default": { "ingress_class": "traefik" }
            }),
        );
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
        let text = collector.to_text(crate::linting::LintLevel::Info);
        assert!(
            !text.contains("properties"),
            "no warning expected for valid flat default"
        );
    }

    #[test]
    fn check_options_non_object_with_properties_key_no_extra_warn() {
        let mut package = make_valid_package();
        let mut options = std::collections::BTreeMap::new();
        options.insert(
            "my_schema".to_string(),
            serde_json::json!({
                "type": "string",
                "description": "A string, not an object"
            }),
        );
        package.options = Some(options);
        let mut collector = crate::linting::LintResultCollector::new();
        check_options(&package, std::path::Path::new(""), &mut collector);
        assert!(!collector.has_errors());
    }

    #[test]
    fn a_manifest_syntax_error_is_located() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("package.yaml");
        // La tabulation de la ligne 3 casse la syntaxe YAML (libyaml : « found a
        // tab character that violates indentation ») ; serde_yaml la localise en
        // ligne 3, et le finding doit porter cette ligne et une colonne.
        std::fs::write(&manifest, "apiVersion: v1\nkind: Package\n\tmetadata: x\n").unwrap();

        let error = common::vynilpackage::read_package_yaml(&manifest)
            .expect_err("le YAML ci-dessus doit être invalide");

        let finding = invalid_manifest_finding(&manifest, &error);
        assert_eq!(finding.rule, "package/invalid-manifest");
        assert_eq!(
            finding.line,
            Some(3),
            "le finding doit porter la ligne de la casse (ligne 3) : {finding:?}"
        );
        assert!(
            finding.column.is_some(),
            "le finding doit porter une colonne : {finding:?}"
        );
    }

    /// Scenario : an inline directive silences the finding and the verdict.
    #[test]
    fn an_inline_directive_silences_the_finding_and_the_verdict() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.yaml"),
            "apiVersion: v1\nkind: VynilPackage\nmetadata:\n  name: inline-directive\n  category: test\n  description: Test package for inline directives\n  type: system\n  features: []\nrequirements: []\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("handlebars")).unwrap();
        let template = dir.path().join("handlebars").join("x.hbs");

        let args = Parameters {
            package_dir: dir.path().to_path_buf(),
            config_dir: std::path::PathBuf::from("."),
            script_dir: None,
            format: OutputFormat::Text,
            level: LevelFilter::All,
            junit_output_filename: None,
        };

        // Contrôle : sans directive, le helper inconnu est la seule erreur du package
        // et le verdict est bloquant.
        std::fs::write(&template, "{{unknown x}}\n").unwrap();
        assert!(
            run(&args).is_err(),
            "sans directive, le package doit échouer sur hbs/unknown-helper"
        );

        // La directive portant la règle sur la même ligne que l'appel retire le
        // finding : le verdict devient Ok.
        std::fs::write(
            &template,
            "{{unknown x}}{{!-- vynil-lint-disable hbs/unknown-helper --}}\n",
        )
        .unwrap();
        assert!(
            run(&args).is_ok(),
            "la directive en ligne doit retirer le finding hbs/unknown-helper et le verdict doit être Ok"
        );
    }

    /// Scenario : inline scripts are silenced by their own directives.
    #[test]
    fn inline_scripts_are_silenced_by_their_own_directives() {
        let dir = tempfile::tempdir().unwrap();

        // value_script et l'exigence Prefly portent chacun un import non résolu
        // (`rhai/unresolved-import`, niveau Error). Le checker résout ce niveau avec un
        // ensemble de désactivations vide : seul le closure `apply_inline_disables` de
        // `run` peut taire ce finding, et pour les identités virtuelles
        // `package.yaml#value_script` / `package.yaml#prefly(gate)` il ne connaît que le
        // texte du script inline lui-même (le chemin virtuel n'existe pas sur disque).
        let write_manifest = |disable_value: bool, disable_prefly: bool| {
            let value_line = if disable_value {
                "import \"missing_module\"; // vynil-lint-disable rhai/unresolved-import"
            } else {
                "import \"missing_module\";"
            };
            let prefly_line = if disable_prefly {
                "import \"missing_prefly\"; // vynil-lint-disable rhai/unresolved-import"
            } else {
                "import \"missing_prefly\";"
            };
            std::fs::write(
                dir.path().join("package.yaml"),
                format!(
                    "apiVersion: v1\nkind: VynilPackage\nmetadata:\n  name: inline-script-directives\n  category: test\n  description: Test package for inline script directives\n  type: system\n  features: []\nvalue_script: |\n  {value_line}\nrequirements:\n  - prefly:\n      name: gate\n      script: |\n        {prefly_line}\n"
                ),
            )
            .unwrap();
        };

        let args = Parameters {
            package_dir: dir.path().to_path_buf(),
            config_dir: std::path::PathBuf::from("."),
            script_dir: None,
            format: OutputFormat::Text,
            level: LevelFilter::All,
            junit_output_filename: None,
        };

        // Contrôle : sans directive, les deux imports non résolus sont les seules
        // erreurs du package et le verdict est bloquant.
        write_manifest(false, false);
        assert!(
            run(&args).is_err(),
            "sans directive, le package doit échouer sur rhai/unresolved-import"
        );

        // Seule la branche value_script du closure est éprouvée ici : la directive ne
        // porte que sur value_script, l'erreur du script Prefly tient toujours.
        write_manifest(true, false);
        assert!(
            run(&args).is_err(),
            "la directive ne portant que sur value_script ne doit pas taire l'erreur du script Prefly"
        );

        // Et inversement : la directive ne porte que sur le script Prefly, l'erreur de
        // value_script tient toujours.
        write_manifest(false, true);
        assert!(
            run(&args).is_err(),
            "la directive ne portant que sur le script Prefly ne doit pas taire l'erreur de value_script"
        );

        // Chaque script porte sa propre directive : le verdict devient Ok.
        write_manifest(true, true);
        assert!(
            run(&args).is_ok(),
            "les directives en ligne dans les scripts inline doivent retirer les deux findings et le verdict doit être Ok"
        );
    }
}
