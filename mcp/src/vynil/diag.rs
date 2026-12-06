use axum::http::Request;
use kube::Client;
use serde::Deserialize;
use serde_json::Value;

use super::types::InstanceCondition;

/// Base path of the aggregated diagnostic API served by `vynil-server` through the Kubernetes API server.
pub const API_BASE: &str = "/apis/admin.vynil.solidite.fr/v1";

/// Instance name used to address the cluster-wide items (`packages`): the server answers them
/// whatever the path, but the route still requires a syntactically valid namespace and name.
pub const ANCHOR_NAME: &str = "vynil-mcp";

/// The diagnostic items the MCP consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Packages,
    State,
    Children,
    AgentLog,
    ChildLogs,
    OperatorLog,
}

impl Item {
    /// The path segment of the item on the diagnostic API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Packages => "packages",
            Self::State => "state",
            Self::Children => "children",
            Self::AgentLog => "agentlog",
            Self::ChildLogs => "childlogs",
            Self::OperatorLog => "operatorlog",
        }
    }
}

/// Failure of a diagnostic API call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiagError {
    /// The caller identity (the MCP `ServiceAccount`) may not read the item (403).
    #[error("access denied by the diagnostic API: {0}")]
    Forbidden(String),
    /// The instance does not exist (404 `DIAG-002`).
    #[error("instance not found: {0}")]
    NotFound(String),
    /// The item is disabled on the diagnostic server (`DIAG-007`, `--enable-packages=false`).
    #[error("item disabled on the diagnostic server: {0}")]
    Disabled(String),
    /// The diagnostic API is not served: 503 from the API server, or an unknown route (404 without a
    /// `DIAG-` code).
    #[error("diagnostic API unavailable: {0}")]
    Unavailable(String),
    /// `kind` is not one of `tenant`, `system`, `service`.
    #[error("unknown instance kind '{0}'")]
    UnknownKind(String),
    /// `namespace` or `name` is not a valid DNS-1123 name, so no such instance can exist.
    #[error("invalid namespace or name '{0}'")]
    InvalidName(String),
    /// Transport failure, unexpected status or unparsable body.
    #[error("{0}")]
    Other(String),
}

/// Minimal view of a row of the `packages` item.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PackageEntry {
    /// `ServiceInstance` or `SystemInstance`.
    pub kind: String,
    pub namespace: String,
    pub name: String,
    pub package: String,
    #[serde(default)]
    pub tag: Option<String>,
    pub ready: bool,
}

#[derive(Debug, Deserialize)]
struct PackagesDoc {
    items: Vec<PackageEntry>,
}

/// Reference of a child object, as serialized by the server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChildRef {
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub namespace: Option<String>,
}

/// A child of an instance with its live (scrubbed) object; `state` is `None` when it could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChildState {
    pub child: ChildRef,
    #[serde(default)]
    pub state: Option<Value>,
}

/// Plural resource name of an instance `kind` (`tenant`, `system`, `service`).
#[must_use]
pub fn kind_plural(kind: &str) -> Option<&'static str> {
    match kind {
        "tenant" => Some("tenantinstances"),
        "system" => Some("systeminstances"),
        "service" => Some("serviceinstances"),
        _ => None,
    }
}

/// DNS-1123 subdomain, as the server validates `{ns}` and `{name}`.
fn is_dns1123(s: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    edge(s.chars().next())
        && edge(s.chars().next_back())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
}

/// Path of `item` for an instance, with the plural `kind_plural`.
///
/// # Errors
///
/// [`DiagError::InvalidName`] when `namespace` or `name` is not a DNS-1123 name.
pub fn item_path(namespace: &str, kind_plural: &str, name: &str, item: Item) -> Result<String, DiagError> {
    for part in [namespace, name] {
        if !is_dns1123(part) {
            return Err(DiagError::InvalidName(part.to_string()));
        }
    }
    Ok(format!(
        "{API_BASE}/namespaces/{namespace}/{kind_plural}/{name}/{}",
        item.as_str()
    ))
}

/// Map an HTTP failure of the diagnostic API to a [`DiagError`].
#[must_use]
pub fn classify_error(code: u16, message: &str) -> DiagError {
    let message = message.to_string();
    if message.contains("DIAG-007") {
        return DiagError::Disabled(message);
    }
    match code {
        403 => DiagError::Forbidden(message),
        404 if message.contains("DIAG-002") => DiagError::NotFound(message),
        404 | 503 => DiagError::Unavailable(message),
        _ => DiagError::Other(format!("HTTP {code}: {message}")),
    }
}

/// Parse the body of the `packages` item.
///
/// # Errors
///
/// [`DiagError::Other`] when the body is not the expected JSON.
pub fn parse_packages(body: &str) -> Result<Vec<PackageEntry>, DiagError> {
    serde_json::from_str::<PackagesDoc>(body)
        .map(|doc| doc.items)
        .map_err(|e| DiagError::Other(format!("unexpected packages response: {e}")))
}

/// Parse the YAML body of the `state` item.
///
/// # Errors
///
/// [`DiagError::Other`] when the body is not valid YAML.
pub fn parse_state(body: &str) -> Result<Value, DiagError> {
    serde_yaml::from_str::<Value>(body)
        .map_err(|e| DiagError::Other(format!("unexpected state response: {e}")))
}

/// Parse the body of the `children` item.
///
/// # Errors
///
/// [`DiagError::Other`] when the body is not the expected JSON.
pub fn parse_children(body: &str) -> Result<Vec<ChildState>, DiagError> {
    serde_json::from_str(body).map_err(|e| DiagError::Other(format!("unexpected children response: {e}")))
}

/// The `status.conditions` of an instance `state`; empty when absent or malformed.
#[must_use]
pub fn conditions_from_state(state: &Value) -> Vec<InstanceCondition> {
    state
        .pointer("/status/conditions")
        .and_then(|c| serde_json::from_value(c.clone()).ok())
        .unwrap_or_default()
}

/// Client of the diagnostic API, authenticated as the identity of the wrapped kube client.
pub struct DiagClient {
    client: Client,
    anchor_namespace: String,
}

impl std::fmt::Debug for DiagClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagClient")
            .field("anchor_namespace", &self.anchor_namespace)
            .finish_non_exhaustive()
    }
}

impl DiagClient {
    /// `anchor_namespace` addresses the cluster-wide items; use the Vynil namespace.
    #[must_use]
    pub const fn new(client: Client, anchor_namespace: String) -> Self {
        Self {
            client,
            anchor_namespace,
        }
    }

    async fn get_text(&self, path: &str) -> Result<String, DiagError> {
        let request = Request::get(path)
            .body(Vec::new())
            .map_err(|e| DiagError::Other(format!("cannot build the diagnostic request: {e}")))?;
        self.client.request_text(request).await.map_err(|e| match e {
            kube::Error::Api(status) => classify_error(status.code, &status.message),
            other => DiagError::Other(other.to_string()),
        })
    }

    async fn instance_item(
        &self,
        kind: &str,
        namespace: &str,
        name: &str,
        item: Item,
    ) -> Result<String, DiagError> {
        let plural = kind_plural(kind).ok_or_else(|| DiagError::UnknownKind(kind.to_string()))?;
        self.get_text(&item_path(namespace, plural, name, item)?).await
    }

    /// Installed `ServiceInstance` and `SystemInstance` of the cluster (`packages`).
    ///
    /// # Errors
    ///
    /// Any [`DiagError`], notably [`DiagError::Disabled`] when the server disabled the item.
    pub async fn packages(&self) -> Result<Vec<PackageEntry>, DiagError> {
        let path = item_path(
            &self.anchor_namespace,
            "systeminstances",
            ANCHOR_NAME,
            Item::Packages,
        )?;
        parse_packages(&self.get_text(&path).await?)
    }

    /// Scrubbed stored object of an instance (`state`).
    ///
    /// # Errors
    ///
    /// Any [`DiagError`].
    pub async fn state(&self, kind: &str, namespace: &str, name: &str) -> Result<Value, DiagError> {
        parse_state(&self.instance_item(kind, namespace, name, Item::State).await?)
    }

    /// Children of an instance with their live scrubbed object (`children`).
    ///
    /// # Errors
    ///
    /// Any [`DiagError`].
    pub async fn children(
        &self,
        kind: &str,
        namespace: &str,
        name: &str,
    ) -> Result<Vec<ChildState>, DiagError> {
        parse_children(&self.instance_item(kind, namespace, name, Item::Children).await?)
    }

    /// Scrubbed logs of the install job pods (`agentlog`).
    ///
    /// # Errors
    ///
    /// Any [`DiagError`].
    pub async fn agent_log(&self, kind: &str, namespace: &str, name: &str) -> Result<String, DiagError> {
        self.instance_item(kind, namespace, name, Item::AgentLog).await
    }

    /// Scrubbed logs of the children workloads (`childlogs`).
    ///
    /// # Errors
    ///
    /// Any [`DiagError`].
    pub async fn child_logs(&self, kind: &str, namespace: &str, name: &str) -> Result<String, DiagError> {
        self.instance_item(kind, namespace, name, Item::ChildLogs).await
    }

    /// Scrubbed operator log lines attributed to the instance (`operatorlog`).
    ///
    /// # Errors
    ///
    /// Any [`DiagError`].
    pub async fn operator_log(&self, kind: &str, namespace: &str, name: &str) -> Result<String, DiagError> {
        self.instance_item(kind, namespace, name, Item::OperatorLog).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline() -> DiagClient {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let config = kube::Config::new("http://127.0.0.1:1".parse().expect("static uri"));
        DiagClient::new(
            Client::try_from(config).expect("offline kube client"),
            "vynil-system".into(),
        )
    }

    #[test]
    fn item_path_is_built_from_the_plural_kind() {
        assert_eq!(
            item_path("kydah-core", "systeminstances", "reloader", Item::State).expect("path"),
            "/apis/admin.vynil.solidite.fr/v1/namespaces/kydah-core/systeminstances/reloader/state"
        );
    }

    #[test]
    fn item_segments() {
        let all = [
            (Item::Packages, "packages"),
            (Item::State, "state"),
            (Item::Children, "children"),
            (Item::AgentLog, "agentlog"),
            (Item::ChildLogs, "childlogs"),
            (Item::OperatorLog, "operatorlog"),
        ];
        for (item, segment) in all {
            assert_eq!(item.as_str(), segment);
        }
    }

    #[test]
    fn kind_plurals() {
        assert_eq!(kind_plural("tenant"), Some("tenantinstances"));
        assert_eq!(kind_plural("system"), Some("systeminstances"));
        assert_eq!(kind_plural("service"), Some("serviceinstances"));
        assert_eq!(kind_plural("bogus"), None);
    }

    #[test]
    fn invalid_names_never_reach_the_path() {
        for bad in ["", "../x", "a/b", "A", "-a", "a-", "a b", "a?x=1"] {
            assert_eq!(
                item_path(bad, "systeminstances", "n", Item::State),
                Err(DiagError::InvalidName(bad.to_string()))
            );
            assert_eq!(
                item_path("ns", "systeminstances", bad, Item::State),
                Err(DiagError::InvalidName(bad.to_string()))
            );
        }
        assert!(item_path("a.b-c", "systeminstances", "x1", Item::State).is_ok());
    }

    #[test]
    fn http_failures_are_classified() {
        assert!(matches!(
            classify_error(403, "DIAG-001: Authorization denied"),
            DiagError::Forbidden(_)
        ));
        assert!(matches!(
            classify_error(403, "forbidden: User cannot get"),
            DiagError::Forbidden(_)
        ));
        assert!(matches!(
            classify_error(404, "DIAG-002: Instance not found"),
            DiagError::NotFound(_)
        ));
        assert!(matches!(
            classify_error(404, "DIAG-007: Packages endpoint is disabled"),
            DiagError::Disabled(_)
        ));
        assert!(matches!(
            classify_error(503, "DIAG-007: disabled"),
            DiagError::Disabled(_)
        ));
        assert!(matches!(
            classify_error(503, "service unavailable"),
            DiagError::Unavailable(_)
        ));
        assert!(matches!(
            classify_error(404, "the server could not find the requested resource"),
            DiagError::Unavailable(_)
        ));
        assert!(matches!(
            classify_error(500, "DIAG-500: boom"),
            DiagError::Other(_)
        ));
    }

    #[test]
    fn packages_are_parsed_with_optional_tag() {
        let body = r#"{"items":[
            {"kind":"SystemInstance","namespace":"vynil-system","name":"longhorn","package":"longhorn","tag":"1.3.2","ready":false},
            {"kind":"ServiceInstance","namespace":"db","name":"pg","package":"postgresql","tag":null,"ready":true}]}"#;
        let items = parse_packages(body).expect("parse");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].tag.as_deref(), Some("1.3.2"));
        assert!(!items[0].ready);
        assert_eq!(items[1].tag, None);
        assert!(parse_packages("{}").is_err());
        assert!(parse_packages("not json").is_err());
    }

    #[test]
    fn state_yaml_becomes_json_value() {
        let yaml = "apiVersion: vynil.solidite.fr/v1\nkind: ServiceInstance\nspec:\n  package: pg\nstatus:\n  tag: '1.2'\n";
        let v = parse_state(yaml).expect("parse");
        assert_eq!(v["spec"]["package"], "pg");
        assert_eq!(v["status"]["tag"], "1.2");
        assert!(parse_state("a: [").is_err());
    }

    #[test]
    fn children_are_parsed_with_null_state() {
        let body = r#"[{"child":{"apiVersion":"apps/v1","kind":"Deployment","name":"web","namespace":"ns"},"state":{"status":{"replicas":2}}},
                       {"child":{"apiVersion":"v1","kind":"Service","name":"web"},"state":null}]"#;
        let children = parse_children(body).expect("parse");
        assert_eq!(children.len(), 2);
        assert_eq!(children[0].child.kind, "Deployment");
        assert_eq!(
            children[0].state.as_ref().expect("state")["status"]["replicas"],
            2
        );
        assert_eq!(children[1].child.namespace, None);
        assert_eq!(children[1].state, None);
        assert!(parse_children("{}").is_err());
    }

    #[test]
    fn conditions_come_from_the_status() {
        let state = serde_json::json!({"status": {"conditions": [
            {"lastTransitionTime": null, "message": "", "type": "Ready", "status": "True", "generation": 1}]}});
        assert_eq!(conditions_from_state(&state).len(), 1);
        assert_eq!(conditions_from_state(&serde_json::json!({})).len(), 0);
        assert_eq!(
            conditions_from_state(&serde_json::json!({"status": {"conditions": "x"}})).len(),
            0
        );
    }

    #[tokio::test]
    async fn unknown_kind_is_rejected_before_any_call() {
        let err = offline().state("bogus", "ns", "n").await.expect_err("rejected");
        assert_eq!(err, DiagError::UnknownKind("bogus".into()));
    }

    #[tokio::test]
    async fn invalid_name_is_rejected_before_any_call() {
        let err = offline()
            .agent_log("tenant", "ns", "../x")
            .await
            .expect_err("rejected");
        assert!(matches!(err, DiagError::InvalidName(_)), "{err}");
    }

    #[tokio::test]
    async fn transport_failure_is_other() {
        let err = offline().packages().await.expect_err("offline");
        assert!(matches!(err, DiagError::Other(_)), "{err}");
    }
}
