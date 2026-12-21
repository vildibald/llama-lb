//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

mod config;
#[cfg_attr(not(test), expect(dead_code, reason = "used by the merge, #6"))]
mod crypto;
mod db;
mod healthcheck;
mod logging;
mod server;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::db::Db;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Path of the YAML config file
    #[arg(
        long,
        global = true,
        env = "LLAMA_LB_CONFIG",
        default_value = "config.yaml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the load balancer
    Serve,
    /// Check that a server on this machine answers; used by the Docker HEALTHCHECK
    Healthcheck,
    /// Work with the configuration
    #[command(subcommand)]
    Config(ConfigCommand),
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate the config file and print the result, with secrets masked
    Check,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = config::load(&cli.config)?;
    match cli.command {
        Command::Serve => {
            logging::init(config.server.log_format);
            let db = Db::open(&config.database.path).await?;
            let result = server::serve(config.server.listen).await;
            db.close().await;
            result
        }
        Command::Healthcheck => healthcheck::check(healthcheck::local(config.server.listen)),
        Command::Config(ConfigCommand::Check) => {
            print!("{}", serde_yaml_ng::to_string(&config)?);
            Ok(())
        }
    }
}
