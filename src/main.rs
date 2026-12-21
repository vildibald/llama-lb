//! Slot-aware load balancer and API gateway for self-hosted LLM engines.

#![cfg_attr(
    not(test),
    allow(
        dead_code,
        unused_imports,
        reason = "storage is ahead of its users; to be removed with the admin API, #19"
    )
)]

mod config;
mod crypto;
mod db;
mod healthcheck;
mod live;
mod logging;
mod server;

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use clap::{Parser, Subcommand};
use tokio::signal::unix::{SignalKind, signal};

use crate::{db::Db, live::Live};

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
    /// Validate the config and print it with the stored changes applied and secrets masked
    Check,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = config::load(&cli.config)?;
    match cli.command {
        Command::Serve => {
            logging::init(config.server.log_format);
            let listen = config.server.listen;
            let db = Db::open(&config.database.path).await?;
            let hangup = signal(SignalKind::hangup())?;
            let live = Arc::new(Live::load(&cli.config, config, db.clone()).await?);
            let watcher = tokio::spawn(live.watch(hangup));
            let result = server::serve(listen).await;
            watcher.abort();
            db.close().await;
            result
        }
        Command::Healthcheck => healthcheck::check(healthcheck::local(config.server.listen)),
        Command::Config(ConfigCommand::Check) => {
            // Without a database there are no stored changes yet.
            let config = if config.database.path.exists() {
                let db = Db::open_read_only(&config.database.path).await?;
                let live = Live::load(&cli.config, config, db).await?;
                live.snapshot().config().clone()
            } else {
                config
            };
            print!("{}", serde_yaml_ng::to_string(&config)?);
            Ok(())
        }
    }
}
