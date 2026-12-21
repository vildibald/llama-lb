//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

mod healthcheck;
mod server;

use std::net::{Ipv4Addr, SocketAddr};

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

const PORT: u16 = 8080;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the load balancer
    Serve,
    /// Check that a server on this machine answers; used by the Docker HEALTHCHECK
    Healthcheck,
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Serve => {
            let filter =
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
            tracing_subscriber::fmt().with_env_filter(filter).init();
            server::serve(SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT))).await
        }
        Command::Healthcheck => healthcheck::check(SocketAddr::from((Ipv4Addr::LOCALHOST, PORT))),
    }
}
