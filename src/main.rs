//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

mod admin_api;
mod api;
mod auth;
mod cli;
mod config;
mod crypto;
mod db;
mod error;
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

use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::Cli::parse().run().await
}
