//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

#![allow(
    dead_code,
    unused_imports,
    reason = "some parts are ahead of their users; to be removed with the admin API, #19"
)]

mod auth;
mod cli;
mod config;
mod crypto;
mod db;
mod healthcheck;
mod live;
mod logging;
mod router;
mod server;

use clap::Parser;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::Cli::parse().run().await
}
