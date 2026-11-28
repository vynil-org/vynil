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
        wait,
        timeout_secs,
    })
}

/// Check if a namespace has the tenant label required for `TenantInstance`.
///
/// Returns `Ok(true)` if the label is present, `Ok(false)` if missing, and `Err` on API failure.
async fn ensure_tenant_label(state: &AppState, namespace: &str) -> anyhow::Result<()> {
    if !state.vynil.namespace_has_tenant_label(namespace).await? {
        anyhow::bail!(
            "VMP-205: Cannot install TenantInstance in namespace \"{namespace}\": namespace does not have the tenant label.\nThe tenant label key is: vynil.solidite.fr/tenant (or TENANT_LABEL env var on the cluster).\nLabel the namespace first, or use a namespace that already has this label.\nUse list_instances to see existing tenant namespaces."
        );
    }
    Ok(())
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
    let instance_existed = state
        .vynil
        .instance_exists(kind, name, namespace)
        .await
        .unwrap_or(false);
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

/// Build `ReconcileParams` and wait for the reconciliation job.
async fn wait_for_reconciliation_if_requested(state: &AppState, parsed: &UpsertParams) -> JsonRpcResponse {
    let job_name = VynilClient::install_job_name(&parsed.kind, &parsed.namespace, &parsed.name);
    let baseline_job = state
        .vynil
        .get_job_run(&state.vynil.vynil_namespace, &job_name)
        .await
        .unwrap_or(None);
    wait_for_reconciliation(state, &ReconcileParams {
        id: parsed.id.clone(),
        job_name: &job_name,
        baseline_job: baseline_job.as_ref(),
        kind: &parsed.kind,
        name: &parsed.name,
        namespace: &parsed.namespace,
        jukebox: &parsed.jukebox,
        category: &parsed.category,
        package: &parsed.package,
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
        match ensure_tenant_label(state, &parsed.namespace).await {
            Ok(()) => {}
            Err(e) => {
                tracing::warn!(err = %e, "namespace missing tenant label for TenantInstance");
                return JsonRpcResponse::err(parsed.id.clone(), -32602, e.to_string());
            }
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
    match apply_force_reinstall_or_spec(state, &parsed.kind, &parsed.name, &parsed.namespace, &spec).await {
        Ok(applied) => {
            // If we force-reinstalled, wait for the new reconcile triggered by the annotation.
            if applied && parsed.wait {
                return wait_for_reconciliation_if_requested(state, &parsed).await;
            }
        }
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
    }

    // Wait for reconciliation if requested.
    if parsed.wait {
        return wait_for_reconciliation_if_requested(state, &parsed).await;
    }

    let output = format!(
        "Instance {}/{} ({}) — upsert applied.\n\
         Package: {}/{} from jukebox \"{}\"\n\n\
         The Vynil operator will now reconcile the instance. Use get_instance_status to monitor progress.",
        parsed.namespace, parsed.name, parsed.kind, parsed.category, parsed.package, parsed.jukebox,
    );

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
                     {}",
                    params.namespace,
                    params.name,
                    params.kind,
                    elapsed_secs,
                    params.category,
                    params.package,
                    params.jukebox,
                    format_conditions_summary(&conditions)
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
