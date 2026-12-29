//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

mod admin_api;
mod api;
mod auth;
mod cli;
mod config;
mod crypto;
mod db;
mod error;
mod files;
mod health;
mod healthcheck;
mod install;
mod jobs;
mod keys;
mod live;
mod logging;
mod metrics;
mod openapi;
mod proxy;
mod router;
mod server;
mod state;
#[cfg(test)]
mod testing;
mod ui;
mod usage_page;

use std::process::ExitCode;

use clap::Parser;

fn main() -> anyhow::Result<ExitCode> {
    let cli = cli::Cli::parse();
    // Without threads and the config, as it only reads a file that nobody trusts.
    if let Some(kind) = cli.extracts() {
        return Ok(files::extract::main(kind));
    }
    run(cli)
}

#[tokio::main]
async fn run(cli: cli::Cli) -> anyhow::Result<ExitCode> {
    cli.run().await?;
    Ok(ExitCode::SUCCESS)
}
