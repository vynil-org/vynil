use std::fmt::Write;

use serde_json::Value;

use crate::{
    AppState,
    auth::AuthInfo,
    mcp::JsonRpcResponse,
    vynil::{
        diag::{ChildState, DiagClient, DiagError, conditions_from_state},
        types::{ConditionsStatus, InstanceCondition, InstanceConditionType, Published},
    },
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

    // Read the instance through the diagnostic API
    let diag = state.vynil.diag();
    let InstanceView {
        kind_label,
        conditions,
        tag,
        services,
        package,
        category,
        jukebox,
        options,
    } = match fetch_instance(&diag, &kind, &name, &namespace).await {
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
        append_diagnostics(
            &mut output,
            &diag,
            &state.vynil.vynil_namespace,
            &kind,
            &name,
            &namespace,
        )
        .await;
    }

    JsonRpcResponse::tool_ok(id, output)
}

/// Log the failure of a diagnostic read and turn it into an optional text: a section whose read fails
/// is omitted from the report.
fn section_text(what: &str, result: Result<String, DiagError>) -> Option<String> {
    match result {
        Ok(text) if !text.trim().is_empty() => Some(text),
        Ok(_) => None,
        Err(e) => {
            tracing::error!(err = %e, "failed to fetch {what}");
            None
        }
    }
}

/// Closing line of the diagnostics: the diagnostic server exposes no Kubernetes events, so what
/// only shows there (a pod that never started) is invisible to this tool.
const EVENTS_NOT_READ_NOTICE: &str = "Note: Kubernetes events are not read by this tool. \
Scheduling failures (FailedScheduling), image pull errors (ImagePullBackOff) and volume claim \
errors only appear there: check them with `kubectl describe` when a workload never started.";

/// Append the install job logs, the operator lines, the workload logs and the children that are not
/// healthy (used when a condition is False). The diagnostic server already scrubbed every secret.
async fn append_diagnostics(
    output: &mut String,
    diag: &DiagClient,
    vynil_namespace: &str,
    kind: &str,
    name: &str,
    namespace: &str,
) {
    if let Some(logs) = section_text("agent log", diag.agent_log(kind, namespace, name).await) {
        output.push('\n');
        let _ = writeln!(
            output,
            "Install job logs ({kind}--{namespace}--{name} in {vynil_namespace})"
        );
        let _ = writeln!(output, "{}", super::format_job_logs(&super::log_lines(&logs)));
    }

    if let Some(logs) = section_text("operator log", diag.operator_log(kind, namespace, name).await) {
        output.push('\n');
        let _ = writeln!(output, "Controller logs (lines mentioning {namespace}/{name})");
        let _ = writeln!(output, "{}", super::format_job_logs(&super::log_lines(&logs)));
    }

    if let Some(logs) = section_text("child logs", diag.child_logs(kind, namespace, name).await) {
        output.push('\n');
        let _ = writeln!(output, "Workload logs (children of {namespace}/{name})");
        let _ = writeln!(output, "{}", super::format_job_logs(&super::log_lines(&logs)));
    }

    match diag.children(kind, namespace, name).await {
        Ok(children) => {
            let problems = children_problems(&children);
            if !problems.is_empty() {
                output.push('\n');
                let _ = writeln!(output, "Children not healthy (live state of {namespace}/{name})");
                for line in &problems {
                    let _ = writeln!(output, "  {line}");
                }
            }
        }
        Err(e) => tracing::error!(err = %e, "failed to fetch children"),
    }

    output.push('\n');
    let _ = writeln!(output, "{EVENTS_NOT_READ_NOTICE}");
}

/// One line per child that is missing or not fully available, from its live object.
fn children_problems(children: &[ChildState]) -> Vec<String> {
    children
        .iter()
        .filter_map(|c| {
            let label = format!("{}/{}", c.child.kind, c.child.name);
            let Some(state) = c.state.as_ref() else {
                return Some(format!("{label} — not found or unreadable"));
            };
            let count = |path: &str| state.pointer(path).and_then(Value::as_u64);
            let (desired, ready) = match c.child.kind.as_str() {
                "Deployment" | "StatefulSet" | "ReplicaSet" => (
                    count("/spec/replicas").or_else(|| count("/status/replicas")),
                    count("/status/readyReplicas"),
                ),
                "DaemonSet" => (
                    count("/status/desiredNumberScheduled"),
                    count("/status/numberReady"),
                ),
                "Job" => {
                    return count("/status/failed")
                        .filter(|f| *f > 0)
                        .map(|f| format!("{label} — {f} failed pod(s)"));
                }
                _ => (None, None),
            };
            let ready = ready.unwrap_or(0);
            desired
                .filter(|d| ready < *d)
                .map(|d| format!("{label} — ready {ready}/{d}"))
        })
        .collect()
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

/// The label of the CRD of an instance `kind`.
fn kind_label(kind: &str) -> &'static str {
    match kind {
        "tenant" => "TenantInstance",
        "system" => "SystemInstance",
        _ => "ServiceInstance",
    }
}

/// Flatten the scrubbed stored object of an instance into an [`InstanceView`]. Published services are
/// only read for `tenant` and `service`.
fn instance_view(kind: &str, state: &Value) -> InstanceView {
    let text = |path: &str, default: &str| {
        state
            .pointer(path)
            .and_then(Value::as_str)
            .map_or_else(|| default.to_string(), str::to_string)
    };
    let services = if kind == "system" {
        None
    } else {
        state
            .pointer("/status/services")
            .and_then(|s| serde_json::from_value::<Vec<Published>>(s.clone()).ok())
    };
    InstanceView {
        kind_label: kind_label(kind),
        conditions: conditions_from_state(state),
        tag: text("/status/tag", "?"),
        services,
        package: text("/spec/package", "?"),
        category: text("/spec/category", "?"),
        jukebox: text("/spec/jukebox", "?"),
        options: state.pointer("/spec/options").and_then(Value::as_object).cloned(),
    }
}

/// Read the instance of the given kind from the diagnostic API and flatten it into an [`InstanceView`].
/// `Err` carries the user-facing error message.
async fn fetch_instance(
    diag: &DiagClient,
    kind: &str,
    name: &str,
    namespace: &str,
) -> Result<InstanceView, String> {
    match diag.state(kind, namespace, name).await {
        Ok(state) => Ok(instance_view(kind, &state)),
        Err(DiagError::NotFound(_) | DiagError::InvalidName(_)) => {
            Err(not_found_message(kind_label(kind), name, namespace))
        }
        Err(e) => Err(super::diag_failure_message("reading the instance status", &e)),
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
    #[test]
    fn diagnostics_notice_says_events_are_not_read() {
        assert!(EVENTS_NOT_READ_NOTICE.contains("events are not read"));
        assert!(EVENTS_NOT_READ_NOTICE.contains("FailedScheduling"));
        assert!(EVENTS_NOT_READ_NOTICE.contains("ImagePullBackOff"));
    }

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

    fn state_doc() -> Value {
        serde_json::json!({
            "apiVersion": "vynil.solidite.fr/v1",
            "kind": "ServiceInstance",
            "spec": {"jukebox": "jb", "category": "apps", "package": "pg", "options": {"size": "10Gi"}},
            "status": {
                "tag": "1.4",
                "conditions": [
                    {"lastTransitionTime": null, "message": "", "type": "Ready", "status": "True", "generation": 1}
                ],
                "services": [{"key": "web", "tenant": null, "service": {"fqdn": "pg.example.com", "port": 443}, "definition": null}]
            }
        })
    }

    #[test]
    fn instance_view_reads_spec_status_and_options_from_state() {
        let view = instance_view("service", &state_doc());
        assert_eq!(view.kind_label, "ServiceInstance");
        assert_eq!((view.category.as_str(), view.package.as_str()), ("apps", "pg"));
        assert_eq!((view.jukebox.as_str(), view.tag.as_str()), ("jb", "1.4"));
        assert_eq!(view.conditions.len(), 1);
        assert_eq!(view.options.expect("options")["size"], "10Gi");
        assert_eq!(view.services.expect("services").len(), 1);
    }

    #[test]
    fn instance_view_ignores_services_of_a_system_instance() {
        assert!(instance_view("system", &state_doc()).services.is_none());
    }

    #[test]
    fn instance_view_without_status_has_no_condition_and_unknown_tag() {
        let view = instance_view("tenant", &serde_json::json!({"spec": {"package": "p"}}));
        assert_eq!(view.kind_label, "TenantInstance");
        assert_eq!(view.conditions.len(), 0);
        assert_eq!(view.tag, "?");
        assert_eq!(view.package, "p");
        assert_eq!(view.jukebox, "?");
    }

    fn child(kind: &str, state: Option<Value>) -> ChildState {
        ChildState {
            child: crate::vynil::diag::ChildRef {
                kind: kind.into(),
                name: "web".into(),
                namespace: None,
            },
            state,
        }
    }

    #[test]
    fn children_problems_report_missing_and_unready_children_only() {
        let children = [
            child("Deployment", None),
            child(
                "Deployment",
                Some(serde_json::json!({"spec": {"replicas": 3}, "status": {"readyReplicas": 1}})),
            ),
            child(
                "StatefulSet",
                Some(serde_json::json!({"spec": {"replicas": 2}, "status": {"readyReplicas": 2}})),
            ),
            child(
                "DaemonSet",
                Some(serde_json::json!({"status": {"desiredNumberScheduled": 4, "numberReady": 3}})),
            ),
            child("Job", Some(serde_json::json!({"status": {"failed": 2}}))),
            child("Service", Some(serde_json::json!({}))),
        ];
        assert_eq!(children_problems(&children), vec![
            "Deployment/web — not found or unreadable".to_string(),
            "Deployment/web — ready 1/3".to_string(),
            "DaemonSet/web — ready 3/4".to_string(),
            "Job/web — 2 failed pod(s)".to_string(),
        ]);
    }

    #[test]
    fn diagnostic_section_failures_are_omitted() {
        assert_eq!(section_text("x", Ok("line".into())), Some("line".into()));
        assert_eq!(section_text("x", Ok("  \n".into())), None);
        assert_eq!(section_text("x", Err(DiagError::Other("boom".into()))), None);
    }

    #[test]
    fn not_found_points_to_list_instances() {
        let msg = not_found_message("TenantInstance", "n", "ns");
        assert!(msg.starts_with("VMP-202"), "{msg}");
        assert!(msg.contains("list_instances"), "{msg}");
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
