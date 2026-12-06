use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    Json,
    extract::{Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{
    Algorithm, DecodingKey, Validation, decode, decode_header,
    jwk::{AlgorithmParameters, JwkSet},
};
use serde::Deserialize;
use tokio::sync::RwLock;

use crate::{AppState, config::Config};

const JWKS_CACHE_TTL: Duration = Duration::from_secs(3600);

// ── OIDC / JWKS ─────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct OidcDiscovery {
    jwks_uri: String,
}

struct JwksCache {
    jwks: JwkSet,
    jwks_uri: String,
    fetched_at: Instant,
}

pub struct AuthState {
    config: Arc<Config>,
    cache: RwLock<Option<JwksCache>>,
    http: reqwest::Client,
    /// Decoding key for the cert-manager self-signed JWT mode, set at startup once the
    /// signing certificate has been read. `None` until then / when the mode is disabled.
    local_jwt_key: RwLock<Option<DecodingKey>>,
}

impl std::fmt::Debug for AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthState")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AuthState {
    /// Build the auth state, including the HTTP client used for JWKS discovery.
    ///
    /// # Errors
    /// Returns an error when the OIDC CA certificate cannot be read or parsed, or when the
    /// HTTP client cannot be built.
    pub fn new(config: Arc<Config>) -> Result<Self> {
        let http = Self::build_http_client(&config).context("failed to build HTTP client for JWKS")?;
        Ok(Self {
            config,
            cache: RwLock::new(None),
            http,
            local_jwt_key: RwLock::new(None),
        })
    }

    /// Install the public key used to validate self-signed JWTs, extracted from the
    /// cert-manager certificate PEM (`tls.crt`). Called once at startup.
    ///
    /// # Errors
    /// Returns an error when the certificate PEM does not yield a valid EC public key.
    pub async fn set_local_jwt_cert(&self, tls_crt_pem: &[u8]) -> Result<()> {
        let key = DecodingKey::from_ec_pem(tls_crt_pem)
            .context("VMP-120: building decoding key from signing certificate (tls.crt)")?;
        let mut guard = self.local_jwt_key.write().await;
        *guard = Some(key);
        drop(guard);
        Ok(())
    }

    /// Validate a self-signed (cert-manager) token: ES256, issuer/audience from config, exp.
    ///
    /// # Errors
    /// Returns `AuthError::InvalidToken` when no key is installed or the token is invalid.
    pub async fn validate_local_token(&self, token: &str) -> Result<Claims, AuthError> {
        let guard = self.local_jwt_key.read().await;
        let key = guard.as_ref().ok_or(AuthError::InvalidToken)?;

        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_issuer(&[self.config.local_jwt_issuer.as_str()]);
        validation.set_audience(&[self.config.local_jwt_audience.as_str()]);

        let decoded = decode::<Claims>(token, key, &validation);
        drop(guard);
        let data = decoded.map_err(|e| {
            tracing::debug!("local JWT validation failed: {e}");
            AuthError::InvalidToken
        })?;

        Ok(data.claims)
    }

    fn build_http_client(config: &Config) -> anyhow::Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder();
        if let Some(ca_path) = &config.oidc_ca_cert {
            let pem = std::fs::read(ca_path).with_context(|| format!("reading OIDC CA cert: {ca_path}"))?;
            let cert = reqwest::Certificate::from_pem(&pem).context("parsing OIDC CA cert")?;
            builder = builder.add_root_certificate(cert);
        }
        Ok(builder.build()?)
    }

    async fn get_jwks_uri(&self) -> Result<String> {
        let issuer = self
            .config
            .oidc_issuer
            .as_ref()
            .context("OIDC issuer is not configured")?;
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let resp: OidcDiscovery = self
            .http
            .get(&url)
            .send()
            .await
            .context("OIDC discovery request failed")?
            .error_for_status()
            .context("OIDC discovery returned error status")?
            .json()
            .await
            .context("OIDC discovery parse failed")?;
        Ok(resp.jwks_uri)
    }

    async fn refresh_jwks(&self) -> Result<()> {
        let cached_uri = self.cache.read().await.as_ref().map(|c| c.jwks_uri.clone());

        let jwks_uri = match cached_uri {
            Some(uri) => uri,
            None => self.get_jwks_uri().await?,
        };

        let jwks: JwkSet = self
            .http
            .get(&jwks_uri)
            .send()
            .await
            .context("JWKS fetch failed")?
            .error_for_status()
            .context("JWKS returned error status")?
            .json()
            .await
            .context("JWKS parse failed")?;

        *self.cache.write().await = Some(JwksCache {
            jwks,
            jwks_uri,
            fetched_at: Instant::now(),
        });

        Ok(())
    }

    async fn ensure_jwks(&self) -> Result<()> {
        let needs_refresh = self
            .cache
            .read()
            .await
            .as_ref()
            .is_none_or(|c| c.fetched_at.elapsed() > JWKS_CACHE_TTL);

        if needs_refresh {
            self.refresh_jwks().await?;
        }
        Ok(())
    }

    /// Validate an OIDC (RS256) token against the cached JWKS.
    ///
    /// # Errors
    /// Returns an `AuthError` when the token is malformed, the JWKS cannot be fetched,
    /// the signing key is unknown or unsupported, or validation fails.
    pub async fn validate_token(&self, token: &str) -> Result<Claims, AuthError> {
        let header = decode_header(token).map_err(|_| AuthError::InvalidToken)?;
        let kid = header.kid.ok_or(AuthError::InvalidToken)?;

        self.ensure_jwks().await.map_err(|e| {
            tracing::error!("JWKS refresh failed: {e}");
            AuthError::JwksFetchFailed
        })?;

        let cache = self.cache.read().await;
        let jwk = cache
            .as_ref()
            .ok_or(AuthError::JwksFetchFailed)?
            .jwks
            .find(&kid)
            .cloned();
        drop(cache);
        let jwk = jwk.ok_or(AuthError::KeyNotFound)?;

        let decoding_key = match &jwk.algorithm {
            AlgorithmParameters::RSA(rsa) => {
                DecodingKey::from_rsa_components(&rsa.n, &rsa.e).map_err(|_| AuthError::InvalidToken)?
            }
            _ => return Err(AuthError::UnsupportedAlgorithm),
        };

        let audience = self.config.oidc_audience.as_deref().unwrap_or("");
        let issuer = self.config.oidc_issuer.as_deref().unwrap_or("");

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_audience(&[audience]);
        validation.set_issuer(&[issuer]);

        let data = decode::<Claims>(token, &decoding_key, &validation).map_err(|e| {
            tracing::debug!("JWT validation failed: {e}");
            AuthError::InvalidToken
        })?;

        Ok(data.claims)
    }

    /// Map token groups to an access level.
    ///
    /// # Errors
    /// Returns `AuthError::InsufficientPermissions` when no group matches.
    pub fn check_access(&self, claims: &Claims) -> Result<AccessLevel, AuthError> {
        let groups = claims.groups.as_deref().unwrap_or(&[]);
        let admins = self.config.admin_groups();
        let readers = self.config.read_groups();

        let groups: Vec<&str> = groups
            .iter()
            .map(|g| g.trim())
            .filter(|g| !g.is_empty())
            .collect();
        if groups.iter().any(|g| admins.iter().any(|a| a == g)) {
            return Ok(AccessLevel::Admin);
        }
        if groups.iter().any(|g| readers.iter().any(|r| r == g)) {
            return Ok(AccessLevel::Read);
        }
        Err(AuthError::InsufficientPermissions)
    }
}

/// Constant-time equality (length compared first, then cumulative XOR).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ── Claims ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Clone)]
pub struct Claims {
    pub sub: String,
    pub groups: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessLevel {
    Admin,
    Read,
}

/// Injected by the auth middleware into request extensions.
/// Fields are read by tool handlers in derived projects.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AuthInfo {
    pub subject: String,
    pub access: AccessLevel,
}

// ── Error ────────────────────────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing or malformed Authorization header")]
    MissingToken,
    #[error("invalid or expired token")]
    InvalidToken,
    #[error("could not fetch JWKS from identity provider")]
    JwksFetchFailed,
    #[error("signing key not found in JWKS")]
    KeyNotFound,
    #[error("unsupported signing algorithm (RS256 required)")]
    UnsupportedAlgorithm,
    #[error("insufficient permissions — check your group membership")]
    InsufficientPermissions,
}

impl AuthError {
    /// Build the HTTP response, emitting an RFC 9728-conformant absolute
    /// `resource_metadata` URI in `WWW-Authenticate` for 401s. `public_url` is the
    /// operator-configured public URL (`None` → localhost default).
    fn into_response_with_metadata(self, public_url: Option<&str>) -> Response {
        let (status, error_code) = match &self {
            Self::InsufficientPermissions => (StatusCode::FORBIDDEN, "insufficient_scope"),
            _ => (StatusCode::UNAUTHORIZED, "invalid_token"),
        };

        let mut resp = (
            status,
            Json(serde_json::json!({
                "error": error_code,
                "error_description": self.to_string(),
            })),
        )
            .into_response();

        if status == StatusCode::UNAUTHORIZED {
            let metadata_url = crate::config::oauth_metadata_url(public_url);
            let value = format!(r#"Bearer error="invalid_token", resource_metadata="{metadata_url}""#);
            // Invariant VMP-130: a configured public_url yields a valid header value.
            if let Ok(header) = axum::http::HeaderValue::from_str(&value) {
                resp.headers_mut()
                    .insert(axum::http::header::WWW_AUTHENTICATE, header);
            }
        }

        resp
    }
}

impl IntoResponse for AuthError {
    fn into_response(self) -> Response {
        self.into_response_with_metadata(None)
    }
}

// ── Middleware ────────────────────────────────────────────────────────────────

pub async fn require_auth(State(state): State<AppState>, req: Request, next: Next) -> Response {
    match authenticate(&state, req, next).await {
        Ok(resp) => resp,
        Err(err) => err.into_response_with_metadata(state.config.public_url.as_deref()),
    }
}

async fn authenticate(state: &AppState, mut req: Request, next: Next) -> Result<Response, AuthError> {
    if state.config.no_auth {
        req.extensions_mut().insert(AuthInfo {
            subject: "dev-no-auth".into(),
            access: AccessLevel::Admin,
        });
        return Ok(next.run(req).await);
    }

    // Static token auth (demo/dev bypass — not for production)
    if let Some(ref expected) = state.config.static_token {
        let token = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| {
                metrics::counter!("mcp_auth_errors_total", "reason" => "missing_token").increment(1);
                AuthError::MissingToken
            })?;
        if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
            req.extensions_mut().insert(AuthInfo {
                subject: "static-token".into(),
                access: AccessLevel::Admin,
            });
            return Ok(next.run(req).await);
        }
        metrics::counter!("mcp_auth_errors_total", "reason" => "invalid_token").increment(1);
        return Err(AuthError::InvalidToken);
    }

    // Self-signed JWT mode (cert-manager). Mutually exclusive with OIDC in practice.
    if state.config.local_jwt {
        let token = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| {
                metrics::counter!("mcp_auth_errors_total", "reason" => "missing_token").increment(1);
                AuthError::MissingToken
            })?;

        let claims = state.auth.validate_local_token(token).await.inspect_err(|_| {
            metrics::counter!("mcp_auth_errors_total", "reason" => "invalid_token").increment(1);
        })?;

        let access = state.auth.check_access(&claims).inspect_err(|_| {
            metrics::counter!("mcp_auth_errors_total", "reason" => "insufficient_permissions").increment(1);
        })?;

        req.extensions_mut().insert(AuthInfo {
            subject: claims.sub,
            access,
        });

        return Ok(next.run(req).await);
    }

    let token = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| {
            metrics::counter!("mcp_auth_errors_total", "reason" => "missing_token").increment(1);
            AuthError::MissingToken
        })?;

    let claims = state.auth.validate_token(token).await.inspect_err(|e| {
        let reason = match e {
            AuthError::InvalidToken => "invalid_token",
            AuthError::JwksFetchFailed => "jwks_fetch_failed",
            AuthError::KeyNotFound => "key_not_found",
            AuthError::UnsupportedAlgorithm => "unsupported_algorithm",
            _ => "unknown",
        };
        metrics::counter!("mcp_auth_errors_total", "reason" => reason).increment(1);
    })?;

    let access = state.auth.check_access(&claims).inspect_err(|_| {
        metrics::counter!("mcp_auth_errors_total", "reason" => "insufficient_permissions").increment(1);
    })?;

    req.extensions_mut().insert(AuthInfo {
        subject: claims.sub,
        access,
    });

    Ok(next.run(req).await)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;

    fn make_auth(admin: &str, read: &str) -> AuthState {
        let config = Arc::new(Config {
            listen: "0.0.0.0:3000".into(),
            tls_cert: None,
            tls_key: None,
            oidc_issuer: None,
            oidc_audience: None,
            auth_groups_admin: admin.into(),
            auth_groups_read: read.into(),
            no_auth: false,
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
        AuthState::new(config).expect("auth state")
    }

    fn claims(groups: &[&str]) -> Claims {
        Claims {
            sub: "user@example.com".into(),
            groups: Some(groups.iter().map(std::string::ToString::to_string).collect()),
        }
    }

    #[test]
    fn empty_configured_group_never_matches() {
        let auth = make_auth("", " ");
        assert!(matches!(
            auth.check_access(&claims(&[""])),
            Err(AuthError::InsufficientPermissions)
        ));
        assert!(matches!(
            auth.check_access(&claims(&["  "])),
            Err(AuthError::InsufficientPermissions)
        ));
    }

    #[test]
    fn insufficient_permissions_message_is_neutral() {
        assert!(
            !AuthError::InsufficientPermissions
                .to_string()
                .contains("Authentik")
        );
    }

    #[test]
    fn constant_time_eq_compares_exactly() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn admin_group_grants_admin_access() {
        let auth = make_auth("kubernetes-admin", "kubernetes-view");
        assert_eq!(
            auth.check_access(&claims(&["kubernetes-admin"])).unwrap(),
            AccessLevel::Admin
        );
    }

    #[test]
    fn read_group_grants_read_access() {
        let auth = make_auth("kubernetes-admin", "kubernetes-view");
        assert_eq!(
            auth.check_access(&claims(&["kubernetes-view"])).unwrap(),
            AccessLevel::Read
        );
    }

    #[test]
    fn admin_takes_precedence_over_read() {
        let auth = make_auth("kubernetes-admin", "kubernetes-view");
        assert_eq!(
            auth.check_access(&claims(&["kubernetes-admin", "kubernetes-view"]))
                .unwrap(),
            AccessLevel::Admin
        );
    }

    #[test]
    fn unknown_group_is_denied() {
        let auth = make_auth("kubernetes-admin", "kubernetes-view");
        assert!(matches!(
            auth.check_access(&claims(&["some-other-group"])),
            Err(AuthError::InsufficientPermissions)
        ));
    }

    #[test]
    fn no_groups_claim_is_denied() {
        let auth = make_auth("kubernetes-admin", "kubernetes-view");
        let c = Claims {
            sub: "user".into(),
            groups: None,
        };
        assert!(matches!(
            auth.check_access(&c),
            Err(AuthError::InsufficientPermissions)
        ));
    }

    #[test]
    fn missing_token_returns_401_with_www_authenticate() {
        let resp = AuthError::MissingToken.into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().contains_key(axum::http::header::WWW_AUTHENTICATE));
    }

    #[test]
    fn invalid_token_returns_401_with_www_authenticate() {
        let resp = AuthError::InvalidToken.into_response();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(resp.headers().contains_key(axum::http::header::WWW_AUTHENTICATE));
    }

    #[test]
    fn insufficient_permissions_returns_403_without_www_authenticate() {
        let resp = AuthError::InsufficientPermissions.into_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(!resp.headers().contains_key(axum::http::header::WWW_AUTHENTICATE));
    }

    #[test]
    fn multi_group_config_all_read_groups_accepted() {
        let auth = make_auth("kubernetes-admin", "kubernetes-view,kubernetes-edit");
        assert_eq!(
            auth.check_access(&claims(&["kubernetes-edit"])).unwrap(),
            AccessLevel::Read
        );
        assert_eq!(
            auth.check_access(&claims(&["kubernetes-view"])).unwrap(),
            AccessLevel::Read
        );
    }

    #[test]
    fn www_authenticate_uses_absolute_resource_metadata_uri() {
        let resp = AuthError::InvalidToken.into_response_with_metadata(Some("https://mcp.example.com"));
        let header = resp
            .headers()
            .get(axum::http::header::WWW_AUTHENTICATE)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            header,
            r#"Bearer error="invalid_token", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#
        );
    }

    #[test]
    fn www_authenticate_defaults_to_localhost_absolute_uri() {
        let resp = AuthError::MissingToken.into_response_with_metadata(None);
        let header = resp
            .headers()
            .get(axum::http::header::WWW_AUTHENTICATE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            header
                .contains("resource_metadata=\"http://localhost:3000/.well-known/oauth-protected-resource\"")
        );
    }
}
