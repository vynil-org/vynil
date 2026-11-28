use std::time::Duration;

use serde_json::Value;

use crate::{
    AppState,
    auth::{AccessLevel, AuthInfo},
    mcp::JsonRpcResponse,
    vynil::{client::VynilClient, types::DeleteWaitOutcome},
};

const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 120;

/// Poll interval while waiting for the deletion to settle.
const WAIT_POLL_INTERVAL_SECS: u64 = 5;

pub async fn call(id: Option<Value>, params: Value, state: &AppState, auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "delete_instance", "tool called");

    if auth.access != AccessLevel::Admin {
        return JsonRpcResponse::err(id, -32003, "VMP-301: Admin access required for delete_instance");
    }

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

    let name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'name' parameter required"),
    };

    let namespace = match params.get("namespace").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'namespace' parameter required"),
    };

    let wait = params
        .get("wait")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let timeout_secs = params
        .get("timeout")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS);

    // Capture the install/teardown job's run *before* issuing the delete, so the wait
    // can tell a fresh teardown failure from a stale one left by the install.
    let job_name = VynilClient::install_job_name(&kind, &namespace, &name);
    let baseline_job = if wait {
        state
            .vynil
            .get_job_run(&state.vynil.vynil_namespace, &job_name)
            .await
            .unwrap_or(None)
    } else {
        None
    };

    match state.vynil.delete_instance(&kind, &name, &namespace).await {
        Ok(true) => {}
        Ok(false) => {
            return JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-204: {kind} instance '{name}' not found in namespace '{namespace}'.\n\
                     Use list_instances to see available instances and verify the name and namespace."
                ),
            );
        }
        Err(e) => {
            tracing::error!(err = %e, "failed to delete instance");
            return JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Failed to delete instance: {e}\n\
                     Check that the MCP server has access to the Kubernetes API and try again."
                ),
            );
        }
    }

    if wait {
        let target = DeleteTarget {
            kind: &kind,
            name: &name,
            namespace: &namespace,
            job_name: &job_name,
            baseline: &baseline_job,
        };
        return wait_and_report(id, state, &target, timeout_secs).await;
    }

    let output = format!(
        "Instance {namespace}/{name} ({kind}) — deletion initiated.\n\n\
         Note: Even if this instance had the Backup feature, backups run on a schedule\n\
         and may be up to 24 hours behind. Data loss is possible if a recent backup\n\
         was not completed.\n\n\
         The Vynil operator will now clean up all resources created by this instance."
    );

    JsonRpcResponse::tool_ok(id, output)
}

/// Identifies the instance being deleted and its install/teardown job.
struct DeleteTarget<'a> {
    kind: &'a str,
    name: &'a str,
    namespace: &'a str,
    job_name: &'a str,
    baseline: &'a Option<crate::vynil::types::JobRun>,
}

/// Wait for the deletion to settle and build the tool response.
async fn wait_and_report(
    id: Option<Value>,
    state: &AppState,
    target: &DeleteTarget<'_>,
    timeout_secs: u64,
) -> JsonRpcResponse {
    let DeleteTarget {
        kind,
        name,
        namespace,
        job_name,
        baseline,
    } = *target;
    match state
        .vynil
        .wait_for_instance_deletion(
            kind,
            name,
            namespace,
            baseline,
            Duration::from_secs(WAIT_POLL_INTERVAL_SECS),
            Duration::from_secs(timeout_secs),
        )
        .await
    {
        DeleteWaitOutcome::Deleted { elapsed_secs } => JsonRpcResponse::tool_ok(
            id,
            format!(
                "Instance {namespace}/{name} ({kind}) — deletion confirmed after {elapsed_secs}s.\n\n\
                 Note: Even if this instance had the Backup feature, backups run on a schedule\n\
                 and may be up to 24 hours behind. Data loss is possible if a recent backup\n\
                 was not completed.\n\n\
                 All resources created by this instance have been cleaned up."
            ),
        ),
        DeleteWaitOutcome::JobFailed {
            elapsed_secs,
            job_uid,
        } => {
            let logs = match job_uid {
                Some(uid) => state
                    .vynil
                    .get_job_run_logs(job_name, &uid)
                    .await
                    .unwrap_or_default(),
                None => state
                    .vynil
                    .get_install_job_logs(kind, name, namespace)
                    .await
                    .unwrap_or_default(),
            };
            JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-406: Teardown job for instance {namespace}/{name} ({kind}) FAILED after {}s (first pod failure).\n\
                     The instance is likely stuck terminating. Teardown job logs:\n\n\
                     {}",
                    elapsed_secs,
                    super::format_job_logs(&logs)
                ),
            )
        }
        DeleteWaitOutcome::TimedOut { elapsed_secs } => {
            // Still terminating — likely stuck on a finalizer or a looping teardown
            // job. Surface the diagnostics directly: the LLM has no other way to read
            // cluster logs, so gather them here instead of telling it to "go check".
            let job_logs = state
                .vynil
                .get_install_job_logs(kind, name, namespace)
                .await
                .unwrap_or_default();
            let controller_logs = state
                .vynil
                .get_controller_logs(name, namespace)
                .await
                .unwrap_or_default();
            JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-401: Instance {namespace}/{name} ({kind}) still terminating after {}s — likely stuck on a finalizer or a failing teardown job.\n\n\
                     Teardown job logs (most recent pod):\n\
                     {}\n\n\
                     Vynil controller logs for this instance:\n\
                     {}",
                    elapsed_secs,
                    super::format_job_logs(&job_logs),
                    super::format_job_logs(&controller_logs)
                ),
            )
        }
    }
}
