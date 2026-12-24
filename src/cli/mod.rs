//! The command line.

mod admin;
mod apikey;

use std::{
    io::{Write, stdout},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::oneshot,
};

use crate::{
    config::{self, Config},
    db::Db,
    health, healthcheck,
    live::Live,
    logging,
    metrics::{self, Metrics},
    server,
    state::App,
};

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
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
    /// Manage the users of the admin UI
    #[command(subcommand)]
    Admin(admin::Command),
    /// Manage the API keys of clients
    #[command(subcommand, name = "apikey")]
    ApiKey(apikey::Command),
    /// Fail orphaned Responses after every gateway instance is stopped
    RecoverResponses {
        /// Confirm that no gateway instance is using this database
        #[arg(long)]
        confirm_offline: bool,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate the config and print it with the stored changes applied and secrets masked
    Check,
}

impl Cli {
    pub async fn run(self) -> Result<()> {
        let config = config::load(&self.config)?;
        let mut out = stdout();
        match self.command {
            Command::Serve => self.serve(config).await,
            Command::Healthcheck => healthcheck::check(healthcheck::local(config.server.listen)),
            Command::Config(ConfigCommand::Check) => self.check(config, &mut out).await,
            Command::Admin(command) => {
                let db = Db::open(&config.database.path).await?;
                let result = command.run(&db, &mut out).await;
                db.close().await;
                result
            }
            Command::ApiKey(command) => {
                let db = Db::open(&config.database.path).await?;
                let live = Live::load(&self.config, config, db.clone()).await?;
                let result = command.run(&live, &db, &mut out).await;
                db.close().await;
                result
            }
            Command::RecoverResponses { confirm_offline } => {
                if !confirm_offline {
                    bail!(
                        "refusing offline response recovery while gateway instances may be live; pass --confirm-offline only after stopping them all"
                    );
                }
                let db = Db::open(&config.database.path).await?;
                let result = db
                    .recover_interrupted_responses_offline(config.retention.responses)
                    .await;
                db.close().await;
                result
            }
        }
    }

    async fn serve(&self, config: Config) -> Result<()> {
        logging::init(config.server.log_format);
        let listen = config.server.listen;
        let db = Db::open(&config.database.path).await?;
        let hangup = signal(SignalKind::hangup())?;
        let live = Arc::new(Live::load(&self.config, config, db.clone()).await?);
        let watcher = tokio::spawn(Arc::clone(&live).watch(hangup));
        let (metrics, records) = Metrics::new();
        let (stop, stopped) = oneshot::channel();
        let writer = tokio::spawn(metrics::write_log(db.clone(), records, stopped));
        let app = Arc::new(App::new(live, db.clone(), metrics)?);
        let maintenance = tokio::spawn(metrics::maintain(Arc::clone(&app)));
        let health = tokio::spawn(health::run(Arc::clone(&app)));
        let result = server::serve(listen, Arc::clone(&app)).await;
        watcher.abort();
        let _ = watcher.await;
        health.abort();
        let _ = health.await;
        maintenance.abort();
        let _ = maintenance.await;
        // The last requests are saved before the database closes.
        let _ = stop.send(());
        writer.await?;
        metrics::save_slot_usage(&app, true).await;
        // Do not close the pool while a process-local response or cleanup
        // owner is still active. Offline recovery is deliberately not run here.
        let drain_result = app.drain_responses().await;
        if drain_result.is_ok() {
            db.close().await;
        }
        drain_result?;
        result
    }

    async fn check(&self, mut config: Config, out: &mut impl Write) -> Result<()> {
        // Without a database there are no stored changes yet.
        if config.database.path.exists() {
            let db = Db::open_read_only(&config.database.path).await?;
            let live = Live::load(&self.config, config, db).await?;
            config = live.snapshot().config().clone();
        }
        write!(out, "{}", serde_yaml_ng::to_string(&config)?)?;
        Ok(())
    }
}

/// A stored time, for people.
fn time(ms: Option<i64>) -> String {
    ms.and_then(|ms| jiff::Timestamp::from_second(ms / 1000).ok())
        .map_or_else(|| "never".to_owned(), |time| time.to_string())
}

/// Rows with aligned columns.
fn table<const N: usize>(
    out: &mut impl Write,
    header: [&str; N],
    rows: &[[String; N]],
) -> Result<()> {
    let widths: [usize; N] = std::array::from_fn(|i| {
        rows.iter()
            .map(|row| row[i].chars().count())
            .chain([header[i].len()])
            .max()
            .unwrap_or(0)
    });
    let header = header.map(str::to_owned);
    for row in std::iter::once(&header).chain(rows) {
        let last = N - 1;
        for (cell, width) in row[..last].iter().zip(widths) {
            write!(out, "{cell:<width$}  ")?;
        }
        writeln!(out, "{}", row[last])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[tokio::test]
    async fn check_applies_stored_changes_and_masks_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let database = dir.path().join("db.sqlite");
        let yaml = format!(
            "{}\ndatabase: {{path: {}}}",
            include_str!("../../tests/fixtures/config.yaml"),
            database.display()
        );
        fs::write(&path, yaml).unwrap();
        let run = async || {
            let cli = Cli::parse_from([
                "llama-lb",
                "--config",
                path.to_str().unwrap(),
                "config",
                "check",
            ]);
            let mut out = Vec::new();
            cli.check(config::load(&path).unwrap(), &mut out)
                .await
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        let before = run().await;
        assert!(!database.exists(), "checking must not create the database");
        assert!(before.contains("****6789") && !before.contains("backend-key"));

        let db = Db::open(&database).await.unwrap();
        let live = Live::load(&path, config::load(&path).unwrap(), db.clone())
            .await
            .unwrap();
        apikey::Command::Create {
            name: "Phone".into(),
            models: None,
            openrouter_account: None,
            openrouter_model: None,
        }
        .run(&live, &db, &mut Vec::new())
        .await
        .unwrap();
        db.close().await;
        assert!(run().await.contains("id: phone"));
    }

    #[tokio::test]
    async fn offline_recovery_requires_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let database = dir.path().join("db.sqlite");
        let yaml = format!(
            "{}\ndatabase: {{path: {}}}",
            include_str!("../../tests/fixtures/config.yaml"),
            database.display()
        );
        fs::write(&path, yaml).unwrap();
        let cli = Cli::parse_from([
            "llama-lb",
            "--config",
            path.to_str().unwrap(),
            "recover-responses",
        ]);
        let error = cli.run().await.unwrap_err();
        assert!(error.to_string().contains("--confirm-offline"));
        assert!(!database.exists());
    }

    #[test]
    fn formats_times() {
        assert_eq!(time(None), "never");
        assert_eq!(time(Some(1_700_000_000_123)), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn the_command_line_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
