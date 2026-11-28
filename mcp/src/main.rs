#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects, clippy::indexing_slicing))]

use std::sync::Arc;

use anyhow::{Context as _, Result};
use clap::Parser as _;
use rustls::crypto::{CryptoProvider, ring::default_provider};
use vynil_mcp::{AppState, auth::AuthState, build_app, config::Config, spawn_metrics_server};

#[tokio::main]
async fn main() -> Result<()> {
    // Install rustls crypto provider before any crate (reqwest, axum-server) initialises it.
    CryptoProvider::install_default(default_provider())
        .map_err(|_| anyhow::anyhow!("unable to install rustls CryptoProvider"))?;

    // Parse CLI/env before starting tracing so we can pass otel_endpoint.
    // Full validation (OIDC checks) runs after tracing is initialised.
    let config = Config::parse();
    vynil_mcp::telemetry::init(config.otel_endpoint.as_deref())?;
    config.validate()?;
    let config = Arc::new(config);

    // Spawn the internal metrics server (separate port, non-fatal bind failure).
    let metrics_addr: std::net::SocketAddr = config.metrics_listen.parse()?;
    spawn_metrics_server(metrics_addr).await;

    let auth = Arc::new(AuthState::new(config.clone())?);
    let vynil = Arc::new(
        vynil_mcp::vynil::VynilClient::new(config.vynil_namespace.clone())
            .await
            .context("VynilClient init failed — is KUBECONFIG set or are we in-cluster?")?,
    );
    // Self-signed JWT mode: mint role tokens, publish Secrets, install validation key.
    if config.local_jwt {
        vynil_mcp::local_jwt::bootstrap(&vynil.kube_client(), &config, &auth)
            .await
            .context("self-signed JWT bootstrap failed")?;
    }

    let state = AppState {
        config: config.clone(),
        auth,
        vynil,
    };
    let app = build_app(state);

    let addr: std::net::SocketAddr = config.listen.parse()?;
    tracing::info!("listening on {addr}");

    match (&config.tls_cert, &config.tls_key) {
        (Some(cert), Some(key)) => {
            tracing::info!("TLS enabled");
            let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key).await?;
            axum_server::bind_rustls(addr, tls)
                .serve(app.into_make_service())
                .await?;
        }
        (None, None) => {
            let listener = tokio::net::TcpListener::bind(addr).await?;
            axum::serve(listener, app).await?;
        }
        _ => {
            anyhow::bail!("Both --tls-cert and --tls-key must be provided together");
        }
    }

    vynil_mcp::telemetry::shutdown_otel();
    Ok(())
}
