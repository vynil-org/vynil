use std::fmt::Write;

use serde_json::Value;

use crate::{
    AppState,
    auth::AuthInfo,
    mcp::JsonRpcResponse,
    vynil::{
        diag::{DiagError, PackageEntry},
        types::{StorageCapability, VynilPackageRecommandation, VynilPackageRequirement, VynilPackageType},
    },
};

pub async fn call(id: Option<Value>, params: Value, state: &AppState, _auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "get_package_info", "tool called");

    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'name' parameter is required"),
    };
    let filter_category = params
        .get("category")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let filter_jukebox = params.get("jukebox").and_then(|v| v.as_str()).map(str::to_string);

    let jukeboxes = match state.vynil.list_jukeboxes().await {
        Ok(j) => j,
        Err(e) => {
            tracing::error!(err = %e, "failed to list jukeboxes");
            return JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Failed to query the cluster for package information: {e}\n\
                     Check that the MCP server has access to the Kubernetes API and try again."
                ),
            );
        }
    };

    // Search for matching packages across all jukeboxes
    let mut matches: Vec<(String, crate::vynil::types::VynilPackage)> = Vec::new();
    for jukebox in &jukeboxes {
        let jb_name = jukebox.metadata.name.as_deref().unwrap_or("").to_string();
        if let Some(ref filter) = filter_jukebox
            && jb_name != filter.as_str()
        {
            continue;
        }
        let Some(ref status) = jukebox.status else {
            continue;
        };
        for pkg in &status.packages {
            if !name_matches(&name, &pkg.metadata.category, &pkg.metadata.name) {
                continue;
            }
            if let Some(ref fc) = filter_category
                && pkg.metadata.category != fc.as_str()
            {
                continue;
            }
            matches.push((jb_name.clone(), pkg.clone()));
        }
    }

    if matches.is_empty() {
        return JsonRpcResponse::tool_err(
            id,
            format!(
                "VMP-202: No package found matching '{name}'.\n\
                 Use list_packages to see available packages, or check the package name and try again.\n\
                 You can also search by 'category/name' format for more precise matching."
            ),
        );
    }

    // Multiple matches — return a summary list
    if matches.len() > 1 {
        let mut output = format!("Multiple packages match '{name}'. Specify 'jukebox' to narrow:\n\n");
        for (jb, pkg) in &matches {
            let _ = writeln!(
                output,
                "  {}/{}  version: {}  jukebox: {}",
                pkg.metadata.category, pkg.metadata.name, pkg.tag, jb
            );
        }
        return JsonRpcResponse::tool_ok(id, output);
    }

    let (jukebox_name, pkg) = match matches.first() {
        Some((n, p)) => (n.as_str(), p),
        None => {
            return JsonRpcResponse::tool_err(
                id,
                "VMP-201: Internal error — no package matched despite non-empty results",
            );
        }
    };

    // Build detailed output
    let type_label = match pkg.metadata.usage {
        VynilPackageType::Tenant => "TenantInstance",
        VynilPackageType::System => "SystemInstance",
        VynilPackageType::Service => "ServiceInstance",
    };

    let output = build_package_info_output(jukebox_name, pkg, type_label, state).await;

    JsonRpcResponse::tool_ok(id, output)
}

/// A requested name matches a package by its bare name or its full `category/name`
/// (never by category alone).
fn name_matches(requested: &str, category: &str, pkg_name: &str) -> bool {
    pkg_name == requested
        || requested
            .split_once('/')
            .is_some_and(|(c, n)| c == category && n == pkg_name)
}

/// Build the detailed package-info text output.
async fn build_package_info_output(
    jukebox_name: &str,
    pkg: &crate::vynil::types::VynilPackage,
    type_label: &str,
    state: &AppState,
) -> String {
    let mut output = String::new();
    let _ = writeln!(
        output,
        "Package: {}/{} ({})",
        pkg.metadata.category, pkg.metadata.name, type_label
    );
    let _ = writeln!(output, "Jukebox: {jukebox_name}");

    let app_ver = pkg
        .metadata
        .app_version
        .as_deref()
        .map(|v| format!(" (app: {v})"))
        .unwrap_or_default();
    let _ = writeln!(output, "Version: {}{}", pkg.tag, app_ver);
    let _ = writeln!(output, "Description: {}", pkg.metadata.description);

    let features_str = pkg
        .metadata
        .features
        .iter()
        .map(|f| format!("{f:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    if !features_str.is_empty() {
        let _ = writeln!(output, "Features: {features_str}");
    }

    // Requirements (the installed instances are read once, through the diagnostic API)
    if !pkg.requirements.is_empty() {
        let installed = state.vynil.diag().packages().await;
        output.push('\n');
        output.push_str("Requirements:\n");
        for req in &pkg.requirements {
            let line = format_requirement(req, &installed);
            let _ = writeln!(output, "  {line}");
        }
    }

    // Recommendations
    if let Some(ref recs) = pkg.recommandations
        && !recs.is_empty()
    {
        output.push('\n');
        output.push_str("Recommendations:\n");
        for rec in recs {
            let line = format_recommendation(rec);
            let _ = writeln!(output, "  {line}");
        }
    }

    // Options
    if let Some(ref options) = pkg.options
        && !options.is_empty()
    {
        output.push('\n');
        output.push_str("Options:\n");
        for (key, val) in options {
            let (otype, default) = describe_option(val);
            let _ = writeln!(output, "  {key} ({otype}): {default}");
        }
    }

    output
}

/// Format a single requirement with satisfaction check against the installed instances.
fn format_requirement(
    req: &VynilPackageRequirement,
    installed: &Result<Vec<PackageEntry>, DiagError>,
) -> String {
    match req {
        VynilPackageRequirement::SystemPackage { category, name } => {
            check_system_instance(category, name, installed)
        }
        VynilPackageRequirement::TenantPackage { category, name } => {
            format!("TenantPackage: {category}/{name} — check your tenant namespace")
        }
        VynilPackageRequirement::SystemService(name) | VynilPackageRequirement::TenantService(name) => {
            check_service_instance(name, installed)
        }
        VynilPackageRequirement::CustomResourceDefinition(name) => {
            format!("CustomResourceDefinition: {name} (skipped)")
        }
        VynilPackageRequirement::ClusterVersion { major, minor } => {
            format!("ClusterVersion: >= {major}.{minor}")
        }
        VynilPackageRequirement::VynilVersion(ver) => {
            format!("VynilVersion: >= {ver}")
        }
        VynilPackageRequirement::Cpu(v) => {
            format!("Cpu: {v} cores")
        }
        VynilPackageRequirement::Memory(v) => {
            format!("Memory: {v} MiB")
        }
        VynilPackageRequirement::Disk(v) => {
            format!("Disk: {v} GiB")
        }
        VynilPackageRequirement::MinimumPreviousVersion(ver) => {
            format!("MinimumPreviousVersion: {ver}")
        }
        VynilPackageRequirement::Prefly { script, name } => {
            format!("Prefly: {name} (script: {script})")
        }
        VynilPackageRequirement::StorageCapability(cap) => {
            let cap_str = match cap {
                StorageCapability::RWX => "RWX",
                StorageCapability::ROX => "ROX",
            };
            format!("StorageCapability: {cap_str}")
        }
    }
}

/// Find an installed instance of `package` among the diagnostic inventory entries of `entry_kind`
/// (`SystemInstance` / `ServiceInstance`). The inventory carries no category, so the match is on the
/// package name only.
fn find_installed<'a>(
    installed: &'a [PackageEntry],
    entry_kind: &str,
    package: &str,
) -> Option<&'a PackageEntry> {
    installed
        .iter()
        .find(|p| p.kind == entry_kind && p.package == package)
}

fn check_system_instance(
    category: &str,
    name: &str,
    installed: &Result<Vec<PackageEntry>, DiagError>,
) -> String {
    match installed {
        Ok(entries) => find_installed(entries, "SystemInstance", name).map_or_else(
            || format!("\u{2717} SystemPackage: {category}/{name} — NOT INSTALLED (install this first)"),
            |inst| {
                format!(
                    "\u{2713} SystemPackage: {category}/{name} — installed ({}/{})",
                    inst.namespace, inst.name
                )
            },
        ),
        Err(e) => {
            tracing::error!(err = %e, "failed to list system instances for requirement check");
            format!("SystemPackage: {category}/{name} — unable to check ({e})")
        }
    }
}

fn check_service_instance(name: &str, installed: &Result<Vec<PackageEntry>, DiagError>) -> String {
    match installed {
        Ok(entries) => find_installed(entries, "ServiceInstance", name).map_or_else(
            || format!("\u{2717} Service: {name} — NOT INSTALLED"),
            |inst| {
                format!(
                    "\u{2713} Service: {name} — installed ({}/{})",
                    inst.namespace, inst.name
                )
            },
        ),
        Err(e) => {
            tracing::error!(err = %e, "failed to list service instances for requirement check");
            format!("Service: {name} — unable to check ({e})")
        }
    }
}

fn format_recommendation(rec: &VynilPackageRecommandation) -> String {
    match rec {
        VynilPackageRecommandation::CustomResourceDefinition(name) => {
            format!("CustomResourceDefinition: {name}")
        }
        VynilPackageRecommandation::SystemPackage { category, name } => {
            format!("SystemPackage: {category}/{name}")
        }
        VynilPackageRecommandation::TenantPackage { category, name } => {
            format!("TenantPackage: {category}/{name}")
        }
        VynilPackageRecommandation::SystemService(name) => {
            format!("SystemService: {name}")
        }
        VynilPackageRecommandation::TenantService(name) => {
            format!("TenantService: {name}")
        }
    }
}

/// Describe an option's type and default from its JSON schema value.
fn describe_option(val: &Value) -> (String, String) {
    if let Some(obj) = val.as_object() {
        let otype = obj
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("string")
            .to_string();
        let default = obj.get("default").and_then(|v| v.as_str()).map_or_else(
            || {
                if obj.contains_key("default") {
                    obj.get("default")
                        .map(std::string::ToString::to_string)
                        .unwrap_or_default()
                } else {
                    "(no default)".into()
                }
            },
            str::to_string,
        );
        let description = obj
            .get("description")
            .and_then(|v| v.as_str())
            .map(|d| format!("{default} — {d}"))
            .unwrap_or(default);
        return (otype, description);
    }
    // Simple value (the default itself)
    ("string".into(), format!("default \"{val}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_matches_bare_name_and_full_name() {
        assert!(name_matches("vaultwarden", "apps", "vaultwarden"));
        assert!(name_matches("apps/vaultwarden", "apps", "vaultwarden"));
    }

    fn entry(kind: &str, package: &str) -> PackageEntry {
        PackageEntry {
            kind: kind.into(),
            namespace: "ns".into(),
            name: "inst".into(),
            package: package.into(),
            tag: None,
            ready: true,
        }
    }

    #[test]
    fn requirements_are_checked_against_the_diagnostic_inventory() {
        let installed = Ok(vec![
            entry("SystemInstance", "longhorn"),
            entry("ServiceInstance", "pg"),
        ]);
        assert_eq!(
            check_system_instance("storage", "longhorn", &installed),
            "\u{2713} SystemPackage: storage/longhorn — installed (ns/inst)"
        );
        assert!(check_system_instance("storage", "pg", &installed).contains("NOT INSTALLED"));
        assert_eq!(
            check_service_instance("pg", &installed),
            "\u{2713} Service: pg — installed (ns/inst)"
        );
        assert!(check_service_instance("longhorn", &installed).contains("NOT INSTALLED"));
    }

    #[test]
    fn requirement_check_failure_is_reported_not_fatal() {
        let installed = Err(DiagError::Disabled("DIAG-007".into()));
        let line = check_service_instance("pg", &installed);
        assert!(line.starts_with("Service: pg — unable to check"), "{line}");
    }

    #[test]
    fn category_name_does_not_match_its_packages() {
        assert!(!name_matches("apps", "apps", "vaultwarden"));
        assert!(!name_matches("other/vaultwarden", "apps", "vaultwarden"));
    }
}
