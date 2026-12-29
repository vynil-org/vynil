mod backup;
mod delete;
mod install;
//mod reconfigure;
mod restore;
use crate::termination;
use clap::{Parser, Subcommand};
use std::process;

#[derive(Parser, Debug)]
pub struct Parameters {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Install an instance
    Install(install::Parameters),
    /// Delete an instance
    Delete(delete::Parameters),
    // Backup an instance
    Backup(backup::Parameters),
    // Restore an instance
    Restore(restore::Parameters),
    // Reconfigure an instance
    //    Reconfigure(reconfigure::Parameters),
}

/// Runs a backup or restore lane, relaying a termination signal to its child processes (#347).
fn relaying_termination(lane: impl FnOnce() -> common::Result<()>) -> common::Result<()> {
    if let Err(e) = termination::forward_on_termination() {
        tracing::error!("{e}");
    }
    let result = lane();
    termination::hold_if_terminating();
    result
}

pub async fn run(cmd: &Parameters) {
    common::context::init_k8s();
    match &cmd.command {
        Commands::Install(args) => install::run(args).await.unwrap_or_else(|e| {
            tracing::error!("Installing a package failed with: {e:}");
            process::exit(1)
        }),
        Commands::Delete(args) => delete::run(args).await.unwrap_or_else(|e| {
            tracing::error!("Deleting a package failed with: {e:}");
            process::exit(3)
        }),
        Commands::Backup(args) => relaying_termination(|| backup::run(args)).unwrap_or_else(|e| {
            tracing::error!("Backup of a package failed with: {e:}");
            process::exit(4)
        }),
        Commands::Restore(args) => relaying_termination(|| restore::run(args)).unwrap_or_else(|e| {
            tracing::error!("Restore of a package failed with: {e:}");
            process::exit(5)
        }),
        /*Commands::Reconfigure(args) => reconfigure::run(args).await.unwrap_or_else(|e| {
            tracing::error!("Reconfiguring of a package failed with: {e:}");
            process::exit(6)
        }),*/
    }
}
