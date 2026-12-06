use std::time::Duration;

use serde_json::Value;

use crate::{
    AppState,
    auth::{AccessLevel, AuthInfo},
    mcp::JsonRpcResponse,
    vynil::types::JobWaitOutcome,
};

const ANNOTATION_KEY: &str = "vynil.solidite.fr/force-scan";

/// Default poll interval in seconds.
const DEFAULT_INTERVAL_SECS: u64 = 5;

/// Default timeout for the annotation to be consumed (operator picked it up).
const DEFAULT_ANNOTATION_TIMEOUT_SECS: u64 = 30;

/// Default timeout for the scan job to complete.
const DEFAULT_JOB_TIMEOUT_SECS: u64 = 120;

pub async fn call(id: Option<Value>, params: Value, state: &AppState, auth: &AuthInfo) -> JsonRpcResponse {
    tracing::info!(tool = "force_package_scan", "tool called");

    if auth.access != AccessLevel::Admin {
        return JsonRpcResponse::err(
            id,
            -32003,
            "VMP-301: Admin access required for force_package_scan",
        );
    }

    let jukebox = match params.get("jukebox").and_then(|v| v.as_str()) {
        Some(j) => j.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'jukebox' parameter required"),
    };
    let category = match params.get("category").and_then(|v| v.as_str()) {
        Some(c) => c.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'category' parameter required"),
    };
    let package = match params.get("package").and_then(|v| v.as_str()) {
        Some(p) => p.to_string(),
        None => return JsonRpcResponse::err(id, -32602, "VMP-201: 'package' parameter required"),
    };

    let (interval, annotation_timeout, job_timeout) = parse_durations(&params);

    let annotation_value = format!("{category}/{package}");

    // Step 1: Verify the jukebox exists
    match state.vynil.get_jukebox(&jukebox).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return JsonRpcResponse::err(
                id,
                -32602,
                format!(
                    "VMP-202: JukeBox '{jukebox}' not found. Use list_packages to see available jukeboxes."
                ),
            );
        }
        Err(e) => {
            tracing::error!(err = %e, "failed to check jukebox existence");
            return JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Failed to query JukeBox: {e}\n\
                     Check that the MCP server has access to the Kubernetes API."
                ),
            );
        }
    }

    // Capture the scan job's current run *before* triggering, so we can tell a fresh
    // scan from a stale Complete one left by a previous scan (avoids a false "done").
    let job_name = format!("scan-{jukebox}");
    let baseline_job = state
        .vynil
        .get_job_run(&state.vynil.vynil_namespace, &job_name)
        .await
        .unwrap_or(None);

    // Step 2: Add the annotation to trigger the scan
    match state
        .vynil
        .annotate_jukebox_scan(&jukebox, &annotation_value)
        .await
    {
        Ok(()) => {}
        Err(e) => {
            tracing::error!(err = %e, "failed to annotate jukebox");
            return JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Failed to trigger package scan: {e}\n\
                     Check that the MCP server has access to the Kubernetes API."
                ),
            );
        }
    }

    tracing::info!(
        jukebox = %jukebox,
        annotation = %annotation_value,
        "annotation applied, waiting for operator to consume"
    );

    // Step 3: Wait for the operator to consume the annotation (it removes it)
    if let Err(msg) = wait_annotation_consumed(state, &jukebox, annotation_timeout, interval).await {
        return JsonRpcResponse::tool_err(id, msg);
    }

    // Step 4: Wait for the fresh scan job to complete
    let scan = ScanJob {
        jukebox: &jukebox,
        category: &category,
        package: &package,
        job_name: &job_name,
        baseline: &baseline_job,
        interval,
        timeout: job_timeout,
    };
    wait_scan_job(id, state, &scan).await
}

/// Read the poll interval and the two timeouts (annotation pickup, job completion).
fn parse_durations(params: &Value) -> (Duration, Duration, Duration) {
    let secs = |key: &str, default: u64| {
        Duration::from_secs(params.get(key).and_then(Value::as_u64).unwrap_or(default))
    };
    (
        secs("interval", DEFAULT_INTERVAL_SECS),
        secs("annotation_timeout", DEFAULT_ANNOTATION_TIMEOUT_SECS),
        secs("job_timeout", DEFAULT_JOB_TIMEOUT_SECS),
    )
}

/// Wait until the operator removes the scan annotation; `Err` carries the timeout message.
async fn wait_annotation_consumed(
    state: &AppState,
    jukebox: &str,
    annotation_timeout: Duration,
    interval: Duration,
) -> Result<(), String> {
    let start = std::time::Instant::now();
    loop {
        if start.elapsed() > annotation_timeout {
            return Err(format!(
                "VMP-403: Timed out after {}s waiting for the Vynil operator to consume \
                 the scan annotation on JukeBox '{jukebox}'.\n\
                 The operator may not be running. Check the Vynil controller pods in namespace '{}'.",
                annotation_timeout.as_secs(),
                state.vynil.vynil_namespace
            ));
        }
        match state.vynil.jukebox_has_annotation(jukebox, ANNOTATION_KEY).await {
            Ok(false) => return Ok(()), // Annotation consumed, operator started the job
            Ok(true) => {
                tokio::time::sleep(interval).await;
            }
            Err(e) => {
                tracing::warn!(err = %e, "failed to check jukebox annotation");
                tokio::time::sleep(interval).await;
            }
        }
    }
}

/// A scan job to wait for, with the identity of the package being scanned.
struct ScanJob<'a> {
    jukebox: &'a str,
    category: &'a str,
    package: &'a str,
    job_name: &'a str,
    baseline: &'a Option<crate::vynil::types::JobRun>,
    interval: Duration,
    timeout: Duration,
}

/// Wait for the fresh scan job and build the tool response.
async fn wait_scan_job(id: Option<Value>, state: &AppState, scan: &ScanJob<'_>) -> JsonRpcResponse {
    let ScanJob {
        jukebox,
        category,
        package,
        job_name,
        baseline,
        interval,
        timeout: job_timeout,
    } = *scan;
    tracing::info!(job = %job_name, "waiting for scan job to complete");

    match state
        .vynil
        .wait_for_fresh_job(
            &state.vynil.vynil_namespace,
            job_name,
            baseline,
            interval,
            job_timeout,
        )
        .await
    {
        Ok(JobWaitOutcome::Completed { elapsed_secs }) => JsonRpcResponse::tool_ok(
            id,
            format!(
                "Package {category}/{package} scan completed in JukeBox \"{jukebox}\" after {elapsed_secs}s.\n\
                 The package metadata has been refreshed. Use get_package_info to see the updated details."
            ),
        ),
        Ok(JobWaitOutcome::Failed {
            elapsed_secs,
            job_uid,
        }) => {
            let logs = match job_uid {
                Some(uid) => state
                    .vynil
                    .get_job_run_logs(job_name, &uid)
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-405: Scan job '{job_name}' failed in namespace '{}' after {}s (first pod failure).\n\
                     Scan job logs:\n\n\
                     {}",
                    state.vynil.vynil_namespace,
                    elapsed_secs,
                    super::format_job_logs(&logs)
                ),
            )
        }
        Ok(JobWaitOutcome::TimedOut { .. }) => JsonRpcResponse::tool_err(
            id,
            format!(
                "VMP-404: Timed out after {}s waiting for scan job '{job_name}' to complete \
                 in namespace '{}'.",
                job_timeout.as_secs(),
                state.vynil.vynil_namespace
            ),
        ),
        Err(e) => {
            tracing::error!(err = %e, "error during scan job wait");
            JsonRpcResponse::tool_err(
                id,
                format!(
                    "VMP-101: Error waiting for scan job '{job_name}': {e}\n\
                     Check the job in namespace '{}'.",
                    state.vynil.vynil_namespace
                ),
            )
        }
    }
}
