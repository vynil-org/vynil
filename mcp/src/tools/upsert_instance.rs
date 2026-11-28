use std::fmt::Write;

use std::time::Duration;

use serde_json::Value;

use crate::{
    AppState,
    auth::{AccessLevel, AuthInfo},
    mcp::JsonRpcResponse,
    vynil::{
        client::VynilClient,
        types::{ConditionsStatus, JobWaitOutcome},
    },
};

/// Parsed and validated parameters for the upsert operation.
struct UpsertParams {
    id: Option<Value>,
    kind: String,
    name: String,
    namespace: String,
    jukebox: String,
    category: String,
    package: String,
    options: Option<Value>,
    /// `options` was supplied but normalized away (not an object, or an empty object).
    options_ignored: bool,
    wait: bool,
    timeout_secs: u64,
}

/// Parameters for the `apply_instance_spec` helper.
struct UpsertSpec<'a> {
    kind: &'a str,
    name: &'a str,
    namespace: &'a str,
    jukebox: &'a str,
    category: &'a str,
    package: &'a str,
    options: Option<Value>,
}

/// Parameters for the `wait_for_reconciliation` helper.
struct ReconcileParams<'a> {
    id: Option<Value>,
    job_name: &'a str,
    baseline_job: Option<&'a crate::vynil::types::JobRun>,
    kind: &'a str,
    name: &'a str,
    namespace: &'a str,
    jukebox: &'a str,
    category: &'a str,
    package: &'a str,
    notice: Option<&'a str>,
    timeout_secs: u64,
}

/// Poll interval while waiting for the install job to complete.
const WAIT_POLL_INTERVAL_SECS: u64 = 5;

const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
const FORCE_REINSTALL_ANNOTATION: &str = "vynil.solidite.fr/force-reinstall";

/// Parse and validate the JSON parameters for the upsert operation.
///
/// Returns an error response if any required parameter is missing or invalid.
fn parse_upsert_params(id: Option<Value>, params: &Value) -> Result<UpsertParams, JsonRpcResponse> {
    let kind = match params.get("kind").and_then(|v| v.as_str()) {
        Some(k) if ["tenant", "system", "service"].contains(&k) => k.to_string(),
        Some(_) => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: Invalid kind. Must be one of: 'tenant', 'system', 'service'.",
            ));
        }
        None => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: Missing required parameter: 'kind'.",
            ));
        }
    };

    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: 'name' parameter required",
            ));
        }
    };

    let namespace = match params.get("namespace").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: 'namespace' parameter required",
            ));
        }
    };

    let jukebox = match params.get("jukebox").and_then(|v| v.as_str()) {
        Some(j) => j.to_string(),
        None => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: 'jukebox' parameter required",
            ));
        }
    };

    let category = match params.get("category").and_then(|v| v.as_str()) {
        Some(c) => c.to_string(),
        None => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: 'category' parameter required",
            ));
        }
    };

    let package = match params.get("package").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => {
            return Err(JsonRpcResponse::err(
                id,
                -32602,
                "VMP-201: 'package' parameter required",
            ));
        }
    };

    let options = params.get("options").and_then(|v| {
        if v.is_object() {
            let obj = v.as_object()?;
            if obj.is_empty() { None } else { Some(v.clone()) }
        } else {
            None
        }
    });

    let options_ignored = options.is_none() && params.get("options").is_some_and(|v| !v.is_null());

    let wait = params
        .get("wait")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let timeout_secs = params
        .get("timeout")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS);

    Ok(UpsertParams {
        id,
        kind,
        name,
        namespace,
        jukebox,
        category,
        package,
        options,
        options_ignored,
        wait,
        timeout_secs,
    })
}

/// Check if a namespace has the tenant label required for `TenantInstance`.
///
/// Returns `Ok(true)` if the label is present, `Ok(false)` if missing, and `Err` on API failure.
async fn ensure_tenant_label(state: &AppState, namespace: &str) -> anyhow::Result<bool> {
    state.vynil.namespace_has_tenant_label(namespace).await
}

/// Map the tenant-label check to a response: `Ok(())` to continue, `Err(response)` otherwise.
///
/// A missing label is a refusal (`-32602`, `VMP-205`); an API failure is a tool error (`VMP-101`).
fn tenant_label_gate(
    id: Option<Value>,
    namespace: &str,
    check: anyhow::Result<bool>,
) -> Result<(), JsonRpcResponse> {
    match check {
        Ok(true) => Ok(()),
        Ok(false) => {
            tracing::warn!("namespace missing tenant label for TenantInstance");
            Err(JsonRpcResponse::err(
                id,
                -32602,
                format!(
                    "VMP-205: Cannot install TenantInstance in namespace \"{namespace}\": namespace does not have the tenant label.\nThe tenant label key is: vynil.solidite.fr/tenant (or TENANT_LABEL env var on the cluster).\nLabel the namespace first, or use a namespace that already has this label.\nUse list_instances to see existing tenant namespaces."
                ),
            ))
        }
        Err(e) => {
            tracing::error!(err = %e, "failed to check namespace tenant label");
            Err(JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Failed to check the tenant label of namespace \"{namespace}\": {e}\n\
                     Check that the MCP server has access to the Kubernetes API and try again."
                ),
            ))
        }
    }
}

/// Explain which supplied parameters were not applied, if any.
///
/// `forced_reinstall`: the instance already existed and no usable `options` were given, so only the
/// reinstall annotation was set. `options_ignored`: `options` was given but is not a non-empty object.
fn ignored_params_notice(forced_reinstall: bool, options_ignored: bool) -> Option<String> {
    let mut parts = Vec::new();
    if forced_reinstall {
        parts.push(
            "the instance already exists and no options were given: only a reinstall was forced, \
             'jukebox', 'category' and 'package' were NOT applied to the existing instance"
                .to_string(),
        );
    }
    if options_ignored {
        parts.push("'options' was ignored because it is not a non-empty object".to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("Note: {}.", parts.join("; ")))
    }
}

/// Decide whether to force-reinstall (via annotation) or apply the full spec.
///
/// Returns `true` if a force-reinstall annotation was applied, `false` if the
/// full spec was applied. Returns `Err` on API failure.
async fn apply_force_reinstall_or_spec(
    state: &AppState,
    kind: &str,
    name: &str,
    namespace: &str,
    spec: &UpsertSpec<'_>,
) -> anyhow::Result<bool> {
    let instance_existed = state.vynil.instance_exists(kind, name, namespace).await?;
    let force_reinstall = instance_existed && spec.options.is_none();

    if force_reinstall {
        tracing::info!(
            instance = %name,
            namespace = %namespace,
            "instance exists without option changes, forcing reinstall via annotation"
        );
        state
            .vynil
            .annotate_instance(kind, name, namespace, FORCE_REINSTALL_ANNOTATION, "true")
            .await?;
        Ok(true)
    } else {
        apply_instance_spec(state, spec).await?;
        Ok(false)
    }
}

/// Verify the package exists in the specified jukebox.
///
/// Returns `Ok(())` if found, `Err` with the response to return to the caller if not.
async fn check_package_response(state: &AppState, parsed: &UpsertParams) -> Result<(), JsonRpcResponse> {
    match check_package_exists(state, &parsed.jukebox, &parsed.category, &parsed.package).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(JsonRpcResponse::err(
            parsed.id.clone(),
            -32602,
            format!(
                "VMP-202: package '{}/{}' not found in jukebox \"{}\". Use list_packages to see available packages.",
                parsed.category, parsed.package, parsed.jukebox
            ),
        )),
        Err(e) => {
            tracing::error!(err = %e, "failed to check package existence");
            Err(JsonRpcResponse::tool_err(
                parsed.id.clone(),
                format!(
                    "VMP-101: Failed to verify package exists: {e}\n\
                          Check that the MCP server has access to the Kubernetes API and try again."
                ),
            ))
        }
    }
}

/// Read the install job reference BEFORE any write, so that a job started (and finished) by this
/// upsert is seen as fresh rather than taken as the baseline.
async fn read_baseline_job(state: &AppState, parsed: &UpsertParams) -> Option<crate::vynil::types::JobRun> {
    let job_name = VynilClient::install_job_name(&parsed.kind, &parsed.namespace, &parsed.name);
    state
        .vynil
        .get_job_run(&state.vynil.vynil_namespace, &job_name)
        .await
        .unwrap_or(None)
}

/// Build `ReconcileParams` and wait for the reconciliation job (the caller checked `wait`).
async fn wait_after_write(
    state: &AppState,
    parsed: &UpsertParams,
    baseline_job: Option<&crate::vynil::types::JobRun>,
    notice: Option<&str>,
) -> JsonRpcResponse {
    let job_name = VynilClient::install_job_name(&parsed.kind, &parsed.namespace, &parsed.name);
    wait_for_reconciliation(state, &ReconcileParams {
        id: parsed.id.clone(),
        job_name: &job_name,
        baseline_job,
        kind: &parsed.kind,
        name: &parsed.name,
        namespace: &parsed.namespace,
        jukebox: &parsed.jukebox,
        category: &parsed.category,
        package: &parsed.package,
        notice,
        timeout_secs: parsed.timeout_secs,
    })
    .await
}

pub async fn call(id: Option<Value>, params: Value, state: &AppState, auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "upsert_instance", "tool called");

    if auth.access != AccessLevel::Admin {
        return JsonRpcResponse::err(id, -32003, "VMP-301: Admin access required for upsert_instance");
    }

    let parsed = match parse_upsert_params(id.clone(), &params) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    // Validate tenant namespace label.
    if parsed.kind == "tenant" {
        let check = ensure_tenant_label(state, &parsed.namespace).await;
        if let Err(resp) = tenant_label_gate(parsed.id.clone(), &parsed.namespace, check) {
            return resp;
        }
    }

    // Verify package exists.
    if let Err(resp) = check_package_response(state, &parsed).await {
        return resp;
    }

    let spec = UpsertSpec {
        kind: &parsed.kind,
        name: &parsed.name,
        namespace: &parsed.namespace,
        jukebox: &parsed.jukebox,
        category: &parsed.category,
        package: &parsed.package,
        options: parsed.options.clone(),
    };

    // Decide how to trigger reconciliation.
    //
    // If the instance already exists and no options are provided, we must force a
    // reinstall via an annotation rather than re-applying the spec: an unchanged spec
    // (a) does not bump `metadata.generation`, so the operator wouldn't reconcile, and
    // (b) a second Server-Side Apply with the same field manager that omits the
    // annotation would strip the force-reinstall annotation we just set. So in that
    // case we ONLY set the annotation and let the operator pick it up.
    // The install job reference must be read before the write (see `read_baseline_job`).
    let baseline_job = if parsed.wait {
        read_baseline_job(state, &parsed).await
    } else {
        None
    };

    let forced_reinstall = match apply_force_reinstall_or_spec(
        state,
        &parsed.kind,
        &parsed.name,
        &parsed.namespace,
        &spec,
    )
    .await
    {
        Ok(applied) => applied,
        Err(e) => {
            tracing::error!(err = %e, "failed to upsert instance");
            return JsonRpcResponse::tool_err(
                parsed.id.clone(),
                format!(
                    "VMP-101: Failed to create or update instance: {e}\n\
                         Check the MCP server's Kubernetes API access and try again. \
                         If the error persists, check the Vynil operator logs."
                ),
            );
        }
    };
    let notice = ignored_params_notice(forced_reinstall, parsed.options_ignored);

    // Wait for reconciliation if requested (single wait).
    if parsed.wait {
        return wait_after_write(state, &parsed, baseline_job.as_ref(), notice.as_deref()).await;
    }

    let mut output = format!(
        "Instance {}/{} ({}) — upsert applied.\n\
         Package: {}/{} from jukebox \"{}\"\n\n\
         The Vynil operator will now reconcile the instance. Use get_instance_status to monitor progress.",
        parsed.namespace, parsed.name, parsed.kind, parsed.category, parsed.package, parsed.jukebox,
    );
    if let Some(n) = notice {
        output.push_str("\n\n");
        output.push_str(&n);
    }

    JsonRpcResponse::tool_ok(parsed.id, output)
}

/// Apply the instance spec via upsert.
async fn apply_instance_spec(state: &AppState, spec: &UpsertSpec<'_>) -> anyhow::Result<()> {
    let UpsertSpec {
        kind,
        name,
        namespace,
        jukebox,
        category,
        package,
        options,
    } = spec;
    let spec_json = options.as_ref().map_or_else(
        || {
            serde_json::json!({
                "jukebox": jukebox,
                "category": category,
                "package": package,
            })
        },
        |opts| {
            serde_json::json!({
                "jukebox": jukebox,
                "category": category,
                "package": package,
                "options": opts,
            })
        },
    );

    state
        .vynil
        .upsert_instance(kind, name, namespace, spec_json)
        .await?;
    Ok(())
}

/// Wait for the reconciliation job and format the result.
async fn wait_for_reconciliation(state: &AppState, params: &ReconcileParams<'_>) -> JsonRpcResponse {
    let baseline_opt = params.baseline_job.cloned();
    match state
        .vynil
        .wait_for_fresh_job(
            &state.vynil.vynil_namespace,
            params.job_name,
            &baseline_opt,
            Duration::from_secs(WAIT_POLL_INTERVAL_SECS),
            Duration::from_secs(params.timeout_secs),
        )
        .await
    {
        Ok(JobWaitOutcome::Completed { elapsed_secs }) => {
            let conditions = state
                .vynil
                .get_instance_conditions(params.kind, params.name, params.namespace)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            JsonRpcResponse::tool_ok(
                params.id.clone(),
                format!(
                    "Instance {}/{} ({}) — install job completed after {}s.\n\
                     Package: {}/{} from jukebox \"{}\"\n\n\
                     {}{}",
                    params.namespace,
                    params.name,
                    params.kind,
                    elapsed_secs,
                    params.category,
                    params.package,
                    params.jukebox,
                    format_conditions_summary(&conditions),
                    params.notice.map_or_else(String::new, |n| format!("\n{n}")),
                ),
            )
        }
        Ok(JobWaitOutcome::Failed {
            elapsed_secs,
            job_uid,
        }) => {
            let logs = match job_uid {
                Some(uid) => state
                    .vynil
                    .get_job_run_logs(params.job_name, &uid)
                    .await
                    .unwrap_or_default(),
                None => state
                    .vynil
                    .get_install_job_logs(params.kind, params.name, params.namespace)
                    .await
                    .unwrap_or_default(),
            };
            JsonRpcResponse::tool_err(
                params.id.clone(),
                format!(
                    "VMP-402: Install job for instance {}/{} ({}) FAILED after {}s (first pod failure).\n\
                     Package: {}/{} from jukebox \"{}\"\n\
                     Install job logs:\n\n\
                     {}",
                    params.namespace,
                    params.name,
                    params.kind,
                    elapsed_secs,
                    params.category,
                    params.package,
                    params.jukebox,
                    super::format_job_logs(&logs)
                ),
            )
        }
        Ok(JobWaitOutcome::TimedOut { elapsed_secs }) => JsonRpcResponse::tool_err(
            params.id.clone(),
            format!(
                "VMP-401: Timed out after {elapsed_secs}s waiting for the install job of instance {}/{} ({}).\n\
                 Package: {}/{} from jukebox \"{}\"\n\
                 The reconcile may still be in progress — use get_instance_status to check its current state.",
                params.namespace, params.name, params.kind, params.category, params.package, params.jukebox,
            ),
        ),
        Err(e) => {
            tracing::error!(err = %e, "error during wait");
            JsonRpcResponse::tool_err(
                params.id.clone(),
                format!(
                    "VMP-101: Error waiting for instance: {e}\n\
                     Use get_instance_status to check its current state."
                ),
            )
        }
    }
}

fn format_conditions_summary(conditions: &[crate::vynil::types::InstanceCondition]) -> String {
    let mut out = String::new();
    for c in conditions {
        let icon = if c.status == ConditionsStatus::True {
            "✓"
        } else {
            "✗"
        };
        let label = c.condition_type.label();
        if c.status == ConditionsStatus::False {
            let _ = writeln!(out, "  {} {} — \"{}\"", icon, label, c.message);
        } else {
            let _ = writeln!(out, "  {icon} {label}");
        }
    }
    out
}

/// Check if a package exists in the specified jukebox(es).
async fn check_package_exists(
    state: &AppState,
    jukebox: &str,
    category: &str,
    package: &str,
) -> anyhow::Result<bool> {
    let jukeboxes = state.vynil.list_jukeboxes().await?;

    for jb in &jukeboxes {
        let jb_name = jb.metadata.name.as_deref().unwrap_or("");
        if jb_name != jukebox {
            continue;
        }
        let Some(ref status) = jb.status else {
            continue;
        };
        for pkg in &status.packages {
            if pkg.metadata.category == category && pkg.metadata.name == package {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(resp: &JsonRpcResponse) -> String {
        resp.result.as_ref().map_or_else(String::new, |r| {
            r["content"][0]["text"].as_str().unwrap_or_default().to_string()
        })
    }

    fn parse_ok(p: &Value) -> UpsertParams {
        parse_upsert_params(None, p).unwrap_or_else(|_| unreachable!("params are valid in this test"))
    }

    fn base_params() -> Value {
        serde_json::json!({
            "kind": "system", "name": "n", "namespace": "ns",
            "jukebox": "j", "category": "c", "package": "p"
        })
    }

    #[test]
    fn options_normalization() {
        let mut p = base_params();
        p["options"] = serde_json::json!({});
        let parsed = parse_ok(&p);
        assert!(parsed.options.is_none());
        assert!(parsed.options_ignored);

        p["options"] = serde_json::json!("x");
        let parsed = parse_ok(&p);
        assert!(parsed.options.is_none());
        assert!(parsed.options_ignored);

        p["options"] = serde_json::json!({"a": 1});
        let parsed = parse_ok(&p);
        assert!(parsed.options.is_some());
        assert!(!parsed.options_ignored);

        let parsed = parse_ok(&base_params());
        assert!(!parsed.options_ignored);
    }

    #[test]
    fn tenant_label_present_continues() {
        assert!(tenant_label_gate(None, "ns", Ok(true)).is_ok());
    }

    #[test]
    fn tenant_label_missing_is_protocol_refusal() {
        let resp = tenant_label_gate(None, "ns", Ok(false))
            .err()
            .unwrap_or_else(|| unreachable!());
        let err = resp.error.unwrap_or_else(|| unreachable!());
        assert_eq!(err.code, -32602);
        assert!(err.message.starts_with("VMP-205"));
    }

    #[test]
    fn tenant_label_api_failure_is_tool_error() {
        let resp = tenant_label_gate(None, "ns", Err(anyhow::anyhow!("boom")))
            .err()
            .unwrap_or_else(|| unreachable!());
        assert!(resp.error.is_none());
        assert_eq!(
            resp.result.as_ref().map(|r| r["isError"].clone()),
            Some(Value::Bool(true))
        );
        assert!(text(&resp).starts_with("VMP-101"));
    }

    #[test]
    fn notice_reports_ignored_parameters() {
        assert!(ignored_params_notice(false, false).is_none());
        let n = ignored_params_notice(true, false).unwrap_or_default();
        assert!(n.contains("NOT applied"));
        let n = ignored_params_notice(false, true).unwrap_or_default();
        assert!(n.contains("'options' was ignored"));
        let n = ignored_params_notice(true, true).unwrap_or_default();
        assert!(n.contains("NOT applied") && n.contains("'options' was ignored"));
    }
}
