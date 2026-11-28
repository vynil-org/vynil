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

    // If kind was filtered and no instances, return early message
    if let Some(ref kind) = filter_kind {
        let count = tenant_instances
            .as_ref()
            .map_or(0, std::vec::Vec::len)
            .saturating_add(system_instances.as_ref().map_or(0, std::vec::Vec::len))
            .saturating_add(service_instances.as_ref().map_or(0, std::vec::Vec::len));
        if count == 0 {
            let prefix = if errors_only { "No failing " } else { "No " };
            let msg = match kind.as_str() {
                "tenant" => format!("{prefix}tenant instances found."),
                "system" => format!("{prefix}system instances found."),
                "service" => format!("{prefix}service instances found."),
                _ => unreachable!(),
            };
            return JsonRpcResponse::tool_ok(id, msg);
        }
    }

    let total = tenant_instances
        .as_ref()
        .map_or(0, std::vec::Vec::len)
        .saturating_add(system_instances.as_ref().map_or(0, std::vec::Vec::len))
        .saturating_add(service_instances.as_ref().map_or(0, std::vec::Vec::len));

    let output = build_instances_output(
        tenant_instances.as_deref(),
        system_instances.as_deref(),
        service_instances.as_deref(),
        total,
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

/// Build the instances-list output string.
fn build_instances_output(
    tenant_instances: Option<&[crate::vynil::types::TenantInstance]>,
    system_instances: Option<&[crate::vynil::types::SystemInstance]>,
    service_instances: Option<&[crate::vynil::types::ServiceInstance]>,
    total: usize,
    errors_only: bool,
) -> String {
    let header = if errors_only {
        format!("Failing instances ({total} total):\n")
    } else {
        format!("Instances ({total} total):\n")
    };
    let mut output = header;

    let mut has_sections = false;

    if let Some(instances) = tenant_instances {
        let instances: Vec<_> = if errors_only {
            instances
                .iter()
                .filter(|i| !tenant_is_ready(i))
                .cloned()
                .collect()
        } else {
            instances.to_vec()
        };
        if !instances.is_empty() {
            if has_sections {
                output.push('\n');
            }
            output.push('\n');
            let _ = writeln!(output, "TENANT INSTANCES ({})", instances.len());
            for inst in &instances {
                let line = format_instance_line(inst);
                let _ = writeln!(output, "  {line}");
            }
            has_sections = true;
        }
    }

    if let Some(instances) = system_instances {
        let instances: Vec<_> = if errors_only {
            instances
                .iter()
                .filter(|i| !system_is_ready(i))
                .cloned()
                .collect()
        } else {
            instances.to_vec()
        };
        if !instances.is_empty() {
            if has_sections {
                output.push('\n');
            }
            output.push('\n');
            let _ = writeln!(output, "SYSTEM INSTANCES ({})", instances.len());
            for inst in &instances {
                let line = format_system_instance_line(inst);
                let _ = writeln!(output, "  {line}");
            }
            has_sections = true;
        }
    }

    if let Some(instances) = service_instances {
        let instances: Vec<_> = if errors_only {
            instances
                .iter()
                .filter(|i| !service_is_ready(i))
                .cloned()
                .collect()
        } else {
            instances.to_vec()
        };
        if !instances.is_empty() {
            if has_sections {
                output.push('\n');
            }
            output.push('\n');
            let _ = writeln!(output, "SERVICE INSTANCES ({})", instances.len());
            for inst in &instances {
                let line = format_service_instance_line(inst);
                let _ = writeln!(output, "  {line}");
            }
            has_sections = true;
        }
    }

    if !has_sections {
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
