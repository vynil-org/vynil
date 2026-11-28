use std::fmt::Write;

use serde_json::Value;

use crate::{AppState, auth::AuthInfo, mcp::JsonRpcResponse, vynil::types::summarize_conditions};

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

    // Fetch instances based on filter kind
    let tenant_result = match filter_kind.as_deref() {
        Some("tenant") | None => Some(state.vynil.list_tenant_instances(filter_ns.as_deref()).await),
        Some(_) => None,
    };
    let system_result = match filter_kind.as_deref() {
        Some("system") | None => Some(state.vynil.list_system_instances(filter_ns.as_deref()).await),
        Some(_) => None,
    };
    let service_result = match filter_kind.as_deref() {
        Some("service") | None => Some(state.vynil.list_service_instances(filter_ns.as_deref()).await),
        Some(_) => None,
    };

    // Handle errors
    let tenant_instances = match instances_or_error(tenant_result, "tenant") {
        Ok(v) => v,
        Err(msg) => return JsonRpcResponse::tool_err(id, msg),
    };
    let system_instances = match instances_or_error(system_result, "system") {
        Ok(v) => v,
        Err(msg) => return JsonRpcResponse::tool_err(id, msg),
    };
    let service_instances = match instances_or_error(service_result, "service") {
        Ok(v) => v,
        Err(msg) => return JsonRpcResponse::tool_err(id, msg),
    };

    let output = build_instances_output(
        tenant_instances.as_deref(),
        system_instances.as_deref(),
        service_instances.as_deref(),
        filter_kind.as_deref(),
        errors_only,
    );

    JsonRpcResponse::tool_ok(id, output)
}

/// Turn an optional list result into its instances, or the user-facing error message.
fn instances_or_error<T, E: std::fmt::Display>(
    result: Option<Result<Vec<T>, E>>,
    kind: &str,
) -> Result<Option<Vec<T>>, String> {
    match result {
        Some(Ok(v)) => Ok(Some(v)),
        Some(Err(e)) => {
            tracing::error!(err = %e, "failed to list {kind} instances");
            Err(format!(
                "VMP-101: Failed to query {kind} instances from the cluster: {e}\n\
                 Check that the MCP server has access to the Kubernetes API and try again."
            ))
        }
        None => Ok(None),
    }
}

/// Keep the lines of the instances to display: all of them, or only the not-Ready ones with `errors_only`.
fn display_lines<T>(
    instances: Option<&[T]>,
    errors_only: bool,
    is_ready: impl Fn(&T) -> bool,
    format_line: impl Fn(&T) -> String,
) -> Vec<String> {
    instances
        .unwrap_or_default()
        .iter()
        .filter(|i| !errors_only || !is_ready(i))
        .map(format_line)
        .collect()
}

/// Build the instances-list output string.
///
/// `total` in the header counts the displayed instances (after the `errors_only` filter). When `kind`
/// is filtered and nothing is displayed, a short message is returned instead of the header.
fn build_instances_output(
    tenant_instances: Option<&[crate::vynil::types::TenantInstance]>,
    system_instances: Option<&[crate::vynil::types::SystemInstance]>,
    service_instances: Option<&[crate::vynil::types::ServiceInstance]>,
    kind: Option<&str>,
    errors_only: bool,
) -> String {
    let sections: Vec<(&str, Vec<String>)> = [
        (
            "TENANT INSTANCES",
            display_lines(
                tenant_instances,
                errors_only,
                tenant_is_ready,
                format_instance_line,
            ),
        ),
        (
            "SYSTEM INSTANCES",
            display_lines(
                system_instances,
                errors_only,
                system_is_ready,
                format_system_instance_line,
            ),
        ),
        (
            "SERVICE INSTANCES",
            display_lines(
                service_instances,
                errors_only,
                service_is_ready,
                format_service_instance_line,
            ),
        ),
    ]
    .into_iter()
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

    output
}

/// Format a tenant instance line.
fn format_instance_line(inst: &crate::vynil::types::TenantInstance) -> String {
    let name = inst.metadata.name.as_deref().unwrap_or("?");
    let ns = inst.metadata.namespace.as_deref().unwrap_or("?");
    let package = &inst.spec.package;
    let category = &inst.spec.category;
    let tag = inst.status.as_ref().and_then(|s| s.tag.as_deref()).unwrap_or("?");
    let status = summarize_status(inst.status.as_ref());
    format!("{ns}/{name}  {category}/{package}:{tag}  {status}")
}

/// Format a system instance line.
fn format_system_instance_line(inst: &crate::vynil::types::SystemInstance) -> String {
    let name = inst.metadata.name.as_deref().unwrap_or("?");
    let ns = inst.metadata.namespace.as_deref().unwrap_or("?");
    let package = &inst.spec.package;
    let category = &inst.spec.category;
    let tag = inst.status.as_ref().and_then(|s| s.tag.as_deref()).unwrap_or("?");
    let status = summarize_status_generic(inst.status.as_ref());
    format!("{ns}/{name}  {category}/{package}:{tag}  {status}")
}

/// Format a service instance line.
fn format_service_instance_line(inst: &crate::vynil::types::ServiceInstance) -> String {
    let name = inst.metadata.name.as_deref().unwrap_or("?");
    let ns = inst.metadata.namespace.as_deref().unwrap_or("?");
    let package = &inst.spec.package;
    let category = &inst.spec.category;
    let tag = inst.status.as_ref().and_then(|s| s.tag.as_deref()).unwrap_or("?");
    let status = summarize_status_service(inst.status.as_ref());
    format!("{ns}/{name}  {category}/{package}:{tag}  {status}")
}

/// Summarize instance status from conditions.
fn summarize_status(status: Option<&crate::vynil::types::TenantInstanceStatus>) -> String {
    let Some(s) = status else {
        return "Unknown".into();
    };
    summarize_conditions(&s.conditions)
}

fn summarize_status_generic(status: Option<&crate::vynil::types::SystemInstanceStatus>) -> String {
    let Some(s) = status else {
        return "Unknown".into();
    };
    summarize_conditions(&s.conditions)
}

fn summarize_status_service(status: Option<&crate::vynil::types::ServiceInstanceStatus>) -> String {
    let Some(s) = status else {
        return "Unknown".into();
    };
    summarize_conditions(&s.conditions)
}

/// Check if a tenant instance is Ready.
fn tenant_is_ready(inst: &crate::vynil::types::TenantInstance) -> bool {
    summarize_status(inst.status.as_ref()) == "Ready"
}

/// Check if a system instance is Ready.
fn system_is_ready(inst: &crate::vynil::types::SystemInstance) -> bool {
    summarize_status_generic(inst.status.as_ref()) == "Ready"
}

/// Check if a service instance is Ready.
fn service_is_ready(inst: &crate::vynil::types::ServiceInstance) -> bool {
    summarize_status_service(inst.status.as_ref()) == "Ready"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vynil::types::{
        ConditionsStatus, InstanceCondition, InstanceConditionType, ServiceInstance, ServiceInstanceSpec,
        SystemInstance, SystemInstanceSpec, TenantInstance, TenantInstanceSpec, TenantInstanceStatus,
    };

    fn ready_cond(status: ConditionsStatus) -> InstanceCondition {
        InstanceCondition {
            condition_type: InstanceConditionType::Ready,
            status,
            message: "boom".into(),
            last_transition_time: None,
            generation: 1,
        }
    }

    fn tenant(name: &str, ready: bool) -> TenantInstance {
        let mut inst = TenantInstance::new(name, TenantInstanceSpec {
            jukebox: "jb".into(),
            category: "apps".into(),
            package: "foo".into(),
            init_from: None,
            options: None,
        });
        inst.metadata.namespace = Some("ns1".into());
        let status = if ready {
            ConditionsStatus::True
        } else {
            ConditionsStatus::False
        };
        inst.status = Some(TenantInstanceStatus {
            conditions: vec![ready_cond(status)],
            tag: Some("1.2".into()),
            ..Default::default()
        });
        inst
    }

    fn system(name: &str) -> SystemInstance {
        SystemInstance::new(name, SystemInstanceSpec {
            jukebox: "jb".into(),
            category: "core".into(),
            package: "sys".into(),
            options: None,
        })
    }

    fn service(name: &str) -> ServiceInstance {
        ServiceInstance::new(name, ServiceInstanceSpec {
            jukebox: "jb".into(),
            category: "svc".into(),
            package: "s".into(),
            init_from: None,
            options: None,
        })
    }

    #[test]
    fn errors_only_keeps_only_non_ready_instances() {
        let tenants = [tenant("a", true), tenant("b", true), tenant("c", false)];
        let out = build_instances_output(Some(&tenants), None, None, None, true);
        assert!(out.starts_with("Failing instances (1 total):\n"), "{out}");
        assert!(out.contains("TENANT INSTANCES (1)"), "{out}");
        assert!(out.contains("ns1/c  apps/foo:1.2  NOT READY"), "{out}");
        assert!(!out.contains("ns1/a"), "{out}");
    }

    #[test]
    fn errors_only_with_nothing_failing() {
        let tenants = [tenant("a", true)];
        let out = build_instances_output(Some(&tenants), None, None, None, true);
        assert!(out.starts_with("Failing instances (0 total):\n"), "{out}");
        assert!(
            out.ends_with("No failing instances found — all instances are Ready."),
            "{out}"
        );
    }

    #[test]
    fn filtered_kind_all_ready_with_errors_only_gives_short_message() {
        let tenants = [tenant("a", true)];
        let out = build_instances_output(Some(&tenants), None, None, Some("tenant"), true);
        assert_eq!(out, "No failing tenant instances found.");
    }

    #[test]
    fn filtered_kind_without_instance_gives_short_message() {
        let out = build_instances_output(None, None, Some(&[]), Some("service"), false);
        assert_eq!(out, "No service instances found.");
    }

    #[test]
    fn no_instances_at_all() {
        let out = build_instances_output(Some(&[]), Some(&[]), Some(&[]), None, false);
        assert_eq!(out, "Instances (0 total):\n\nNo instances found.");
    }

    #[test]
    fn all_kinds_listed_in_fixed_order_with_blank_lines() {
        let out = build_instances_output(
            Some(&[tenant("a", true)]),
            Some(&[system("s")]),
            Some(&[service("v")]),
            None,
            false,
        );
        assert!(
            out.starts_with("Instances (3 total):\n\nTENANT INSTANCES (1)\n"),
            "{out}"
        );
        let t = out.find("TENANT INSTANCES").expect("tenant");
        let s = out.find("SYSTEM INSTANCES").expect("system");
        let v = out.find("SERVICE INSTANCES").expect("service");
        assert!(t < s && s < v, "{out}");
        assert!(
            out.contains("ns1/a  apps/foo:1.2  Ready\n\n\nSYSTEM INSTANCES (1)\n"),
            "{out}"
        );
        assert!(out.contains("?/s  core/sys:?  Unknown"), "{out}");
    }
}
