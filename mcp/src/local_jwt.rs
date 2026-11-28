//! Self-signed JWT authentication mode (cert-manager).
//!
//! Intermediate auth between `static_token` and full OIDC. An ECDSA (P-256) keypair
//! managed by cert-manager — stored in a TLS Secret (`tls.key` / `tls.crt`) — is used to
//! mint two role tokens (Admin, Read-Only) signed in ES256. The tokens are published into
//! two Secrets of the MCP namespace; Kubernetes RBAC on those Secrets governs who can read
//! which token. Incoming Bearer tokens are validated against the certificate public key.
//!
//! See `docs/features/cert-manager-jwt.md`.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use k8s_openapi::{ByteString, api::core::v1::Secret, apimachinery::pkg::apis::meta::v1::ObjectMeta};
use kube::{
    Api, Client,
    api::{Patch, PatchParams},
};
use serde::Serialize;

use crate::{auth::AuthState, config::Config};

/// Field server-side-apply uses as the field manager.
const FIELD_MANAGER: &str = "vynil-mcp";

/// Claims minted into a role token. Validation only reads `sub`/`groups`
/// (see [`crate::auth::Claims`]); `iss`/`aud`/`exp` are validated as registered claims.
#[derive(Serialize)]
struct MintClaims<'a> {
    sub: &'a str,
    iss: &'a str,
    aud: &'a str,
    groups: Vec<&'a str>,
    iat: i64,
    exp: i64,
}

/// Mint an ES256 JWT for a role.
///
/// `tls_key_pem` is the PKCS#8 EC private key from the cert-manager Secret (`tls.key`).
/// `role_group` is injected as the sole entry of the `groups` claim so the existing
/// `AuthState::check_access` maps it to an access level.
///
/// # Errors
/// Returns an error when the TTL does not fit a timestamp or signing fails.
pub fn mint_role_token(
    tls_key_pem: &[u8],
    role_group: &str,
    subject: &str,
    issuer: &str,
    audience: &str,
    ttl_secs: u64,
) -> Result<String> {
    let now = chrono::Utc::now().timestamp();
    let ttl = i64::try_from(ttl_secs).context("VMP-111: token TTL out of range")?;
    let exp = now.checked_add(ttl).context("VMP-111: token expiry overflow")?;
    mint_with_exp(tls_key_pem, role_group, subject, issuer, audience, now, exp)
}

/// Inner minter with explicit `iat`/`exp` — exists so expiry can be tested deterministically.
fn mint_with_exp(
    tls_key_pem: &[u8],
    role_group: &str,
    subject: &str,
    issuer: &str,
    audience: &str,
    iat: i64,
    exp: i64,
) -> Result<String> {
    let encoding = EncodingKey::from_ec_pem(tls_key_pem)
        .context("VMP-110: parsing ECDSA private key (tls.key) for token signing")?;

    let claims = MintClaims {
        sub: subject,
        iss: issuer,
        aud: audience,
        groups: vec![role_group],
        iat,
        exp,
    };

    let header = Header::new(Algorithm::ES256);
    encode(&header, &claims, &encoding).context("VMP-111: signing ES256 role token")
}

/// Read the cert-manager TLS Secret and return `(tls.key, tls.crt)` PEM bytes.
///
/// # Errors
/// Returns an error when the Secret cannot be read or lacks `tls.key` / `tls.crt`.
pub async fn read_signing_material(
    client: &Client,
    namespace: &str,
    secret_name: &str,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);
    let secret = api
        .get(secret_name)
        .await
        .with_context(|| format!("VMP-112: reading signing Secret {namespace}/{secret_name}"))?;

    let data = secret
        .data
        .context("VMP-113: signing Secret has no data section")?;

    let key = data
        .get("tls.key")
        .context("VMP-114: signing Secret missing tls.key")?
        .0
        .clone();
    let crt = data
        .get("tls.crt")
        .context("VMP-115: signing Secret missing tls.crt")?
        .0
        .clone();

    Ok((key, crt))
}

/// Create or update (server-side apply) a Secret holding a minted token under key `token`.
///
/// # Errors
/// Returns an error when the server-side apply fails.
pub async fn write_token_secret(
    client: &Client,
    namespace: &str,
    secret_name: &str,
    token: &str,
) -> Result<()> {
    let api: Api<Secret> = Api::namespaced(client.clone(), namespace);

    let mut data = BTreeMap::new();
    data.insert("token".to_string(), ByteString(token.as_bytes().to_vec()));

    let secret = Secret {
        metadata: ObjectMeta {
            name: Some(secret_name.to_string()),
            namespace: Some(namespace.to_string()),
            ..Default::default()
        },
        type_: Some("Opaque".to_string()),
        data: Some(data),
        ..Default::default()
    };

    api.patch(
        secret_name,
        &PatchParams::apply(FIELD_MANAGER).force(),
        &Patch::Apply(&secret),
    )
    .await
    .with_context(|| format!("VMP-116: writing token Secret {namespace}/{secret_name}"))?;

    Ok(())
}

/// Startup orchestration for the cert-manager JWT mode: read the signing keypair, mint the
/// Admin and Read role tokens, publish them as Secrets, and install the validation key.
///
/// # Errors
/// Returns an error when the namespace is unset, the signing material cannot be read,
/// tokens cannot be minted or published, or the validation key cannot be installed.
pub async fn bootstrap(client: &Client, config: &Config, auth: &AuthState) -> Result<()> {
    let ns = config
        .mcp_namespace
        .as_deref()
        .context("VMP-117: --local-jwt enabled but mcp namespace is unset")?;
    let signing_secret = config
        .local_jwt_signing_secret
        .as_deref()
        .context("VMP-118: --local-jwt enabled but signing secret is unset")?;

    let (key_pem, crt_pem) = read_signing_material(client, ns, signing_secret).await?;

    let admin_group = config
        .admin_groups()
        .into_iter()
        .next()
        .context("VMP-119: no admin group configured for minting")?;
    let read_group = config
        .read_groups()
        .into_iter()
        .next()
        .context("VMP-119: no read group configured for minting")?;

    let admin_token = mint_role_token(
        &key_pem,
        admin_group,
        "vynil-mcp-admin",
        &config.local_jwt_issuer,
        &config.local_jwt_audience,
        config.local_jwt_ttl_secs,
    )?;
    let read_token = mint_role_token(
        &key_pem,
        read_group,
        "vynil-mcp-read",
        &config.local_jwt_issuer,
        &config.local_jwt_audience,
        config.local_jwt_ttl_secs,
    )?;

    write_token_secret(client, ns, &config.local_jwt_secret_admin, &admin_token).await?;
    write_token_secret(client, ns, &config.local_jwt_secret_read, &read_token).await?;

    auth.set_local_jwt_cert(&crt_pem).await?;

    tracing::info!(
        namespace = ns,
        admin_secret = %config.local_jwt_secret_admin,
        read_secret = %config.local_jwt_secret_read,
        "self-signed JWT mode active: role tokens minted and published"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Claims;
    use jsonwebtoken::{DecodingKey, Validation, decode};

    const TLS_KEY: &str = include_str!("../tests/fixtures/local_jwt_tls.key");
    const TLS_CRT: &str = include_str!("../tests/fixtures/local_jwt_tls.crt");

    fn validation() -> Validation {
        let mut v = Validation::new(Algorithm::ES256);
        v.set_issuer(&["vynil-mcp"]);
        v.set_audience(&["vynil-mcp"]);
        v
    }

    #[test]
    fn mint_and_verify_round_trip() {
        let token = mint_role_token(
            TLS_KEY.as_bytes(),
            "kubernetes-admin",
            "vynil-mcp-admin",
            "vynil-mcp",
            "vynil-mcp",
            3600,
        )
        .unwrap();

        let dec = DecodingKey::from_ec_pem(TLS_CRT.as_bytes()).unwrap();
        let data = decode::<Claims>(&token, &dec, &validation()).unwrap();

        assert_eq!(data.claims.sub, "vynil-mcp-admin");
        assert_eq!(
            data.claims.groups.as_deref(),
            Some(&["kubernetes-admin".to_string()][..])
        );
    }

    #[test]
    fn token_carries_role_group() {
        let token = mint_role_token(
            TLS_KEY.as_bytes(),
            "kubernetes-view",
            "vynil-mcp-read",
            "vynil-mcp",
            "vynil-mcp",
            3600,
        )
        .unwrap();

        let dec = DecodingKey::from_ec_pem(TLS_CRT.as_bytes()).unwrap();
        let data = decode::<Claims>(&token, &dec, &validation()).unwrap();
        assert_eq!(
            data.claims.groups.as_deref(),
            Some(&["kubernetes-view".to_string()][..])
        );
    }

    #[test]
    fn wrong_issuer_rejected() {
        let token = mint_role_token(
            TLS_KEY.as_bytes(),
            "kubernetes-admin",
            "vynil-mcp-admin",
            "someone-else",
            "vynil-mcp",
            3600,
        )
        .unwrap();

        let dec = DecodingKey::from_ec_pem(TLS_CRT.as_bytes()).unwrap();
        assert!(decode::<Claims>(&token, &dec, &validation()).is_err());
    }

    #[test]
    fn expired_token_rejected() {
        let now = chrono::Utc::now().timestamp();
        // Issued and expired well in the past, beyond any default leeway.
        let token = mint_with_exp(
            TLS_KEY.as_bytes(),
            "kubernetes-admin",
            "vynil-mcp-admin",
            "vynil-mcp",
            "vynil-mcp",
            now - 7200,
            now - 3600,
        )
        .unwrap();

        let dec = DecodingKey::from_ec_pem(TLS_CRT.as_bytes()).unwrap();
        assert!(decode::<Claims>(&token, &dec, &validation()).is_err());
    }
}
