use std::fmt::Write;

use serde_json::Value;

use crate::{
    AppState,
    auth::AuthInfo,
    mcp::JsonRpcResponse,
    vynil::types::{ConditionsStatus, InstanceCondition, InstanceConditionType, Published},
};

pub async fn call(id: Option<Value>, params: Value, state: &AppState, _auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "get_instance_status", "tool called");

    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'name' parameter required"),
    };
    let namespace = match params.get("namespace").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'namespace' parameter required"),
    };
    let kind = match params.get("kind").and_then(|v| v.as_str()) {
        Some(k) if ["tenant", "system", "service"].contains(&k) => k.to_string(),
        Some(_) => {
            return JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: Invalid kind. Must be one of: 'tenant', 'system', 'service'.",
            );
        }
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: Missing required parameter: 'kind'."),
    };

    // Fetch the instance
    let InstanceView {
        kind_label,
        conditions,
        tag,
        services,
        package,
        category,
        jukebox,
        options,
    } = match fetch_instance(state, &kind, &name, &namespace).await {
        Ok(view) => view,
        Err(msg) => return JsonRpcResponse::tool_err(id, msg),
    };

    // Determine if any condition is False
    let has_false_condition = conditions.iter().any(|c| c.status == ConditionsStatus::False);

    // Build expected condition types for this kind
    let expected_types = get_expected_condition_types(kind.as_str());

    // Build output
    let mut output = String::new();
    let _ = writeln!(output, "Instance: {namespace}/{name} ({kind_label})");
    let _ = writeln!(
        output,
        "Package: {category}/{package}@{tag} from jukebox \"{jukebox}\""
    );

    // Status summary
    let status_text = summarize_status(&conditions);
    let _ = writeln!(output, "Status: {status_text}");

    // Conditions section
    output.push('\n');
    output.push_str("Conditions:\n");
    format_conditions(&mut output, &conditions, &expected_types);

    // Options section
    if let Some(ref options) = options
        && !options.is_empty()
    {
        output.push('\n');
        output.push_str("Options:\n");
        for (key, value) in options {
            let _ = writeln!(output, "  {key}: {value}");
        }
    }

    // Published services section
    if let Some(ref services) = services
        && !services.is_empty()
    {
        output.push('\n');
        output.push_str("Published services:\n");
        for svc in services {
            if let Some(ref global) = svc.service {
                let url = format!("https://{}", global.fqdn);
                let _ = writeln!(output, "  {} → {}", svc.key, url);
            } else {
                let _ = writeln!(output, "  {} (no URL)", svc.key);
            }
        }
    }

    if has_false_condition {
        append_diagnostics(&mut output, state, &kind, &name, &namespace).await;
    }

    JsonRpcResponse::tool_ok(id, output)
}

/// Append install job logs, controller logs and warning events (used when a condition is False).
async fn append_diagnostics(output: &mut String, state: &AppState, kind: &str, name: &str, namespace: &str) {
    // Install job logs section (only if there's a False condition)
    {
        let job_logs = match state.vynil.get_install_job_logs(kind, name, namespace).await {
            Ok(logs) => logs,
            Err(e) => {
                tracing::error!(err = %e, "failed to fetch install job logs");
                vec![]
            }
        };
        if !job_logs.is_empty() {
            let job_name = format!("{kind}--{namespace}--{name}");
            output.push('\n');
            let _ = writeln!(
                output,
                "Install job logs ({job_name} in {})",
                state.vynil.vynil_namespace
            );
            for line in &job_logs {
                let _ = writeln!(output, "  {line}");
            }
        }
    }

    // Controller logs section (only if there's a False condition)
    {
        let ctrl_logs = match state.vynil.get_controller_logs(name, namespace).await {
            Ok(logs) => logs,
            Err(e) => {
                tracing::error!(err = %e, "failed to fetch controller logs");
                vec![]
            }
        };
        if !ctrl_logs.is_empty() {
            output.push('\n');
            let _ = writeln!(output, "Controller logs (lines mentioning {namespace}/{name})");
            for line in &ctrl_logs {
                let _ = writeln!(output, "  {line}");
            }
        }
    }

    // Warning events section (only if there's a False condition)
    {
        let warning_events = match state.vynil.get_warning_events(name, namespace).await {
            Ok(events) => events,
            Err(e) => {
                tracing::error!(err = %e, "failed to fetch warning events");
                vec![]
            }
        };
        if !warning_events.is_empty() {
            output.push('\n');
            let _ = writeln!(
                output,
                "Warning events in namespace \"{namespace}\" (objects matching \"{name}\")"
            );
            for line in &warning_events {
                let _ = writeln!(output, "  {line}");
            }
        }
    }
}

/// The kind-independent fields of an instance needed to render its status.
struct InstanceView {
    kind_label: &'static str,
    conditions: Vec<InstanceCondition>,
    tag: String,
    services: Option<Vec<Published>>,
    package: String,
    category: String,
    jukebox: String,
    options: Option<serde_json::Map<String, Value>>,
}

/// User-facing message when the instance does not exist.
fn not_found_message(kind_label: &str, name: &str, namespace: &str) -> String {
    format!(
        "VMP-202: {kind_label} '{name}' not found in namespace '{namespace}'.\n\
         Use list_instances to see available instances, or check the name and namespace."
    )
}

/// User-facing message when the cluster query fails.
fn query_failed_message(kind: &str, e: &impl std::fmt::Display) -> String {
    tracing::error!(err = %e, "failed to get {kind} instance");
    format!(
        "VMP-101: Failed to query the cluster for instance status: {e}\n\
         Check that the MCP server has access to the Kubernetes API and try again."
    )
}

/// Fetch the instance of the given kind and flatten it into an [`InstanceView`].
/// `Err` carries the user-facing error message.
async fn fetch_instance(
    state: &AppState,
    kind: &str,
    name: &str,
    namespace: &str,
) -> Result<InstanceView, String> {
    match kind {
        "tenant" => match state.vynil.get_tenant_instance(name, namespace).await {
            Ok(Some(inst)) => {
                let st = inst.status.as_ref();
                Ok(InstanceView {
                    kind_label: "TenantInstance",
                    conditions: st.map(|s| s.conditions.clone()).unwrap_or_default(),
                    tag: st.and_then(|s| s.tag.clone()).unwrap_or_else(|| "?".into()),
                    services: st.and_then(|s| s.services.clone()),
                    package: inst.spec.package,
                    category: inst.spec.category,
                    jukebox: inst.spec.jukebox,
                    options: inst.spec.options,
                })
            }
            Ok(None) => Err(not_found_message("TenantInstance", name, namespace)),
            Err(e) => Err(query_failed_message("tenant", &e)),
        },
        "system" => match state.vynil.get_system_instance(name, namespace).await {
            Ok(Some(inst)) => {
                let st = inst.status.as_ref();
                Ok(InstanceView {
                    kind_label: "SystemInstance",
                    conditions: st.map(|s| s.conditions.clone()).unwrap_or_default(),
                    tag: st.and_then(|s| s.tag.clone()).unwrap_or_else(|| "?".into()),
                    services: None,
                    package: inst.spec.package,
                    category: inst.spec.category,
                    jukebox: inst.spec.jukebox,
                    options: inst.spec.options,
                })
            }
            Ok(None) => Err(not_found_message("SystemInstance", name, namespace)),
            Err(e) => Err(query_failed_message("system", &e)),
        },
        _ => match state.vynil.get_service_instance(name, namespace).await {
            Ok(Some(inst)) => {
                let st = inst.status.as_ref();
                Ok(InstanceView {
                    kind_label: "ServiceInstance",
                    conditions: st.map(|s| s.conditions.clone()).unwrap_or_default(),
                    tag: st.and_then(|s| s.tag.clone()).unwrap_or_else(|| "?".into()),
                    services: st.and_then(|s| s.services.clone()),
                    package: inst.spec.package,
                    category: inst.spec.category,
                    jukebox: inst.spec.jukebox,
                    options: inst.spec.options,
                })
            }
            Ok(None) => Err(not_found_message("ServiceInstance", name, namespace)),
            Err(e) => Err(query_failed_message("service", &e)),
        },
    }
}

/// Return the expected condition types for a given instance kind.
fn get_expected_condition_types(kind: &str) -> Vec<InstanceConditionType> {
    match kind {
        "tenant" | "service" => vec![
            InstanceConditionType::Ready,
            InstanceConditionType::Installed,
            InstanceConditionType::TofuInstalled,
            InstanceConditionType::BeforeApplied,
            InstanceConditionType::VitalApplied,
            InstanceConditionType::ScalableApplied,
            InstanceConditionType::OtherApplied,
            InstanceConditionType::RhaiApplied,
            InstanceConditionType::PostApplied,
        ],
        "system" => vec![
            InstanceConditionType::Ready,
            InstanceConditionType::Installed,
            InstanceConditionType::AgentStarted,
            InstanceConditionType::CrdApplied,
            InstanceConditionType::TofuInstalled,
            InstanceConditionType::SystemApplied,
            InstanceConditionType::RhaiApplied,
        ],
        _ => Vec::new(),
    }
}

/// Format conditions section: present conditions first, then pending ones.
fn format_conditions(
    output: &mut String,
    conditions: &[InstanceCondition],
    expected_types: &[InstanceConditionType],
) {
    // Format present conditions in API order
    for cond in conditions {
        let icon = if cond.status == ConditionsStatus::True {
            "✓"
        } else {
            "✗"
        };
        let type_label = cond.condition_type.label();
        if cond.status == ConditionsStatus::False {
            let _ = writeln!(output, "  {} {} — \"{}\"", icon, type_label, cond.message);
        } else {
            let _ = writeln!(output, "  {icon} {type_label}");
        }
    }

    // Format pending conditions (expected but not yet present)
    for expected in expected_types {
        let is_present = conditions.iter().any(|c| &c.condition_type == expected);
        if !is_present {
            let type_label = expected.label();
            let _ = writeln!(output, "  · {type_label} (pending)");
        }
    }
}

/// Summarize status from conditions: READY, NOT READY, or Unknown.
fn summarize_status(conditions: &[InstanceCondition]) -> String {
    if conditions.is_empty() {
        return "Unknown".into();
    }

    for c in conditions {
        if c.condition_type == InstanceConditionType::Ready && c.status == ConditionsStatus::True {
            return "READY".into();
        }
    }

    "NOT READY".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cond(t: InstanceConditionType, status: ConditionsStatus) -> InstanceCondition {
        InstanceCondition {
            condition_type: t,
            status,
            message: String::new(),
            last_transition_time: None,
            generation: 1,
        }
    }

    #[test]
    fn system_kind_expects_system_conditions() {
        assert_eq!(get_expected_condition_types("system"), vec![
            InstanceConditionType::Ready,
            InstanceConditionType::Installed,
            InstanceConditionType::AgentStarted,
            InstanceConditionType::CrdApplied,
            InstanceConditionType::TofuInstalled,
            InstanceConditionType::SystemApplied,
            InstanceConditionType::RhaiApplied,
        ]);
    }

    #[test]
    fn tenant_and_service_kinds_expect_the_same_conditions() {
        let tenant = get_expected_condition_types("tenant");
        assert_eq!(tenant.len(), 9);
        assert_eq!(tenant, get_expected_condition_types("service"));
    }

    #[test]
    fn unknown_kind_expects_no_condition() {
        assert_eq!(get_expected_condition_types("bogus").len(), 0);
    }

    #[test]
    fn system_conditions_render_pending_ones() {
        let mut out = String::new();
        let present = [cond(InstanceConditionType::Ready, ConditionsStatus::True)];
        format_conditions(&mut out, &present, &get_expected_condition_types("system"));
        assert!(out.contains("  ✓ Ready\n"), "{out}");
        assert!(out.contains("  · SystemApplied (pending)\n"), "{out}");
    }

    #[test]
    fn summarize_status_cases() {
        assert_eq!(summarize_status(&[]), "Unknown");
        let ready = [cond(InstanceConditionType::Ready, ConditionsStatus::True)];
        assert_eq!(summarize_status(&ready), "READY");
        let ready_false = [cond(InstanceConditionType::Ready, ConditionsStatus::False)];
        assert_eq!(summarize_status(&ready_false), "NOT READY");
        let other_only = [cond(InstanceConditionType::Installed, ConditionsStatus::True)];
        assert_eq!(summarize_status(&other_only), "NOT READY");
    }
}
