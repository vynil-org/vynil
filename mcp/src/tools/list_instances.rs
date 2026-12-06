use std::fmt::Write;

use serde_json::Value;

use crate::{
    AppState,
    auth::AuthInfo,
    mcp::JsonRpcResponse,
    vynil::diag::{DiagError, PackageEntry},
};

pub async fn call(id: Option<Value>, params: Value, state: &AppState, _auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "list_instances", "tool called");

    let filter_ns = params
        .get("namespace")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let filter_kind = params.get("kind").and_then(|v| v.as_str()).map(str::to_string);
    let errors_only = params
        .get("errors_only")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    // Validate kind if provided
    if let Some(ref k) = filter_kind
        && !["tenant", "system", "service"].contains(&k.as_str())
    {
        return JsonRpcResponse::err(
            id,
            -32602,
            "VMP-201: Invalid kind. Must be one of: 'tenant', 'system', 'service'.",
        );
    }

    // Read the installed instances through the diagnostic API (`packages`)
    let packages = match state.vynil.diag().packages().await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(err = %e, "failed to list instances");
            let msg = match e {
                DiagError::Disabled(_) => format!(
                    "{}\nlist_instances relies on the diagnostic server's `packages` item; it is disabled there \
                     (--enable-packages). Use get_instance_status on a known instance instead.",
                    super::diag_failure_message("listing the instances", &e)
                ),
                _ => super::diag_failure_message("listing the instances", &e),
            };
            return JsonRpcResponse::tool_err(id, msg);
        }
    };

    let output = build_instances_output(
        &packages,
        filter_ns.as_deref(),
        filter_kind.as_deref(),
        errors_only,
    );

    JsonRpcResponse::tool_ok(id, output)
}

/// The lines of the entries of one `PackageEntry::kind`, in server order, after the namespace and
/// `errors_only` filters.
fn display_lines(
    packages: &[PackageEntry],
    entry_kind: &str,
    namespace: Option<&str>,
    errors_only: bool,
) -> Vec<String> {
    packages
        .iter()
        .filter(|p| p.kind == entry_kind)
        .filter(|p| namespace.is_none_or(|ns| p.namespace == ns))
        .filter(|p| !errors_only || !p.ready)
        .map(format_instance_line)
        .collect()
}

/// Note appended when tenant instances are in scope: the diagnostic inventory never lists them.
const TENANT_NOTE: &str = "TenantInstances are not listed: the diagnostic server's inventory covers system and service \
     instances only. Use get_instance_status with kind 'tenant' on a known instance.";

/// Build the instances-list output string.
///
/// `total` in the header counts the displayed instances (after the `errors_only` filter). When `kind`
/// is filtered and nothing is displayed, a short message is returned instead of the header.
fn build_instances_output(
    packages: &[PackageEntry],
    namespace: Option<&str>,
    kind: Option<&str>,
    errors_only: bool,
) -> String {
    if kind == Some("tenant") {
        return TENANT_NOTE.to_string();
    }
    let wanted = |k: &str| kind.is_none_or(|f| f == k);
    let sections: Vec<(&str, Vec<String>)> = [
        ("SYSTEM INSTANCES", "system", "SystemInstance"),
        ("SERVICE INSTANCES", "service", "ServiceInstance"),
    ]
    .into_iter()
    .filter(|(_, short, _)| wanted(short))
    .map(|(title, _, entry_kind)| (title, display_lines(packages, entry_kind, namespace, errors_only)))
    .filter(|(_, lines)| !lines.is_empty())
    .collect();

    let total: usize = sections.iter().map(|(_, lines)| lines.len()).sum();

    if let Some(kind) = kind
        && total == 0
    {
        let prefix = if errors_only { "No failing " } else { "No " };
        return format!("{prefix}{kind} instances found.");
    }

    let mut output = if errors_only {
        format!("Failing instances ({total} total):\n")
    } else {
        format!("Instances ({total} total):\n")
    };

    for (index, (title, lines)) in sections.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        output.push('\n');
        let _ = writeln!(output, "{title} ({})", lines.len());
        for line in lines {
            let _ = writeln!(output, "  {line}");
        }
    }

    if sections.is_empty() {
        if errors_only {
            output.push_str("\nNo failing instances found — all instances are Ready.");
        } else {
            output.push_str("\nNo instances found.");
        }
    }

    if kind.is_none() {
        output.push_str("\n\n");
        output.push_str(TENANT_NOTE);
    }

    output
}

/// Format an instance line: `{ns}/{name}  {package}:{tag}  {Ready|NOT READY}`.
fn format_instance_line(entry: &PackageEntry) -> String {
    let tag = entry.tag.as_deref().unwrap_or("?");
    let status = if entry.ready { "Ready" } else { "NOT READY" };
    format!(
        "{}/{}  {}:{tag}  {status}",
        entry.namespace, entry.name, entry.package
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: &str, ns: &str, name: &str, ready: bool) -> PackageEntry {
        PackageEntry {
            kind: kind.into(),
            namespace: ns.into(),
            name: name.into(),
            package: "foo".into(),
            tag: Some("1.2".into()),
            ready,
        }
    }

    fn system(name: &str, ready: bool) -> PackageEntry {
        entry("SystemInstance", "kydah-core", name, ready)
    }

    fn service(name: &str, ready: bool) -> PackageEntry {
        entry("ServiceInstance", "ns1", name, ready)
    }

    #[test]
    fn errors_only_keeps_only_non_ready_instances() {
        let pkgs = [system("a", true), system("b", true), system("c", false)];
        let out = build_instances_output(&pkgs, None, Some("system"), true);
        assert!(out.starts_with("Failing instances (1 total):\n"), "{out}");
        assert!(out.contains("SYSTEM INSTANCES (1)"), "{out}");
        assert!(out.contains("kydah-core/c  foo:1.2  NOT READY"), "{out}");
        assert!(!out.contains("kydah-core/a"), "{out}");
    }

    #[test]
    fn errors_only_with_nothing_failing() {
        let out = build_instances_output(&[system("a", true)], None, None, true);
        assert!(out.starts_with("Failing instances (0 total):\n"), "{out}");
        assert!(
            out.contains("No failing instances found — all instances are Ready."),
            "{out}"
        );
    }

    #[test]
    fn filtered_kind_all_ready_with_errors_only_gives_short_message() {
        let out = build_instances_output(&[system("a", true)], None, Some("system"), true);
        assert_eq!(out, "No failing system instances found.");
    }

    #[test]
    fn filtered_kind_without_instance_gives_short_message() {
        let out = build_instances_output(&[system("a", true)], None, Some("service"), false);
        assert_eq!(out, "No service instances found.");
    }

    #[test]
    fn no_instances_at_all() {
        let out = build_instances_output(&[], None, None, false);
        assert!(
            out.starts_with("Instances (0 total):\n\nNo instances found."),
            "{out}"
        );
    }

    #[test]
    fn kinds_listed_in_fixed_order_with_blank_lines() {
        let pkgs = [service("v", true), system("s", true)];
        let out = build_instances_output(&pkgs, None, None, false);
        assert!(
            out.starts_with("Instances (2 total):\n\nSYSTEM INSTANCES (1)\n"),
            "{out}"
        );
        let s = out.find("SYSTEM INSTANCES").expect("system");
        let v = out.find("SERVICE INSTANCES").expect("service");
        assert!(s < v, "{out}");
        assert!(
            out.contains("kydah-core/s  foo:1.2  Ready\n\n\nSERVICE INSTANCES (1)\n"),
            "{out}"
        );
        assert!(out.contains("  ns1/v  foo:1.2  Ready\n"), "{out}");
    }

    #[test]
    fn missing_tag_is_a_question_mark() {
        let mut e = system("s", false);
        e.tag = None;
        assert_eq!(format_instance_line(&e), "kydah-core/s  foo:?  NOT READY");
    }

    #[test]
    fn namespace_filter_is_applied_to_the_inventory() {
        let pkgs = [system("a", true), service("b", true)];
        let out = build_instances_output(&pkgs, Some("ns1"), None, false);
        assert!(out.starts_with("Instances (1 total):\n"), "{out}");
        assert!(out.contains("ns1/b"), "{out}");
        assert!(!out.contains("kydah-core/a"), "{out}");
    }

    #[test]
    fn tenant_kind_explains_that_tenants_are_not_listed() {
        let out = build_instances_output(&[system("a", true)], None, Some("tenant"), false);
        assert_eq!(out, TENANT_NOTE);
    }

    #[test]
    fn unfiltered_listing_ends_with_the_tenant_note() {
        let out = build_instances_output(&[system("a", true)], None, None, false);
        assert!(out.ends_with(TENANT_NOTE), "{out}");
        let out = build_instances_output(&[system("a", true)], None, Some("system"), false);
        assert!(!out.contains("TenantInstances"), "{out}");
    }
}
