#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]
#![cfg_attr(not(test), warn(clippy::arithmetic_side_effects, clippy::indexing_slicing))]

mod boxes;
mod bucket;
mod crdgen;
mod linting;
mod package;
mod run;
mod service;
mod system;
mod template;
mod tenant;
mod termination;
mod version;
use clap::{Parser, Subcommand};
use std::process;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Parameters {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run given git repo as a jukebox source
    Run(run::Parameters),
    /// generate CRDs
    Crdgen(crdgen::Parameters),
    /// package sub-command
    Package(package::Parameters),
    /// System instance sub-command
    System(system::Parameters),
    /// Service instance sub-command
    Service(service::Parameters),
    /// Tenant limited instance sub-command
    Tenant(tenant::Parameters),
    /// Template sub-command
    Template(template::Parameters),
    /// box sub-command
    Box(boxes::Parameters),
    /// Bucket sub-command: backup and restore an S3 bucket through a rustic repository
    Bucket(bucket::Parameters),
    /// Version sub-command
    Version(version::Parameters),
}

#[tokio::main]
async fn main() {
    // rustls ne détecte plus automatiquement le CryptoProvider depuis les features du crate
    // (régression 0.23.41) : kube construit sa ClientConfig TLS dès la création du client et
    // paniquerait. On installe explicitement le provider ring.
    rustls::crypto::ring::default_provider().install_default().ok();

    common::context::wire_core_k8s();

    env_logger::init_from_env(
        env_logger::Env::default()
            .filter_or("LOG_LEVEL", "info")
            .write_style_or("LOG_STYLE", "auto"),
    );
    let args = Parameters::parse();
    match &args.command {
        Commands::Version(args) => version::run(args),
        Commands::Run(args) => run::run(args).unwrap_or_else(|e| {
            tracing::error!("Run failed with: {e:}");
            process::exit(1)
        }),
        Commands::Crdgen(args) => crdgen::run(args).unwrap_or_else(|e| {
            tracing::error!("CRD generation failed with: {e:}");
            process::exit(2)
        }),
        Commands::Template(args) => template::run(args),
        Commands::Package(args) => package::run(args),
        Commands::System(args) => system::run(args).await,
        Commands::Service(args) => service::run(args).await,
        Commands::Tenant(args) => tenant::run(args).await,
        Commands::Box(args) => boxes::run(args).await,
        Commands::Bucket(args) => bucket::run(args).unwrap_or_else(|e| {
            tracing::error!("Bucket sub-command failed with: {e:}");
            process::exit(1)
        }),
    }
}
