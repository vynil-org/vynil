use anyhow::{Result, bail};
use clap::Parser;

/// Public URL used when `--public-url` / `MCP_PUBLIC_URL` is not configured.
/// Kept in sync with `mcp::oauth_metadata`'s `resource` default.
pub const DEFAULT_PUBLIC_URL: &str = "http://localhost:3000";

/// Absolute URL of the RFC 9728 protected-resource metadata document.
///
/// Derived from the configured public URL (or the localhost default when unset).
/// Any trailing slash on `public_url` is trimmed so the result is well-formed.
#[must_use]
pub fn oauth_metadata_url(public_url: Option<&str>) -> String {
    let base = public_url.unwrap_or(DEFAULT_PUBLIC_URL).trim_end_matches('/');
    format!("{base}/.well-known/oauth-protected-resource")
}

#[derive(Parser, Clone)]
#[command(
    name = "vynil-mcp",
    about = "MCP HTTP Streamable server — OAuth2/OIDC secured"
)]
pub struct Config {
    /// Listen address
    #[arg(long, default_value = "0.0.0.0:3000", env = "MCP_LISTEN")]
    pub listen: String,

    /// TLS certificate file (PEM) — omit for plain HTTP (use a reverse proxy in prod)
    #[arg(long, env = "MCP_TLS_CERT")]
    pub tls_cert: Option<String>,

    /// TLS key file (PEM)
    #[arg(long, env = "MCP_TLS_KEY")]
    pub tls_key: Option<String>,

    /// OIDC issuer URL (e.g. <https://auth.example.com/application/o/my-mcp>/)
    #[arg(long, env = "OIDC_ISSUER")]
    pub oidc_issuer: Option<String>,

    /// OIDC audience — `client_id` registered in Authentik
    #[arg(long, env = "OIDC_AUDIENCE")]
    pub oidc_audience: Option<String>,

    /// Groups with full access (comma-separated)
    #[arg(long, default_value = "kubernetes-admin", env = "AUTH_GROUPS_ADMIN")]
    pub auth_groups_admin: String,

    /// Groups with read-only access (comma-separated)
    #[arg(
        long,
        default_value = "kubernetes-view,kubernetes-edit",
        env = "AUTH_GROUPS_READ"
    )]
    pub auth_groups_read: String,

    /// Disable authentication — development only, refuses to start without explicit flag
    #[arg(long, env = "NO_AUTH")]
    pub no_auth: bool,

    /// Public URL of this server (used in OAuth protected resource metadata)
    #[arg(long, env = "MCP_PUBLIC_URL")]
    pub public_url: Option<String>,

    /// Path to a PEM CA certificate to trust for OIDC/JWKS requests (self-signed or private CA)
    #[arg(long, env = "OIDC_CA_CERT")]
    pub oidc_ca_cert: Option<String>,

    /// Address for the internal metrics server exposing GET /metrics (Prometheus format).
    /// Intentionally separate from the MCP port so it is never reachable from the internet.
    /// Defaults to `0.0.0.0:9090`; the metrics server cannot be disabled.
    #[arg(long, default_value = "0.0.0.0:9090", env = "METRICS_LISTEN")]
    pub metrics_listen: String,

    /// OTLP gRPC endpoint for OpenTelemetry trace export (e.g. <http://alloy:4317>).
    /// When unset, `OTel` tracing is disabled. Failures to reach the collector at startup
    /// are non-fatal — spans are silently dropped until the collector recovers.
    #[arg(long, env = "OTEL_EXPORTER_OTLP_ENDPOINT")]
    pub otel_endpoint: Option<String>,

    /// Static bearer token for demo/testing — bypasses OIDC entirely.
    /// Grants Admin access. NOT for production use.
    #[arg(long, env = "STATIC_TOKEN")]
    pub static_token: Option<String>,

    /// Namespace where the Vynil operator runs (where install jobs are created).
    #[arg(long, default_value = "vynil-system", env = "VYNIL_NAMESPACE")]
    pub vynil_namespace: String,

    // ── Self-signed JWT mode (cert-manager) ──────────────────────────────────
    /// Enable the cert-manager self-signed JWT auth mode. Mints two role tokens
    /// (Admin, Read) signed with the ECDSA key in `--local-jwt-signing-secret` and
    /// publishes them as Secrets. See docs/features/cert-manager-jwt.md.
    #[arg(long, env = "LOCAL_JWT")]
    pub local_jwt: bool,

    /// Name of the cert-manager TLS Secret holding the ECDSA keypair (`tls.key`/`tls.crt`).
    #[arg(long, env = "LOCAL_JWT_SIGNING_SECRET")]
    pub local_jwt_signing_secret: Option<String>,

    /// Issuer claimed in minted tokens and required at validation.
    #[arg(long, default_value = "vynil-mcp", env = "LOCAL_JWT_ISSUER")]
    pub local_jwt_issuer: String,

    /// Audience claimed in minted tokens and required at validation.
    #[arg(long, default_value = "vynil-mcp", env = "LOCAL_JWT_AUDIENCE")]
    pub local_jwt_audience: String,

    /// TTL of minted tokens, in seconds. Default 90 days (aligned with a long-lived cert).
    #[arg(long, default_value_t = 7_776_000, env = "LOCAL_JWT_TTL_SECS")]
    pub local_jwt_ttl_secs: u64,

    /// Name of the Secret receiving the Admin role token.
    #[arg(long, default_value = "vynil-mcp-token-admin", env = "LOCAL_JWT_SECRET_ADMIN")]
    pub local_jwt_secret_admin: String,

    /// Name of the Secret receiving the Read-only role token.
    #[arg(long, default_value = "vynil-mcp-token-read", env = "LOCAL_JWT_SECRET_READ")]
    pub local_jwt_secret_read: String,

    /// Namespace where this MCP runs — Secrets are read/written here.
    /// Inject via the downward API (`POD_NAMESPACE`). Required when `--local-jwt` is set.
    #[arg(long, env = "POD_NAMESPACE")]
    pub mcp_namespace: Option<String>,
}

/// Split a comma-separated group list, trimming and dropping empty elements.
fn split_groups(raw: &str) -> Vec<&str> {
    raw.split(',').map(str::trim).filter(|g| !g.is_empty()).collect()
}

/// Secrets (`static_token`, `local_jwt_signing_secret`) are masked.
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = |o: &Option<String>| o.as_ref().map(|_| "<redacted>");
        f.debug_struct("Config")
            .field("listen", &self.listen)
            .field("tls_cert", &self.tls_cert)
            .field("tls_key", &self.tls_key)
            .field("oidc_issuer", &self.oidc_issuer)
            .field("oidc_audience", &self.oidc_audience)
            .field("auth_groups_admin", &self.auth_groups_admin)
            .field("auth_groups_read", &self.auth_groups_read)
            .field("no_auth", &self.no_auth)
            .field("public_url", &self.public_url)
            .field("oidc_ca_cert", &self.oidc_ca_cert)
            .field("metrics_listen", &self.metrics_listen)
            .field("otel_endpoint", &self.otel_endpoint)
            .field("static_token", &mask(&self.static_token))
            .field("vynil_namespace", &self.vynil_namespace)
            .field("local_jwt", &self.local_jwt)
            .field("local_jwt_signing_secret", &mask(&self.local_jwt_signing_secret))
            .field("local_jwt_issuer", &self.local_jwt_issuer)
            .field("local_jwt_audience", &self.local_jwt_audience)
            .field("local_jwt_ttl_secs", &self.local_jwt_ttl_secs)
            .field("local_jwt_secret_admin", &self.local_jwt_secret_admin)
            .field("local_jwt_secret_read", &self.local_jwt_secret_read)
            .field("mcp_namespace", &self.mcp_namespace)
            .finish()
    }
}

impl Config {
    /// Parse CLI/env and validate the resulting configuration.
    ///
    /// # Errors
    /// Returns an error when the configuration is invalid (see [`Config::validate`]).
    pub fn parse_and_validate() -> Result<Self> {
        let config = Self::parse();
        config.validate()?;
        Ok(config)
    }

    /// Check the configuration is coherent (auth mode, OIDC settings, local JWT).
    ///
    /// # Errors
    /// Returns an error when a required setting is missing or inconsistent.
    pub fn validate(&self) -> Result<()> {
        if self.no_auth {
            tracing::warn!("Authentication disabled (--no-auth). Development use only!");
            return Ok(());
        }
        if self.static_token.is_some() {
            tracing::warn!("STATIC_TOKEN is set — this bypasses OIDC, not for production");
            return Ok(());
        }
        if self.local_jwt {
            if self.local_jwt_signing_secret.is_none() {
                bail!(
                    "VMP-101: --local-jwt requires --local-jwt-signing-secret (or LOCAL_JWT_SIGNING_SECRET)"
                );
            }
            if self.mcp_namespace.is_none() {
                bail!(
                    "VMP-102: --local-jwt requires --mcp-namespace (or POD_NAMESPACE via the downward API)"
                );
            }
            return Ok(());
        }
        if self.oidc_issuer.is_none() {
            bail!("--oidc-issuer (or OIDC_ISSUER) is required. Use --no-auth or STATIC_TOKEN for local dev.");
        }
        if self.oidc_audience.is_none() {
            bail!(
                "--oidc-audience (or OIDC_AUDIENCE) is required. Use --no-auth or STATIC_TOKEN for local dev."
            );
        }
        Ok(())
    }

    #[must_use]
    pub fn admin_groups(&self) -> Vec<&str> {
        split_groups(&self.auth_groups_admin)
    }

    #[must_use]
    pub fn read_groups(&self) -> Vec<&str> {
        split_groups(&self.auth_groups_read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config {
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
            local_jwt: false,
            local_jwt_signing_secret: None,
            local_jwt_issuer: "vynil-mcp".into(),
            local_jwt_audience: "vynil-mcp".into(),
            local_jwt_ttl_secs: 7_776_000,
            local_jwt_secret_admin: "vynil-mcp-token-admin".into(),
            local_jwt_secret_read: "vynil-mcp-token-read".into(),
            mcp_namespace: None,
        }
    }

    #[test]
    fn admin_groups_single() {
        assert_eq!(base().admin_groups(), vec!["kubernetes-admin"]);
    }

    #[test]
    fn read_groups_multiple() {
        assert_eq!(base().read_groups(), vec!["kubernetes-view", "kubernetes-edit"]);
    }

    #[test]
    fn empty_groups_are_filtered() {
        let mut c = base();
        c.auth_groups_admin = String::new();
        c.auth_groups_read = " , ,a,, ".into();
        assert_eq!(c.admin_groups(), Vec::<&str>::new());
        assert_eq!(c.read_groups(), vec!["a"]);
    }

    #[test]
    fn debug_masks_secrets() {
        let mut c = base();
        c.static_token = Some("s3cret-token".into());
        c.local_jwt_signing_secret = Some("s3cret-sign".into());
        let d = format!("{c:?}");
        assert!(!d.contains("s3cret-token") && !d.contains("s3cret-sign"));
        assert!(d.contains("redacted"));
    }

    #[test]
    fn groups_trimmed() {
        let mut c = base();
        c.auth_groups_read = " group-a , group-b ".into();
        assert_eq!(c.read_groups(), vec!["group-a", "group-b"]);
    }

    #[test]
    fn validate_no_auth_skips_oidc_check() {
        let mut c = base();
        c.no_auth = true;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn validate_requires_issuer() {
        let mut c = base();
        c.oidc_audience = Some("aud".into());
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_requires_audience() {
        let mut c = base();
        c.oidc_issuer = Some("https://example.com".into());
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_passes_with_both_oidc_params() {
        let mut c = base();
        c.oidc_issuer = Some("https://example.com".into());
        c.oidc_audience = Some("my-client".into());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn validate_static_token_skips_oidc_check() {
        let mut c = base();
        c.static_token = Some("demo-token".into());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn validate_fails_without_oidc_and_without_static_token() {
        let c = base(); // no_auth=false, no static_token, no oidc
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_local_jwt_requires_signing_secret() {
        let mut c = base();
        c.local_jwt = true;
        c.mcp_namespace = Some("mcp".into());
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_local_jwt_requires_namespace() {
        let mut c = base();
        c.local_jwt = true;
        c.local_jwt_signing_secret = Some("vynil-mcp-signing".into());
        assert!(c.validate().is_err());
    }

    #[test]
    fn validate_local_jwt_ok_with_secret_and_namespace() {
        let mut c = base();
        c.local_jwt = true;
        c.local_jwt_signing_secret = Some("vynil-mcp-signing".into());
        c.mcp_namespace = Some("mcp".into());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn oauth_metadata_url_uses_default_when_none() {
        assert_eq!(
            oauth_metadata_url(None),
            "http://localhost:3000/.well-known/oauth-protected-resource"
        );
    }

    #[test]
    fn oauth_metadata_url_uses_public_url() {
        assert_eq!(
            oauth_metadata_url(Some("https://mcp.example.com")),
            "https://mcp.example.com/.well-known/oauth-protected-resource"
        );
    }

    #[test]
    fn oauth_metadata_url_trims_trailing_slash() {
        assert_eq!(
            oauth_metadata_url(Some("https://mcp.example.com/")),
            "https://mcp.example.com/.well-known/oauth-protected-resource"
        );
    }
}
