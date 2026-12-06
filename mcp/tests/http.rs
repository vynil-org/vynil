use std::sync::{Arc, OnceLock};

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use tower::ServiceExt;
use vynil_mcp::{AppState, auth::AuthState, build_app, build_metrics_app, config::Config};

// ── Prometheus recorder (one-time global init for the test process) ───────────

static PROMETHEUS_INIT: OnceLock<()> = OnceLock::new();

fn ensure_prometheus() {
    PROMETHEUS_INIT.get_or_init(|| {
        // Install rustls crypto provider — required because kube brings in rustls
        // 0.23+ which needs an explicit provider in test environments.
        rustls::crypto::ring::default_provider()
            .install_default()
            .expect("ring crypto provider install failed");
        vynil_mcp::telemetry::init_prometheus().expect("Prometheus recorder init failed in tests");
    });
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn no_auth_state() -> AppState {
    ensure_prometheus();
    let config = Arc::new(Config {
        listen: "0.0.0.0:3000".into(),
        tls_cert: None,
        tls_key: None,
        oidc_issuer: None,
        oidc_audience: None,
        auth_groups_admin: "kubernetes-admin".into(),
        auth_groups_read: "kubernetes-view,kubernetes-edit".into(),
        no_auth: true,
        public_url: None,
        oidc_ca_cert: None,
        metrics_listen: "0.0.0.0:9090".into(),
        otel_endpoint: None,
        static_token: None,
        vynil_namespace: "vynil-system".into(),
        local_jwt: false,
        local_jwt_signing_secret: None,
        local_jwt_issuer: "vynil-mcp".into(),
        local_jwt_audience: "vynil-mcp".into(),
        local_jwt_ttl_secs: 7_776_000,
        local_jwt_secret_admin: "vynil-mcp-token-admin".into(),
        local_jwt_secret_read: "vynil-mcp-token-read".into(),
        mcp_namespace: None,
    });
    let auth = Arc::new(AuthState::new(config.clone()).expect("auth state"));
    let vynil = Arc::new(offline_vynil_client(&config.vynil_namespace));
    AppState { config, auth, vynil }
}

fn auth_state() -> AppState {
    ensure_prometheus();
    let config = Arc::new(Config {
        listen: "0.0.0.0:3000".into(),
        tls_cert: None,
        tls_key: None,
        oidc_issuer: Some("https://authentik.example.com/application/o/mcp/".into()),
        oidc_audience: Some("mcp-client".into()),
        auth_groups_admin: "kubernetes-admin".into(),
        auth_groups_read: "kubernetes-view,kubernetes-edit".into(),
        no_auth: false,
        public_url: Some("https://mcp.example.com".into()),
        oidc_ca_cert: None,
        metrics_listen: "0.0.0.0:9090".into(),
        otel_endpoint: None,
        static_token: None,
        vynil_namespace: "vynil-system".into(),
        local_jwt: false,
        local_jwt_signing_secret: None,
        local_jwt_issuer: "vynil-mcp".into(),
        local_jwt_audience: "vynil-mcp".into(),
        local_jwt_ttl_secs: 7_776_000,
        local_jwt_secret_admin: "vynil-mcp-token-admin".into(),
        local_jwt_secret_read: "vynil-mcp-token-read".into(),
        mcp_namespace: None,
    });
    let auth = Arc::new(AuthState::new(config.clone()).expect("auth state"));
    let vynil = Arc::new(offline_vynil_client(&config.vynil_namespace));
    AppState { config, auth, vynil }
}

const LOCAL_JWT_KEY: &str = include_str!("fixtures/local_jwt_tls.key");
const LOCAL_JWT_CRT: &str = include_str!("fixtures/local_jwt_tls.crt");

/// `AppState` with the cert-manager self-signed JWT mode enabled and the fixture certificate
/// installed as the validation key (no cluster bootstrap — tokens are minted in-test).
async fn local_jwt_state() -> AppState {
    ensure_prometheus();
    let config = Arc::new(Config {
        listen: "0.0.0.0:3000".into(),
        tls_cert: None,
        tls_key: None,
        oidc_issuer: None,
        oidc_audience: None,
        auth_groups_admin: "kubernetes-admin".into(),
        auth_groups_read: "kubernetes-view,kubernetes-edit".into(),
        no_auth: false,
        public_url: None,
        oidc_ca_cert: None,
        metrics_listen: "0.0.0.0:9090".into(),
        otel_endpoint: None,
        static_token: None,
        vynil_namespace: "vynil-system".into(),
        local_jwt: true,
        local_jwt_signing_secret: Some("vynil-mcp-signing".into()),
        local_jwt_issuer: "vynil-mcp".into(),
        local_jwt_audience: "vynil-mcp".into(),
        local_jwt_ttl_secs: 7_776_000,
        local_jwt_secret_admin: "vynil-mcp-token-admin".into(),
        local_jwt_secret_read: "vynil-mcp-token-read".into(),
        mcp_namespace: Some("vynil-mcp".into()),
    });
    let auth = Arc::new(AuthState::new(config.clone()).expect("auth state"));
    auth.set_local_jwt_cert(LOCAL_JWT_CRT.as_bytes())
        .await
        .expect("installing fixture validation cert");
    let vynil = Arc::new(offline_vynil_client(&config.vynil_namespace));
    AppState { config, auth, vynil }
}

fn local_jwt_token(role_group: &str) -> String {
    vynil_mcp::local_jwt::mint_role_token(
        LOCAL_JWT_KEY.as_bytes(),
        role_group,
        "vynil-mcp-test",
        "vynil-mcp",
        "vynil-mcp",
        3600,
    )
    .expect("minting fixture token")
}

fn mcp_request_with_bearer(method: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": {}
            })
            .to_string(),
        ))
        .unwrap()
}

fn mcp_request(method: &str) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": {}
            })
            .to_string(),
        ))
        .unwrap()
}

async fn body_json(body: axum::body::Body) -> serde_json::Value {
    let bytes = body.collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

// ── /health ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn health_returns_200_ok() {
    let app = build_app(no_auth_state());
    let resp = app
        .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["status"], "ok");
}

// ── Auth enforcement ──────────────────────────────────────────────────────────

#[tokio::test]
async fn mcp_without_token_returns_401() {
    let app = build_app(auth_state());
    let resp = app.oneshot(mcp_request("tools/list")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let header = resp.headers().get("www-authenticate").unwrap().to_str().unwrap();
    assert_eq!(
        header,
        r#"Bearer error="invalid_token", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#
    );
}

#[tokio::test]
async fn mcp_with_malformed_bearer_returns_401() {
    let app = build_app(auth_state());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("authorization", "NotBearer token")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

// ── Self-signed JWT mode (cert-manager) ───────────────────────────────────────

#[tokio::test]
async fn local_jwt_valid_admin_token_is_accepted() {
    let app = build_app(local_jwt_state().await);
    let token = local_jwt_token("kubernetes-admin");
    let resp = app
        .oneshot(mcp_request_with_bearer("tools/list", &token))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn local_jwt_valid_read_token_is_accepted() {
    let app = build_app(local_jwt_state().await);
    let token = local_jwt_token("kubernetes-view");
    let resp = app
        .oneshot(mcp_request_with_bearer("tools/list", &token))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn local_jwt_without_token_returns_401() {
    let app = build_app(local_jwt_state().await);
    let resp = app.oneshot(mcp_request("tools/list")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn local_jwt_garbage_token_returns_401() {
    let app = build_app(local_jwt_state().await);
    let resp = app
        .oneshot(mcp_request_with_bearer("tools/list", "not-a-jwt"))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn local_jwt_unknown_group_token_returns_403() {
    let app = build_app(local_jwt_state().await);
    let token = local_jwt_token("some-unmapped-group");
    let resp = app
        .oneshot(mcp_request_with_bearer("tools/list", &token))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ── MCP protocol ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn initialize_returns_protocol_version() {
    let app = build_app(no_auth_state());
    let resp = app.oneshot(mcp_request("initialize")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["jsonrpc"], "2.0");
    assert_eq!(json["id"], 1);
    assert_eq!(json["result"]["protocolVersion"], "2024-11-05");
    assert!(json["result"]["capabilities"]["tools"].is_object());
    assert!(json["result"]["serverInfo"]["name"].is_string());
}

#[tokio::test]
async fn tools_list_returns_seven_tools() {
    let app = build_app(no_auth_state());
    let resp = app.oneshot(mcp_request("tools/list")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    let tools = json["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 7);
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"list_packages"));
    assert!(names.contains(&"get_package_info"));
    assert!(names.contains(&"list_instances"));
    assert!(names.contains(&"get_instance_status"));
    assert!(names.contains(&"upsert_instance"));
    assert!(names.contains(&"delete_instance"));
    assert!(names.contains(&"force_package_scan"));
    assert!(json["error"].is_null());
}

#[tokio::test]
async fn tools_list_packages_has_search_and_category_params() {
    let app = build_app(no_auth_state());
    let resp = app.oneshot(mcp_request("tools/list")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    let tools = json["result"]["tools"].as_array().unwrap();

    // Find list_packages tool
    let list_pkgs = tools
        .iter()
        .find(|t| t["name"] == "list_packages")
        .expect("list_packages tool not found");

    let props = &list_pkgs["inputSchema"]["properties"];
    assert!(props.get("jukebox").is_some(), "missing jukebox param");
    assert!(props.get("search").is_some(), "missing search param");
    assert!(props.get("category").is_some(), "missing category param");

    // Verify category has enum values
    let category = &props["category"];
    let enum_vals = &category["enum"];
    assert!(
        enum_vals
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("tenant"))
    );
    assert!(
        enum_vals
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("system"))
    );
    assert!(
        enum_vals
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("service"))
    );
}

#[tokio::test]
async fn tools_list_get_instance_status_mentions_options() {
    let app = build_app(no_auth_state());
    let resp = app.oneshot(mcp_request("tools/list")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    let tools = json["result"]["tools"].as_array().unwrap();

    let get_status = tools
        .iter()
        .find(|t| t["name"] == "get_instance_status")
        .expect("get_instance_status tool not found");

    let desc = get_status["description"].as_str().unwrap();
    assert!(
        desc.to_lowercase().contains("options") || desc.to_lowercase().contains("option"),
        "get_instance_status description should mention options"
    );
}

#[tokio::test]
async fn tools_call_unknown_tool_returns_error() {
    let app = build_app(no_auth_state());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"foo","arguments":{}}}"#,
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["error"]["code"], -32602);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown tool: foo")
    );
    assert!(json["result"].is_null());
}

/// Call a tool with arguments that are rejected before any cluster access.
async fn call_rejected_tool(tool: &str, arguments: serde_json::Value) -> serde_json::Value {
    let app = build_app(no_auth_state());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}
            })
            .to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp.into_body()).await
}

#[tokio::test]
async fn read_tools_validate_parameters_before_reading_the_cluster() {
    let json = call_rejected_tool(
        "get_instance_status",
        serde_json::json!({"name": "n", "namespace": "ns", "kind": "bogus"}),
    )
    .await;
    assert_eq!(json["error"]["code"], -32602);
    assert!(json["error"]["message"].as_str().unwrap().starts_with("VMP-201"));

    let json = call_rejected_tool("get_instance_status", serde_json::json!({"namespace": "ns"})).await;
    assert_eq!(json["error"]["code"], -32602);

    let json = call_rejected_tool("list_instances", serde_json::json!({"kind": "bogus"})).await;
    assert_eq!(json["error"]["code"], -32602);
    assert!(json["error"]["message"].as_str().unwrap().starts_with("VMP-201"));
}

#[tokio::test]
async fn unknown_method_returns_rpc_error() {
    let app = build_app(no_auth_state());
    let resp = app.oneshot(mcp_request("unknown/method")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["error"]["code"], -32601);
    assert!(
        json["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown/method")
    );
}

#[tokio::test]
async fn notification_without_id_returns_202() {
    let app = build_app(no_auth_state());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn response_id_matches_request_id() {
    let app = build_app(no_auth_state());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":"req-xyz","method":"tools/list","params":{}}"#,
        ))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["id"], "req-xyz");
}

// ── ping (pre-auth liveness) ──────────────────────────────────────────────────

#[tokio::test]
async fn ping_without_token_returns_empty_result() {
    // auth is enabled here; ping must still succeed without a bearer token.
    let app = build_app(auth_state());
    let resp = app.oneshot(mcp_request("ping")).await.unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["jsonrpc"], "2.0");
    assert_eq!(json["id"], 1);
    assert_eq!(json["result"], serde_json::json!({}));
    assert!(json["error"].is_null());
}

#[tokio::test]
async fn ping_echoes_request_id_under_local_jwt() {
    // Even in self-signed JWT mode, ping bypasses auth and echoes the request id.
    let app = build_app(local_jwt_state().await);
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"jsonrpc":"2.0","id":"ping-7","method":"ping"}"#))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["id"], "ping-7");
    assert_eq!(json["result"], serde_json::json!({}));
}

// ── OAuth metadata ────────────────────────────────────────────────────────────

#[tokio::test]
async fn oauth_metadata_contains_resource_and_auth_servers() {
    let app = build_app(auth_state());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["resource"], "https://mcp.example.com");
    assert!(
        json["authorization_servers"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(
                "https://authentik.example.com/application/o/mcp/"
            ))
    );
    assert_eq!(json["bearer_methods_supported"], serde_json::json!(["header"]));
}

#[tokio::test]
async fn oauth_metadata_defaults_to_localhost_without_public_url() {
    let app = build_app(no_auth_state());
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp.into_body()).await;
    assert_eq!(json["resource"], "http://localhost:3000");
    assert_eq!(json["authorization_servers"], serde_json::json!([]));
}

// ── Metrics endpoint ──────────────────────────────────────────────────────────

#[tokio::test]
async fn metrics_returns_200_with_prometheus_content_type() {
    ensure_prometheus();

    let app = build_metrics_app();
    let resp = app
        .oneshot(Request::builder().uri("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp.headers().get("content-type").unwrap().to_str().unwrap();
    assert!(ct.contains("text/plain"), "unexpected content-type: {ct}");
    assert!(
        ct.contains("0.0.4"),
        "missing exposition version in content-type: {ct}"
    );
}

#[tokio::test]
async fn metrics_body_is_valid_prometheus_text() {
    ensure_prometheus();

    // Emit a known counter so we have at least one metric to assert on.
    metrics::counter!("test_counter_total", "label" => "value").increment(1);

    let app = build_metrics_app();
    let resp = app
        .oneshot(Request::builder().uri("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();

    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let text = std::str::from_utf8(&body).unwrap();
    assert!(
        text.contains("test_counter_total"),
        "metric not found in output:\n{text}"
    );
}

/// Client Kubernetes pointant sur une adresse injoignable : les tests HTTP n'ont besoin ni de
/// kubeconfig ni de cluster, tant qu'ils n'appellent pas l'API Kubernetes.
fn offline_vynil_client(namespace: &str) -> vynil_mcp::vynil::VynilClient {
    let config = kube::Config::new("http://127.0.0.1:1".parse().expect("static uri"));
    let client = kube::Client::try_from(config).expect("offline kube client");
    vynil_mcp::vynil::VynilClient::from_client(client, namespace.to_owned())
}

#[tokio::test]
async fn app_state_debug_masks_static_token() {
    let base = no_auth_state();
    let mut cfg = (*base.config).clone();
    cfg.static_token = Some("s3cret-token".into());
    let state = AppState {
        config: Arc::new(cfg),
        auth: base.auth.clone(),
        vynil: base.vynil,
    };
    assert!(!format!("{state:?}").contains("s3cret-token"));
}
