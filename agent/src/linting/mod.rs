pub mod config;
pub mod hbs_checker;
pub mod rhai_checker;

use junit_report::{ReportBuilder, TestCase, TestSuiteBuilder};
use serde::{Deserialize, Serialize};
use std::{fmt::Write as _, path::PathBuf, str::FromStr};

use config::named_disables;
pub use config::{LintConfig, parse_inline_disables};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Copy, Serialize, Deserialize)]
pub enum LintLevel {
    #[serde(alias = "info")]
    Info,
    #[serde(alias = "warn")]
    Warn,
    #[serde(alias = "error")]
    Error,
}

impl std::fmt::Display for LintLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Error => write!(f, "ERROR"),
            Self::Warn => write!(f, "WARN"),
            Self::Info => write!(f, "INFO"),
        }
    }
}

impl FromStr for LintLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            _ => Err(format!("Unknown lint level: {s}")),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LintFinding {
    pub rule: String,
    pub level: LintLevel,
    pub file: PathBuf,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub message: String,
}

pub struct LintResultCollector {
    findings: Vec<LintFinding>,
}

impl LintResultCollector {
    pub const fn new() -> Self {
        Self { findings: Vec::new() }
    }

    pub fn add(&mut self, finding: LintFinding) {
        self.findings.push(finding);
    }

    pub fn extend(&mut self, findings: Vec<LintFinding>) {
        self.findings.extend(findings);
    }

    /// Retire du collecteur les findings qu'une directive `vynil-lint-disable` désigne,
    /// quelle que soit la règle et que le checker producteur ait ou non consulté la carte
    /// des directives. `source_of` reçoit le fichier tel que stocké (avant `prefix_files`)
    /// et rend le texte dans lequel chercher ; `None` garde le finding. Un finding à ligne
    /// est retiré si la ligne porte sa règle ; un finding sans ligne (il vise le fichier
    /// entier) est retiré si `named_disables` du texte contient sa règle — une directive
    /// n'importe où dans le fichier compte, y compris seule sur la dernière ligne ou comme
    /// unique contenu. Les niveaux ne sont pas modifiés et l'ordre des findings restants
    /// est conservé.
    pub fn apply_inline_disables(&mut self, source_of: impl Fn(&std::path::Path) -> Option<String>) {
        type Directives = (
            std::collections::HashMap<usize, std::collections::HashSet<String>>,
            std::collections::HashSet<String>,
        );
        let mut parsed: std::collections::HashMap<PathBuf, Option<Directives>> =
            std::collections::HashMap::new();
        self.findings.retain(|finding| {
            let directives = parsed.entry(finding.file.clone()).or_insert_with(|| {
                source_of(&finding.file)
                    .map(|source| (parse_inline_disables(&source), named_disables(&source)))
            });
            match (directives, finding.line) {
                (Some((map, _)), Some(line)) => {
                    !map.get(&line).is_some_and(|rules| rules.contains(&finding.rule))
                }
                (Some((_, named)), None) => !named.contains(&finding.rule),
                (None, _) => true,
            }
        });
    }

    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.level == LintLevel::Error)
    }

    pub fn prefix_files(&mut self, base: &std::path::Path) {
        for finding in &mut self.findings {
            if finding.file.is_relative() {
                finding.file = base.join(&finding.file);
            }
        }
    }

    pub fn to_text(&self, level_filter: LintLevel) -> String {
        let mut out = String::new();
        let filtered: Vec<_> = self.findings.iter().filter(|f| f.level >= level_filter).collect();

        for finding in filtered {
            let file_str = finding.file.display().to_string();
            let location = match (finding.line, finding.column) {
                (Some(l), Some(c)) => format!("{file_str}:{l}:{c}"),
                (Some(l), None) => format!("{file_str}:{l}"),
                (None, _) => file_str,
            };

            let _ = writeln!(out, "[{:<5}] {}  {}", finding.level, finding.rule, location);
            let _ = writeln!(out, "        {}", finding.message);
            out.push('\n');
        }

        let error_count = self
            .findings
            .iter()
            .filter(|f| f.level == LintLevel::Error)
            .count();
        let warn_count = self
            .findings
            .iter()
            .filter(|f| f.level == LintLevel::Warn)
            .count();
        let _ = writeln!(
            out,
            "Résultat : {} erreur{}, {} warning",
            error_count,
            if error_count == 1 { "" } else { "s" },
            warn_count
        );

        out
    }

    pub fn to_json(&self, level_filter: LintLevel) -> String {
        let filtered: Vec<_> = self.findings.iter().filter(|f| f.level >= level_filter).collect();
        let error_count = self
            .findings
            .iter()
            .filter(|f| f.level == LintLevel::Error)
            .count();
        let warn_count = self
            .findings
            .iter()
            .filter(|f| f.level == LintLevel::Warn)
            .count();
        let output = serde_json::json!({
            "findings": filtered,
            "summary": { "errors": error_count, "warnings": warn_count }
        });
        serde_json::to_string_pretty(&output).unwrap_or_default()
    }

    /// # Panics
    ///
    /// Panics if the `JUnit` XML report cannot be written or is not valid UTF-8 (cannot happen
    /// for in-memory finding data).
    pub fn to_junit(&self) -> String {
        let mut report_builder = ReportBuilder::new();
        let mut suites: std::collections::BTreeMap<String, Vec<&LintFinding>> =
            std::collections::BTreeMap::new();

        for finding in &self.findings {
            let category = finding.rule.split('/').next().unwrap_or("unknown").to_string();
            suites.entry(category).or_default().push(finding);
        }

        for (category, findings) in suites {
            let mut suite = TestSuiteBuilder::new(&category);
            for finding in findings {
                let tc = TestCase::failure(
                    &finding.rule,
                    junit_report::Duration::seconds(0),
                    "lint",
                    &finding.message,
                );
                suite.add_testcase(tc);
            }
            report_builder.add_testsuite(suite.build());
        }

        let report = report_builder.build();
        let mut buf: Vec<u8> = Vec::new();
        if let Err(e) = report.write_xml(&mut buf) {
            panic!("failed to write JUnit XML: {e}");
        }
        match String::from_utf8(buf) {
            Ok(text) => text,
            Err(e) => panic!("JUnit XML is not valid UTF-8: {e}"),
        }
    }
}

/// Scan raw YAML text to find the line number (1-indexed) of each direct key under a given section.
pub fn find_section_key_line_numbers(
    yaml_path: &std::path::Path,
    section: &str,
) -> std::collections::BTreeMap<String, usize> {
    let mut map = std::collections::BTreeMap::new();
    let Ok(content) = std::fs::read_to_string(yaml_path) else {
        return map;
    };

    let section_header = format!("{section}:");
    let mut in_section = false;
    let mut section_indent = 0_usize;
    let mut key_indent: Option<usize> = None;

    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len().saturating_sub(trimmed.len());

        if in_section {
            let sec_indent = section_indent;
            if indent <= sec_indent {
                break;
            }
            if key_indent.is_none() {
                key_indent = Some(indent);
            }
            if Some(indent) == key_indent
                && let Some(key) = trimmed.split(':').next()
            {
                let key = key.trim().to_string();
                if !key.is_empty() {
                    map.insert(key, i.saturating_add(1));
                }
            }
        } else if trimmed == section_header || trimmed.starts_with(&format!("{section_header} ")) {
            in_section = true;
            section_indent = indent;
        }
    }
    map
}

/// Scan raw YAML text to find the line number (1-indexed) of each key under `options:`.
pub fn find_option_line_numbers(yaml_path: &std::path::Path) -> std::collections::BTreeMap<String, usize> {
    find_section_key_line_numbers(yaml_path, "options")
}

impl Default for LintResultCollector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collector_has_no_errors_when_empty() {
        let collector = LintResultCollector::new();
        assert!(!collector.has_errors());
    }

    #[test]
    fn collector_detects_error_level() {
        let mut collector = LintResultCollector::new();
        collector.add(LintFinding {
            rule: "test/rule".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("test.txt"),
            line: Some(1),
            column: None,
            message: "Test error".to_string(),
        });
        assert!(collector.has_errors());
    }

    #[test]
    fn to_text_filters_by_level() {
        let mut collector = LintResultCollector::new();
        collector.add(LintFinding {
            rule: "test/error".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("test.txt"),
            line: Some(1),
            column: None,
            message: "Error message".to_string(),
        });
        collector.add(LintFinding {
            rule: "test/warn".to_string(),
            level: LintLevel::Warn,
            file: PathBuf::from("test.txt"),
            line: Some(2),
            column: None,
            message: "Warn message".to_string(),
        });

        let text = collector.to_text(LintLevel::Error);
        assert!(text.contains("test/error"));
        assert!(!text.contains("test/warn"));
    }

    /// Scenario : la colonne complète la localisation.
    #[test]
    fn la_colonne_complete_la_localisation() {
        let mut with_column = LintResultCollector::new();
        with_column.add(LintFinding {
            rule: "hbs/unknown-helper".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("a.hbs"),
            line: Some(2),
            column: Some(3),
            message: "Helper `nohelper` not found".to_string(),
        });

        let text = with_column.to_text(LintLevel::Info);
        assert!(
            text.contains("a.hbs:2:3"),
            "text report must show file:line:column, got:\n{text}"
        );

        let json = with_column.to_json(LintLevel::Info);
        assert!(
            json.contains("\"column\": 3"),
            "json report must carry \"column\": 3, got:\n{json}"
        );

        // Sans colonne : `file:line` au texte, `"column": null` au JSON.
        let mut without_column = LintResultCollector::new();
        without_column.add(LintFinding {
            rule: "hbs/unknown-helper".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("a.hbs"),
            line: Some(2),
            column: None,
            message: "Helper `nohelper` not found".to_string(),
        });

        let text = without_column.to_text(LintLevel::Info);
        assert!(
            text.contains("a.hbs:2\n") || text.contains("a.hbs:2 "),
            "text report must show file:line only, got:\n{text}"
        );
        assert!(
            !text.contains("a.hbs:2:"),
            "text report must not append a column when it is unknown, got:\n{text}"
        );

        let json = without_column.to_json(LintLevel::Info);
        assert!(
            json.contains("\"column\": null"),
            "json report must carry \"column\": null, got:\n{json}"
        );
    }

    #[test]
    fn to_junit_groups_by_category() {
        let mut collector = LintResultCollector::new();
        collector.add(LintFinding {
            rule: "hbs/foo".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("test.hbs"),
            line: Some(1),
            column: None,
            message: "HBS error".to_string(),
        });
        collector.add(LintFinding {
            rule: "rhai/bar".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("test.rhai"),
            line: Some(1),
            column: None,
            message: "Rhai error".to_string(),
        });

        let junit = collector.to_junit();
        assert!(junit.contains("hbs"));
        assert!(junit.contains("rhai"));
        assert!(junit.contains("hbs/foo"));
        assert!(junit.contains("rhai/bar"));
    }

    /// Scenario : une directive en ligne retire un finding quelle que soit sa règle.
    #[test]
    fn une_directive_en_ligne_retire_un_findings_quelle_que_soit_sa_regle() {
        let source = "{{base64_encode val}}\n{{unknown x}}{{!-- vynil-lint-disable hbs/unknown-helper --}}\n";

        let mut collector = LintResultCollector::new();
        collector.add(LintFinding {
            rule: "hbs/unknown-helper".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("a.hbs"),
            line: Some(2),
            column: Some(1),
            message: "Helper `unknown` not found".to_string(),
        });
        collector.apply_inline_disables(|_| Some(source.to_string()));
        assert!(
            !collector.has_errors(),
            "la directive portant la règle sur la ligne du finding doit le retirer"
        );

        // Directive d'une autre règle : le finding tient.
        let mut other_rule = LintResultCollector::new();
        other_rule.add(LintFinding {
            rule: "hbs/unknown-helper".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("a.hbs"),
            line: Some(2),
            column: Some(1),
            message: "Helper `unknown` not found".to_string(),
        });
        other_rule.apply_inline_disables(|_| {
            Some(
                "{{base64_encode val}}\n{{unknown x}}{{!-- vynil-lint-disable hbs/other-rule --}}\n"
                    .to_string(),
            )
        });
        assert!(
            other_rule.has_errors(),
            "une directive d'une autre règle ne doit rien retirer"
        );

        // Directive sur une autre ligne : le finding tient.
        let mut other_line = LintResultCollector::new();
        other_line.add(LintFinding {
            rule: "hbs/unknown-helper".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("a.hbs"),
            line: Some(2),
            column: Some(1),
            message: "Helper `unknown` not found".to_string(),
        });
        other_line.apply_inline_disables(|_| {
            Some(
                "{{base64_encode val}}{{!-- vynil-lint-disable hbs/unknown-helper --}}\nsecond\n".to_string(),
            )
        });
        assert!(
            other_line.has_errors(),
            "une directive portée par une autre ligne ne doit rien retirer"
        );

        // source_of rendant None : le finding tient.
        let mut unreadable = LintResultCollector::new();
        unreadable.add(LintFinding {
            rule: "hbs/unknown-helper".to_string(),
            level: LintLevel::Error,
            file: PathBuf::from("a.hbs"),
            line: Some(2),
            column: Some(1),
            message: "Helper `unknown` not found".to_string(),
        });
        unreadable.apply_inline_disables(|_| None);
        assert!(
            unreadable.has_errors(),
            "une source illisible ne doit rien retirer"
        );
    }

    /// Scenario : un finding sans ligne est retiré par une directive n'importe où dans son fichier.
    #[test]
    fn un_finding_sans_ligne_est_retire_par_une_directive_n_importe_ou_dans_son_fichier() {
        let source = "{{!-- vynil-lint-disable hbs/unused-partial --}}\n{{> mypartial}}\n";

        let mut collector = LintResultCollector::new();
        collector.add(LintFinding {
            rule: "hbs/unused-partial".to_string(),
            level: LintLevel::Warn,
            file: PathBuf::from("handlebars/partials/x.hbs"),
            line: None,
            column: None,
            message: "Partial `x` defined but never used".to_string(),
        });
        collector.apply_inline_disables(|_| Some(source.to_string()));

        let text = collector.to_text(LintLevel::Info);
        assert!(
            !text.contains("hbs/unused-partial"),
            "le finding sans ligne doit disparaître dès qu'une directive le nomme dans son fichier, texte :\n{text}"
        );
        assert!(
            text.contains("0 warning"),
            "le décompte du rapport doit retomber à zéro finding, texte :\n{text}"
        );
    }

    /// Scenario : une directive en dernière ligne retire un finding sans ligne.
    #[test]
    fn une_directive_en_derniere_ligne_retire_un_finding_sans_ligne() {
        // Source avec la directive en dernière ligne.
        let source = "hello\n{{!-- vynil-lint-disable hbs/unused-partial --}}\n";
        let mut collector = LintResultCollector::new();
        collector.add(LintFinding {
            rule: "hbs/unused-partial".to_string(),
            level: LintLevel::Warn,
            file: PathBuf::from("handlebars/partials/x.hbs"),
            line: None,
            column: None,
            message: "Partial `x` defined but never used".to_string(),
        });
        collector.apply_inline_disables(|_| Some(source.to_string()));
        assert!(
            !collector.to_text(LintLevel::Info).contains("hbs/unused-partial"),
            "la directive en dernière ligne doit retirer le finding sans ligne"
        );

        // Source réduite à la directive seule.
        let mut only_directive = LintResultCollector::new();
        only_directive.add(LintFinding {
            rule: "hbs/unused-partial".to_string(),
            level: LintLevel::Warn,
            file: PathBuf::from("handlebars/partials/x.hbs"),
            line: None,
            column: None,
            message: "Partial `x` defined but never used".to_string(),
        });
        only_directive.apply_inline_disables(|_| {
            Some("{{!-- vynil-lint-disable hbs/unused-partial --}}\n".to_string())
        });
        assert!(
            !only_directive
                .to_text(LintLevel::Info)
                .contains("hbs/unused-partial"),
            "la directive réduite à elle-même doit retirer le finding sans ligne"
        );

        // But : un finding à ligne 1 de la même règle sur la première source reste.
        let mut with_line = LintResultCollector::new();
        with_line.add(LintFinding {
            rule: "hbs/unused-partial".to_string(),
            level: LintLevel::Warn,
            file: PathBuf::from("handlebars/partials/x.hbs"),
            line: Some(1),
            column: None,
            message: "Partial `x` defined but never used".to_string(),
        });
        with_line.apply_inline_disables(|_| Some(source.to_string()));
        assert!(
            with_line.to_text(LintLevel::Info).contains("hbs/unused-partial"),
            "un finding à ligne 1 ne doit pas être retiré par une directive sur la ligne 2"
        );
    }

    /// Scenario : les niveaux en minuscules sont acceptés.
    #[test]
    fn les_niveaux_en_minuscules_sont_acceptes() {
        for (scalar, expected) in [
            ("error", LintLevel::Error),
            ("warn", LintLevel::Warn),
            ("info", LintLevel::Info),
            ("Error", LintLevel::Error),
        ] {
            let level: LintLevel =
                serde_yaml::from_str(scalar).unwrap_or_else(|e| panic!("{scalar} doit désérialiser : {e}"));
            assert_eq!(level, expected, "`{scalar}` doit désérialiser vers {expected:?}");
        }
        // La sérialisation reste capitalisée.
        assert_eq!(serde_yaml::to_string(&LintLevel::Error).unwrap(), "Error\n");
    }
}
