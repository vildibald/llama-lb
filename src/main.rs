//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

#![allow(
    dead_code,
    unused_imports,
    reason = "some parts are ahead of their users; to be removed with the admin API, #19"
)]

mod admin_api;
mod auth;
mod cli;
mod config;
mod crypto;
mod db;
mod error;
mod health;
mod healthcheck;
mod live;
mod logging;
mod metrics;
mod proxy;
mod router;
mod server;
mod state;
#[cfg(test)]
mod testing;

use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::Cli::parse().run().await
}
