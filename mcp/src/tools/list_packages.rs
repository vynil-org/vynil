use std::fmt::Write;

use serde_json::Value;

use crate::{
    AppState,
    auth::AuthInfo,
    mcp::JsonRpcResponse,
    vynil::types::{JukeBoxMaturity, VynilPackageType},
};

pub async fn call(id: Option<Value>, params: Value, state: &AppState, _auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "list_packages", "tool called");

    let filter_jukebox = params.get("jukebox").and_then(|v| v.as_str()).map(str::to_string);
    let filter_search = params.get("search").and_then(|v| v.as_str()).map(str::to_string);
    let filter_category = params
        .get("category")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Validate category filter
    if let Some(ref cat) = filter_category
        && !["tenant", "system", "service"].contains(&cat.as_str())
    {
        return JsonRpcResponse::err(
            id,
            -32602,
            "VMP-201: Invalid category. Must be one of: 'tenant', 'system', 'service'.",
        );
    }

    let jukeboxes = match state.vynil.list_jukeboxes().await {
        Ok(j) => j,
        Err(e) => {
            tracing::error!(err = %e, "failed to list jukeboxes");
            return JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Failed to query the cluster for available packages: {e}\n\
                     Check that the MCP server has access to the Kubernetes API and try again."
                ),
            );
        }
    };

    if jukeboxes.is_empty() {
        return JsonRpcResponse::tool_ok(
            id,
            "No packages found.\n\
             No JukeBox resources are configured on this cluster. \
             Create a JukeBox to make packages available.",
        );
    }

    // Collect all packages with jukebox info
    let mut raw_entries: Vec<RawPackageEntry> = Vec::new();
    let mut jukebox_count = 0u32;

    for jukebox in &jukeboxes {
        let jb_name = jukebox.metadata.name.as_deref().unwrap_or("").to_string();
        if let Some(ref filter) = filter_jukebox
            && jb_name != filter.as_str()
        {
            continue;
        }
        jukebox_count = jukebox_count.saturating_add(1);

        let Some(ref status) = jukebox.status else {
            continue;
        };

        let maturity = jukebox.spec.maturity.unwrap_or_default();

        for pkg in &status.packages {
            // Category filter
            if let Some(ref cat) = filter_category {
                let pkg_type = match cat.as_str() {
                    "tenant" => VynilPackageType::Tenant,
                    "system" => VynilPackageType::System,
                    "service" => VynilPackageType::Service,
                    _ => unreachable!(),
                };
                if pkg.metadata.usage != pkg_type {
                    continue;
                }
            }

            raw_entries.push(RawPackageEntry {
                pkg: pkg.clone(),
                jukebox: jb_name.clone(),
                maturity,
            });
        }
    }

    if raw_entries.is_empty() {
        return JsonRpcResponse::tool_ok(id, "No packages found matching the specified filters.");
    }

    let (filtered_entries, is_fallback) = apply_search(raw_entries, filter_search.as_deref());

    // Deduplication: group by (category, name, tag, description), keep highest maturity
    let deduped = dedup_entries(filtered_entries);

    if deduped.is_empty() {
        return JsonRpcResponse::tool_ok(id, "No packages found matching the specified filters.");
    }

    // Build output
    let total = deduped.len();
    let output = build_packages_output(deduped, total, jukebox_count, is_fallback);

    JsonRpcResponse::tool_ok(id, output)
}

/// Search filter: AND mode first, then OR fallback. Returns the entries and whether the
/// OR fallback was used.
fn apply_search(
    raw_entries: Vec<RawPackageEntry>,
    filter_search: Option<&str>,
) -> (Vec<RawPackageEntry>, bool) {
    let search_words = filter_search.map(|s| s.split_whitespace().map(str::to_lowercase).collect::<Vec<_>>());

    if let Some(words) = &search_words {
        // AND mode: every word must match at least one field
        let and_results: Vec<_> = raw_entries
            .iter()
            .filter(|entry| words.iter().all(|word| package_matches_word(entry, word)))
            .cloned()
            .collect();

        if and_results.is_empty() && !words.is_empty() {
            // OR fallback: at least one word matches
            let or_results: Vec<_> = raw_entries
                .iter()
                .filter(|entry| words.iter().any(|word| package_matches_word(entry, word)))
                .cloned()
                .collect();
            (or_results, true)
        } else {
            (and_results, false)
        }
    } else {
        (raw_entries, false)
    }
}

/// Build the packages-list output string.
fn build_packages_output(
    deduped: Vec<DedupedEntry>,
    total: usize,
    jukebox_count: u32,
    is_fallback: bool,
) -> String {
    // Group by type
    let mut packages_by_type: std::collections::BTreeMap<String, Vec<PackageEntry>> =
        std::collections::BTreeMap::new();

    for entry in deduped {
        let type_label = match entry.pkg.metadata.usage {
            VynilPackageType::Tenant => "Tenant",
            VynilPackageType::System => "System",
            VynilPackageType::Service => "Service",
        };

        let pkg_entry = PackageEntry {
            full_name: format!("{}/{}", entry.pkg.metadata.category, entry.pkg.metadata.name),
            jukebox: entry.jukeboxes,
            version: entry.pkg.tag,
            features: entry
                .pkg
                .metadata
                .features
                .iter()
                .map(|f| format!("{f:?}"))
                .collect::<Vec<_>>()
                .join(" "),
            description: entry.pkg.metadata.description,
        };
        packages_by_type
            .entry(type_label.to_string())
            .or_default()
            .push(pkg_entry);
    }

    let mut output = String::new();

    if is_fallback {
        output.push_str("No exact match. Showing packages matching at least one keyword:\n\n");
    }

    let _ = writeln!(
        output,
        "Available packages ({total} total from {jukebox_count} jukebox(es)):"
    );

    // Ordered output: Tenant, System, Service
    let ordered_types = ["Tenant", "System", "Service"];
    for type_label in &ordered_types {
        if let Some(entries) = packages_by_type.get(*type_label) {
            let _ = write!(output, "\n[{type_label}]\n");
            for entry in entries {
                let desc = entry.description.replace('\n', " ");
                let _ = write!(
                    output,
                    "  {}  jukebox: {}\n    Version: {}\n    Features: {}\n    {}\n",
                    entry.full_name, entry.jukebox, entry.version, entry.features, desc,
                );
            }
        }
    }

    output
}

/// Check if a search word matches any searchable field of a package.
/// The word must already be lowercase ([`apply_search`] lowercases it).
fn package_matches_word(entry: &RawPackageEntry, word: &str) -> bool {
    let name_lower = entry.pkg.metadata.name.to_lowercase();
    let cat_lower = entry.pkg.metadata.category.to_lowercase();
    let desc_lower = entry.pkg.metadata.description.to_lowercase();

    name_lower.contains(word) || cat_lower.contains(word) || desc_lower.contains(word)
}

/// Dedup entries by (type, category, name, tag, description), keeping highest maturity jukebox.
/// When same maturity, merge jukebox names. The result is sorted by (type, category, name, tag).
fn dedup_entries(entries: Vec<RawPackageEntry>) -> Vec<DedupedEntry> {
    use std::collections::BTreeMap;

    let mut groups: BTreeMap<String, Vec<RawPackageEntry>> = BTreeMap::new();
    for entry in entries {
        let key = format!(
            "{}|{}/{}/{}|{}",
            type_rank(&entry.pkg.metadata.usage),
            entry.pkg.metadata.category,
            entry.pkg.metadata.name,
            entry.pkg.tag,
            entry.pkg.metadata.description
        );
        groups.entry(key).or_default().push(entry);
    }

    groups
        .into_values()
        .map(|group| {
            // Find highest maturity
            let max_maturity = group.iter().map(|e| maturity_rank(e.maturity)).max().unwrap_or(0);

            // Collect all jukeboxes with max maturity
            let jukeboxes: Vec<_> = group
                .iter()
                .filter(|e| maturity_rank(e.maturity) == max_maturity)
                .map(|e| e.jukebox.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();

            // Take the first entry's package (they're identical for our key fields)
            let mut iter = group.into_iter();
            let pkg = iter.next().map_or_else(
                || unreachable!("empty group during dedup — unexpected"),
                |e| e.pkg,
            );

            DedupedEntry {
                pkg,
                jukeboxes: jukeboxes.join(", "),
            }
        })
        .collect()
}

const fn type_rank(usage: &VynilPackageType) -> u8 {
    match usage {
        VynilPackageType::Tenant => 0,
        VynilPackageType::System => 1,
        VynilPackageType::Service => 2,
    }
}

const fn maturity_rank(maturity: JukeBoxMaturity) -> u8 {
    match maturity {
        JukeBoxMaturity::Stable => 3,
        JukeBoxMaturity::Beta => 2,
        JukeBoxMaturity::Alpha => 1,
    }
}

#[derive(Clone)]
struct RawPackageEntry {
    pkg: crate::vynil::types::VynilPackage,
    jukebox: String,
    maturity: JukeBoxMaturity,
}

struct DedupedEntry {
    pkg: crate::vynil::types::VynilPackage,
    jukeboxes: String,
}

struct PackageEntry {
    full_name: String,
    jukebox: String,
    version: String,
    features: String,
    description: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(
        name: &str,
        category: &str,
        description: &str,
        tag: &str,
        jukebox: &str,
        maturity: JukeBoxMaturity,
    ) -> RawPackageEntry {
        use crate::vynil::types::{VynilPackage, VynilPackageMeta};
        RawPackageEntry {
            pkg: VynilPackage {
                registry: "test".into(),
                image: "test".into(),
                tag: tag.into(),
                metadata: VynilPackageMeta {
                    name: name.into(),
                    category: category.into(),
                    description: description.into(),
                    app_version: None,
                    usage: VynilPackageType::Tenant,
                    features: vec![],
                    backup_affinity: None,
                },
                requirements: vec![],
                recommandations: None,
                options: None,
                value_script: None,
            },
            jukebox: jukebox.into(),
            maturity,
        }
    }

    #[test]
    fn search_matches_name() {
        let entry = make_entry(
            "stirling-pdf",
            "apps",
            "PDF tools",
            "1.0",
            "main",
            JukeBoxMaturity::Stable,
        );
        assert!(package_matches_word(&entry, "pdf"));
        assert!(package_matches_word(&entry, "stirling"));
    }

    #[test]
    fn search_matches_description() {
        let entry = make_entry(
            "linkding",
            "apps",
            "A minimal bookmark manager",
            "0.1",
            "main",
            JukeBoxMaturity::Stable,
        );
        assert!(package_matches_word(&entry, "bookmark"));
        assert!(package_matches_word(&entry, "minimal"));
    }

    #[test]
    fn search_case_insensitive() {
        let entry = make_entry(
            "stirling-pdf",
            "apps",
            "PDF tools",
            "1.0",
            "main",
            JukeBoxMaturity::Stable,
        );
        let (matched, _) = apply_search(vec![entry.clone()], Some("PDF"));
        assert_eq!(matched.len(), 1);
        let (matched, _) = apply_search(vec![entry], Some("STIRLING"));
        assert_eq!(matched.len(), 1);
    }

    #[test]
    fn search_no_match() {
        let entry = make_entry(
            "vaultwarden",
            "apps",
            "Password manager",
            "1.0",
            "main",
            JukeBoxMaturity::Stable,
        );
        assert!(!package_matches_word(&entry, "nextcloud"));
        assert!(!package_matches_word(&entry, "photos"));
    }

    #[test]
    fn dedup_keeps_stable_over_alpha() {
        let entries = vec![
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0.26",
                "main-alpha",
                JukeBoxMaturity::Alpha,
            ),
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0.26",
                "main",
                JukeBoxMaturity::Stable,
            ),
        ];
        let result = dedup_entries(entries);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].jukeboxes, "main");
    }

    #[test]
    fn dedup_merges_same_maturity() {
        let entries = vec![
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0.26",
                "main",
                JukeBoxMaturity::Stable,
            ),
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0.26",
                "custom-jb",
                JukeBoxMaturity::Stable,
            ),
        ];
        let result = dedup_entries(entries);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].jukeboxes, "custom-jb, main");
    }

    #[test]
    fn dedup_no_change_when_unique() {
        let entries = vec![make_entry(
            "unique-pkg",
            "apps",
            "Unique package",
            "1.0",
            "main",
            JukeBoxMaturity::Stable,
        )];
        let result = dedup_entries(entries);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].jukeboxes, "main");
    }

    #[test]
    fn dedup_different_versions_not_merged() {
        let entries = vec![
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0.26",
                "main",
                JukeBoxMaturity::Stable,
            ),
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0.27",
                "main",
                JukeBoxMaturity::Stable,
            ),
        ];
        let result = dedup_entries(entries);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn maturity_rank_ordering() {
        assert!(maturity_rank(JukeBoxMaturity::Stable) > maturity_rank(JukeBoxMaturity::Beta));
        assert!(maturity_rank(JukeBoxMaturity::Beta) > maturity_rank(JukeBoxMaturity::Alpha));
    }

    #[test]
    fn search_and_mode() {
        let entries = [
            make_entry(
                "stirling-pdf",
                "apps",
                "PDF tools",
                "1.0",
                "main",
                JukeBoxMaturity::Stable,
            ),
            make_entry(
                "maildev",
                "mail",
                "Mail development server",
                "0.1",
                "main",
                JukeBoxMaturity::Stable,
            ),
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0",
                "main",
                JukeBoxMaturity::Stable,
            ),
        ];

        // "pdf tools" should match only stirling-pdf (has both words)
        let (matched, fallback) = apply_search(entries.to_vec(), Some("pdf tools"));
        assert!(!fallback);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].pkg.metadata.name, "stirling-pdf");
    }

    #[test]
    fn search_or_fallback() {
        let entries = [
            make_entry(
                "stirling-pdf",
                "apps",
                "PDF tools",
                "1.0",
                "main",
                JukeBoxMaturity::Stable,
            ),
            make_entry(
                "maildev",
                "mail",
                "Mail development server",
                "0.1",
                "main",
                JukeBoxMaturity::Stable,
            ),
            make_entry(
                "vaultwarden",
                "apps",
                "Password manager",
                "1.0",
                "main",
                JukeBoxMaturity::Stable,
            ),
        ];

        // "mail pdf" - no single package has both words → OR fallback
        let (matched, fallback) = apply_search(entries.to_vec(), Some("mail pdf"));
        assert!(fallback);
        assert_eq!(matched.len(), 2); // stirling-pdf and maildev
    }

    #[test]
    fn dedup_output_is_sorted_and_deterministic() {
        let mk = |n: &str| make_entry(n, "apps", "d", "1.0", "main", JukeBoxMaturity::Stable);
        let result = dedup_entries(vec![mk("zeta"), mk("alpha"), mk("mid")]);
        let names: Vec<_> = result.iter().map(|e| e.pkg.metadata.name.as_str()).collect();
        assert_eq!(names, ["alpha", "mid", "zeta"]);
    }

    #[test]
    fn dedup_keeps_distinct_types_apart() {
        let mut system = make_entry("pkg", "apps", "d", "1.0", "main", JukeBoxMaturity::Stable);
        system.pkg.metadata.usage = VynilPackageType::System;
        let tenant = make_entry("pkg", "apps", "d", "1.0", "main", JukeBoxMaturity::Stable);
        let result = dedup_entries(vec![system, tenant]);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn search_lowercases_words() {
        let entries = vec![make_entry(
            "stirling-pdf",
            "apps",
            "PDF tools",
            "1.0",
            "main",
            JukeBoxMaturity::Stable,
        )];
        let (matched, fallback) = apply_search(entries, Some("PDF STIRLING"));
        assert_eq!(matched.len(), 1);
        assert!(!fallback);
    }
}
