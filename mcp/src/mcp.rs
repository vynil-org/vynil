use axum::{
    Json,
    extract::{Extension, Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{AppState, auth::AuthInfo};

// ── JSON-RPC 2.0 types ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl JsonRpcResponse {
    pub(crate) const fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    pub(crate) fn err(id: Option<Value>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }

    /// MCP spec tool result (success).
    /// Response: `{ result: { content: [{ type: "text", text }], isError: false } }`
    pub(crate) fn tool_ok(id: Option<Value>, text: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(serde_json::json!({
                "content": [{ "type": "text", "text": text.into() }],
                "isError": false
            })),
            error: None,
        }
    }

    /// MCP spec tool result (error).
    /// Response: `{ result: { content: [{ type: "text", text }], isError: true } }`
    pub(crate) fn tool_err(id: Option<Value>, text: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(serde_json::json!({
                "content": [{ "type": "text", "text": text.into() }],
                "isError": true
            })),
            error: None,
        }
    }
}

// ── Pre-auth ping interception ────────────────────────────────────────────────

/// Maximum body size we buffer to peek the JSON-RPC method.
/// Matches axum's default request body limit so non-ping requests keep the same protection.
const MAX_PEEK_BYTES: usize = 2 * 1024 * 1024;

/// Middleware running **before** `require_auth`: answer MCP `ping` without authentication.
///
/// The MCP spec lets either party send `ping` at any time to check liveness, and some clients
/// do so before (or without) presenting a bearer token. We therefore intercept `ping` ahead of
/// the auth layer and return the spec-mandated empty result. Every other method is forwarded
/// untouched to `require_auth`.
pub async fn intercept_ping(req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, MAX_PEEK_BYTES).await else {
        // Body consumed and unreadable/oversized — we can no longer forward it.
        return Json(JsonRpcResponse::err(
            None,
            -32700,
            "VMP-121: request body could not be read",
        ))
        .into_response();
    };

    if let Ok(rpc) = serde_json::from_slice::<JsonRpcRequest>(&bytes)
        && rpc.method == "ping"
    {
        metrics::counter!("mcp_requests_total", "method" => "ping").increment(1);
        return Json(JsonRpcResponse::ok(rpc.id, serde_json::json!({}))).into_response();
    }

    let req = Request::from_parts(parts, axum::body::Body::from(bytes));
    next.run(req).await
}

// ── MCP POST /mcp ─────────────────────────────────────────────────────────────

pub async fn handle(
    State(state): State<AppState>,
    Extension(auth): Extension<AuthInfo>,
    Json(req): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    // Notifications have no id and expect HTTP 202, no body
    if req.id.is_none() {
        metrics::counter!("mcp_requests_total", "method" => "notification").increment(1);
        return StatusCode::ACCEPTED.into_response();
    }

    metrics::counter!("mcp_requests_total", "method" => req.method.clone()).increment(1);

    let response = match req.method.as_str() {
        "initialize" => handle_initialize(req.id, req.params),
        "notifications/initialized" => {
            // Should not happen (no id), but handle gracefully
            return StatusCode::ACCEPTED.into_response();
        }
        "tools/list" => handle_tools_list(req.id),
        "tools/call" => {
            let tool_name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = req.params.get("arguments").cloned().unwrap_or(Value::Null);
            match tool_name {
                "list_packages" => crate::tools::list_packages::call(req.id, args, &state, &auth).await,
                "get_package_info" => crate::tools::get_package_info::call(req.id, args, &state, &auth).await,
                "list_instances" => crate::tools::list_instances::call(req.id, args, &state, &auth).await,
                "get_instance_status" => {
                    crate::tools::get_instance_status::call(req.id, args, &state, &auth).await
                }
                "upsert_instance" => crate::tools::upsert_instance::call(req.id, args, &state, &auth).await,
                "delete_instance" => crate::tools::delete_instance::call(req.id, args, &state, &auth).await,
                "force_package_scan" => {
                    crate::tools::force_package_scan::call(req.id, args, &state, &auth).await
                }
                _ => JsonRpcResponse::err(req.id, -32602, format!("Unknown tool: {tool_name}")),
            }
        }
        _ => JsonRpcResponse::err(req.id, -32601, format!("Method not found: {}", req.method)),
    };

    Json(response).into_response()
}

pub(crate) fn handle_initialize(id: Option<Value>, _params: Value) -> JsonRpcResponse {
    JsonRpcResponse::ok(
        id,
        serde_json::json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
            }
        }),
    )
}

pub(crate) fn handle_tools_list(id: Option<Value>) -> JsonRpcResponse {
    let mut tools = discovery_tool_defs();
    tools.extend(mutation_tool_defs());
    JsonRpcResponse::ok(id, serde_json::json!({ "tools": tools }))
}

fn discovery_tool_defs() -> Vec<Value> {
    vec![
        serde_json::json!({
            "name": "list_packages",
            "description": "List all Vynil packages available on this cluster, grouped by type (Tenant, System, Service).\n\nUse this tool first to discover what can be installed. Each entry shows the package name, category, version, description, and supported features (Upgrade, Backup, HighAvailability, etc.).\n\nPackages are deduplicated across jukeboxes — only the highest maturity jukebox is shown (Stable > Beta > Alpha).\n\nTypical workflow: list_packages → get_package_info → upsert_instance",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "jukebox": { "type": "string", "description": "Filter to a specific jukebox by name" },
                    "search": { "type": "string", "description": "Search keywords in package name, category and description. Multiple words are ANDed; if no result, falls back to OR" },
                    "category": { "type": "string", "enum": ["tenant", "system", "service"], "description": "Filter to a specific package type" }
                }
            }
        }),
        serde_json::json!({
            "name": "get_package_info",
            "description": "Get full details about a specific Vynil package: description, available options with their types and default values, requirements (packages that must be installed first), and recommendations.\n\nAlso checks which requirements are already satisfied on the cluster and which are missing. A missing required package must be installed first — upsert_instance will fail or misbehave if requirements are not met.\n\nUse this before calling upsert_instance to know which options are required vs optional, what the package expects, and whether prerequisites are in place.",
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "description": "Package name (e.g. 'nextcloud')" },
                    "category": { "type": "string", "description": "Narrow search if multiple packages share the same name" },
                    "jukebox": { "type": "string", "description": "Disambiguate when the same package exists in multiple jukeboxes" }
                }
            }
        }),
        serde_json::json!({
            "name": "list_instances",
            "description": "List the installed System and Service instances of the cluster with their current status (Ready or NOT READY), from the Vynil diagnostic server's inventory.\n\nTenant instances are not part of that inventory: use get_instance_status on a known tenant instance. Use get_instance_status for the failing condition and its logs.\n\nTypical workflow for diagnosis: list_instances → get_instance_status",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "namespace": { "type": "string", "description": "Filter to a specific namespace" },
                    "kind": { "type": "string", "enum": ["tenant", "system", "service"], "description": "Filter to a specific instance type" },
                    "errors_only": { "type": "boolean", "description": "Show only instances that are not Ready" }
                }
            }
        }),
        serde_json::json!({
            "name": "get_instance_status",
            "description": "Full diagnostic on a Vynil instance: all conditions with their status and error messages, installed version, configured options, published service URLs, and — when the installation is failing — the relevant logs from the install job, the Vynil controller and the workloads, and the children that are not healthy (all scrubbed of secrets by the diagnostic server).\n\nUse this when an instance is not Ready to understand exactly what is failing and why. Also shows the current options so you can reconfigure or reinstall with the same settings.",
            "inputSchema": {
                "type": "object",
                "required": ["name", "namespace", "kind"],
                "properties": {
                    "name": { "type": "string", "description": "Instance name" },
                    "namespace": { "type": "string", "description": "Instance namespace" },
                    "kind": { "type": "string", "enum": ["tenant", "system", "service"], "description": "Instance type" }
                }
            }
        }),
    ]
}

fn mutation_tool_defs() -> Vec<Value> {
    vec![
        serde_json::json!({
            "name": "upsert_instance",
            "description": "Install or update a Vynil package instance. Creates the instance if it does not exist, updates options if it does.\n\nIf the instance already exists and no options are provided, the tool automatically forces a reinstallation so the operator reconciles the instance.\n\nIMPORTANT: Call get_package_info first to know required options and check prerequisites. Missing required options or unmet requirements will cause the installation to fail.\n\nNamespace constraints by kind:\n  tenant  — namespace must carry the label \"vynil.solidite.fr/tenant\" (configurable via TENANT_LABEL env on the cluster). This tool verifies the label before applying.\n  system  — any namespace; no label required.\n  service — any namespace; no label required.",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "name", "namespace", "jukebox", "category", "package"],
                "properties": {
                    "kind": { "type": "string", "enum": ["tenant", "system", "service"] },
                    "name": { "type": "string", "description": "Instance name (lowercase, no spaces)" },
                    "namespace": { "type": "string", "description": "Target namespace" },
                    "jukebox": { "type": "string", "description": "Source jukebox name (from list_packages)" },
                    "category": { "type": "string", "description": "Package category (e.g. 'apps', 'db', 'infra')" },
                    "package": { "type": "string", "description": "Package name (e.g. 'nextcloud')" },
                    "options": { "type": "object", "description": "Package configuration (see get_package_info for available options)" },
                    "wait": { "type": "boolean", "description": "Wait for the instance to reach Ready or Failed state after applying (default: false)" },
                    "timeout": { "type": "integer", "description": "Maximum wait time in seconds when wait=true (default: 300)" }
                }
            }
        }),
        serde_json::json!({
            "name": "delete_instance",
            "description": "Uninstall a Vynil instance and remove all resources it created.\n\nWARNING: This is irreversible. Even if the instance has the Backup feature enabled, backups run on a schedule and can be up to 24 hours behind — data loss is possible. Always confirm with the user before calling this tool.\n\nCall get_instance_status first to confirm the instance exists and review its current state.",
            "inputSchema": {
                "type": "object",
                "required": ["kind", "name", "namespace"],
                "properties": {
                    "kind": { "type": "string", "enum": ["tenant", "system", "service"] },
                    "name": { "type": "string", "description": "Instance name" },
                    "namespace": { "type": "string", "description": "Instance namespace" },
                    "wait": { "type": "boolean", "description": "Wait for the instance to be fully deleted or fail (default: false)" },
                    "timeout": { "type": "integer", "description": "Maximum wait time in seconds when wait=true (default: 120)" }
                }
            }
        }),
        serde_json::json!({
            "name": "force_package_scan",
            "description": "Force a Vynil JukeBox to rescan and update the metadata for a specific package.\n\nTriggers a scan job that refreshes the package info (version, options, requirements) from the source. The tool blocks until the scan job completes.\n\nUse this after pushing an updated package to the JukeBox source (e.g. Harbor registry) to make the new version available.",
            "inputSchema": {
                "type": "object",
                "required": ["jukebox", "category", "package"],
                "properties": {
                    "jukebox": { "type": "string", "description": "JukeBox name (e.g. 'vynil')" },
                    "category": { "type": "string", "description": "Package category (e.g. 'ia')" },
                    "package": { "type": "string", "description": "Package name (e.g. 'grafana-mcp')" },
                    "interval": { "type": "integer", "description": "Poll interval in seconds (default: 5)" },
                    "annotation_timeout": { "type": "integer", "description": "Max wait for operator to pick up annotation in seconds (default: 30)" },
                    "job_timeout": { "type": "integer", "description": "Max wait for scan job to complete in seconds (default: 120)" }
                }
            }
        }),
    ]
}

// ── GET /.well-known/oauth-protected-resource (RFC 9728) ─────────────────────

pub async fn oauth_metadata(State(state): State<AppState>) -> Json<Value> {
    let resource = state
        .config
        .public_url
        .as_deref()
        .unwrap_or(crate::config::DEFAULT_PUBLIC_URL);

    let auth_servers: Vec<_> = state
        .config
        .oidc_issuer
        .iter()
        .map(std::string::String::as_str)
        .collect();

    Json(serde_json::json!({
        "resource": resource,
        "authorization_servers": auth_servers,
        "bearer_methods_supported": ["header"],
    }))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_returns_correct_protocol_version() {
        let resp = handle_initialize(Some(serde_json::json!(1)), Value::Null);
        let result = resp.result.unwrap();
        assert_eq!(result["protocolVersion"], "2024-11-05");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(result["serverInfo"]["name"].is_string());
        assert!(result["serverInfo"]["version"].is_string());
    }

    #[test]
    fn initialize_echoes_request_id() {
        let id = serde_json::json!("req-abc");
        let resp = handle_initialize(Some(id.clone()), Value::Null);
        assert_eq!(resp.id.unwrap(), id);
    }

    #[test]
    fn tools_list_returns_seven_tools() {
        let resp = handle_tools_list(Some(serde_json::json!(1)));
        let tools = &resp.result.unwrap()["tools"];
        let tools_arr = tools.as_array().unwrap();
        assert_eq!(tools_arr.len(), 7);
        let names: Vec<_> = tools_arr.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"list_packages"));
        assert!(names.contains(&"get_package_info"));
        assert!(names.contains(&"list_instances"));
        assert!(names.contains(&"get_instance_status"));
        assert!(names.contains(&"upsert_instance"));
        assert!(names.contains(&"delete_instance"));
        assert!(names.contains(&"force_package_scan"));
    }

    #[test]
    fn rpc_ok_has_no_error() {
        let resp = JsonRpcResponse::ok(Some(serde_json::json!(42)), serde_json::json!("data"));
        assert!(resp.error.is_none());
        assert_eq!(resp.result.unwrap(), "data");
        assert_eq!(resp.jsonrpc, "2.0");
    }

    #[test]
    fn rpc_err_has_no_result() {
        let resp = JsonRpcResponse::err(Some(serde_json::json!(42)), -32601, "not found");
        assert!(resp.result.is_none());
        let err = resp.error.unwrap();
        assert_eq!(err.code, -32601);
        assert_eq!(err.message, "not found");
    }

    #[test]
    fn rpc_err_code_method_not_found() {
        let resp = JsonRpcResponse::err(None, -32601, "Method not found: foo");
        assert_eq!(resp.error.unwrap().code, -32601);
    }

    #[test]
    fn tool_ok_has_mcp_content_format() {
        let resp = JsonRpcResponse::tool_ok(Some(serde_json::json!(1)), "hello");
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["content"][0]["type"], "text");
        assert_eq!(result["content"][0]["text"], "hello");
        assert_eq!(result["isError"], false);
    }

    #[test]
    fn tool_err_has_mcp_error_format() {
        let resp = JsonRpcResponse::tool_err(Some(serde_json::json!(1)), "something failed");
        assert!(resp.error.is_none());
        let result = resp.result.unwrap();
        assert_eq!(result["content"][0]["type"], "text");
        assert_eq!(result["content"][0]["text"], "something failed");
        assert_eq!(result["isError"], true);
    }
}
