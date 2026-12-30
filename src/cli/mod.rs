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
    files::{Kind, extract},
    health, healthcheck, jobs,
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
    /// Manage the users of the web UI, admins and others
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
    /// Write the text of the file on standard input; llama-lb starts this for itself
    #[command(hide = true, name = extract::SUBCOMMAND)]
    Extract { kind: Kind },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate the config and print it with the stored changes applied and secrets masked
    Check,
}

impl Cli {
    /// The kind of the file if this process is only there to read one.
    pub const fn extracts(&self) -> Option<Kind> {
        match self.command {
            Command::Extract { kind } => Some(kind),
            _ => None,
        }
    }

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
            // Done before, without a config.
            Command::Extract { .. } => Ok(()),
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
        jobs::resume(&app).await?;
        let health = tokio::spawn(health::run(Arc::clone(&app)));
        let indexer = tokio::spawn(crate::proxy::run_indexer(Arc::clone(&app)));
        let result = server::serve(listen, Arc::clone(&app)).await;
        watcher.abort();
        let _ = watcher.await;
        health.abort();
        let _ = health.await;
        indexer.abort();
        let _ = indexer.await;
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
    use std::{
        fs,
        io::{Read, Write},
        path::Path,
    };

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
            max_slots: None,
            scopes: None,
            expires_at: None,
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

    /// Writes the fixture config into `dir`, pointing its database (and listener, when given)
    /// inside `dir`, and returns the config and database paths.
    fn write_config(dir: &Path, listen: Option<&str>) -> (PathBuf, PathBuf) {
        let path = dir.join("config.yaml");
        let database = dir.join("db.sqlite");
        let mut yaml = format!(
            "{}\ndatabase: {{path: {}}}",
            include_str!("../../tests/fixtures/config.yaml"),
            database.display()
        );
        if let Some(listen) = listen {
            use std::fmt::Write as _;
            write!(yaml, "\nserver: {{listen: \"{listen}\"}}").unwrap();
        }
        fs::write(&path, yaml).unwrap();
        (path, database)
    }

    fn cli_with_config(path: &Path, rest: &[&str]) -> Cli {
        let mut args = vec!["llama-lb", "--config", path.to_str().unwrap()];
        args.extend_from_slice(rest);
        Cli::parse_from(args)
    }

    #[test]
    fn parses_the_default_config_and_a_global_flag_after_the_subcommand() {
        let cli = Cli::try_parse_from(["llama-lb", "serve"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("config.yaml"));
        assert!(matches!(cli.command, Command::Serve));

        let cli = Cli::try_parse_from(["llama-lb", "serve", "--config", "other.yaml"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("other.yaml"));
        assert!(matches!(cli.command, Command::Serve));

        let cli =
            Cli::try_parse_from(["llama-lb", "--config", "other.yaml", "config", "check"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("other.yaml"));
        assert!(matches!(cli.command, Command::Config(ConfigCommand::Check)));
    }

    #[test]
    fn parses_admin_commands() {
        for (args, expected) in [
            (["llama-lb", "admin", "add", "viliam"], "add"),
            (["llama-lb", "admin", "passwd", "viliam"], "passwd"),
            (["llama-lb", "admin", "disable", "viliam"], "disable"),
            (["llama-lb", "admin", "enable", "viliam"], "enable"),
            (["llama-lb", "admin", "remove", "viliam"], "remove"),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let matches_username = match cli.command {
                Command::Admin(
                    admin::Command::Add { username, .. }
                    | admin::Command::Passwd { username }
                    | admin::Command::Disable { username }
                    | admin::Command::Enable { username }
                    | admin::Command::Remove { username },
                ) => username == "viliam",
                _ => false,
            };
            assert!(matches_username, "{expected}");
        }
        let cli = Cli::try_parse_from(["llama-lb", "admin", "list"]).unwrap();
        assert!(matches!(cli.command, Command::Admin(admin::Command::List)));
    }

    #[test]
    fn parses_apikey_create_with_comma_separated_models() {
        let cli = Cli::try_parse_from([
            "llama-lb",
            "apikey",
            "create",
            "--name",
            "Phone",
            "--models",
            "model-a,model-b",
            "--openrouter-account",
            "personal",
            "--openrouter-model",
            "some/other",
            "--max-slots",
            "2",
            "--scopes",
            "chat,images",
            "--expires-at",
            "2100-01-01T00:00:00Z",
        ])
        .unwrap();
        match cli.command {
            Command::ApiKey(apikey::Command::Create {
                name,
                models,
                openrouter_account,
                openrouter_model,
                max_slots,
                scopes,
                expires_at,
            }) => {
                assert_eq!(name, "Phone");
                assert_eq!(
                    models,
                    Some(vec!["model-a".to_owned(), "model-b".to_owned()])
                );
                assert_eq!(openrouter_account.as_deref(), Some("personal"));
                assert_eq!(openrouter_model.as_deref(), Some("some/other"));
                assert_eq!(max_slots, Some(2));
                assert_eq!(scopes, Some(vec!["chat".to_owned(), "images".to_owned()]));
                assert_eq!(expires_at.unwrap().as_millisecond(), 4_102_444_800_000);
            }
            _ => panic!("expected apikey create"),
        }

        let cli = Cli::try_parse_from(["llama-lb", "apikey", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::ApiKey(apikey::Command::List)
        ));
        let cli = Cli::try_parse_from(["llama-lb", "apikey", "revoke", "phone"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::ApiKey(apikey::Command::Revoke { id }) if id == "phone"
        ));
    }

    #[test]
    fn parses_recover_responses_confirmation() {
        let cli = Cli::try_parse_from(["llama-lb", "recover-responses"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::RecoverResponses {
                confirm_offline: false
            }
        ));
        let cli =
            Cli::try_parse_from(["llama-lb", "recover-responses", "--confirm-offline"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::RecoverResponses {
                confirm_offline: true
            }
        ));
    }

    #[test]
    fn rejects_invalid_arguments() {
        use clap::error::ErrorKind;

        assert!(Cli::try_parse_from(["llama-lb", "bogus"]).is_err());
        assert!(Cli::try_parse_from(["llama-lb", "--bogus"]).is_err());
        assert!(Cli::try_parse_from(["llama-lb", "admin", "add"]).is_err());
        assert!(Cli::try_parse_from(["llama-lb", "apikey", "create"]).is_err());
        assert!(
            Cli::try_parse_from([
                "llama-lb",
                "apikey",
                "create",
                "--name",
                "Phone",
                "--max-slots",
                "two"
            ])
            .is_err()
        );
        assert_eq!(
            Cli::try_parse_from(["llama-lb", "--help"])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::DisplayHelp
        );
        assert_eq!(
            Cli::try_parse_from(["llama-lb", "--version"])
                .err()
                .unwrap()
                .kind(),
            ErrorKind::DisplayVersion
        );
    }

    #[test]
    fn formats_times_at_the_edges() {
        assert_eq!(time(Some(0)), "1970-01-01T00:00:00Z");
        assert_eq!(time(Some(999)), "1970-01-01T00:00:00Z");
        assert_eq!(time(Some(-1_000)), "1969-12-31T23:59:59Z");
        assert_eq!(time(Some(i64::MAX)), "never");
        assert_eq!(time(Some(i64::MIN)), "never");
    }

    #[test]
    fn table_aligns_columns_and_leaves_the_last_unpadded() {
        let mut out = Vec::new();
        table(
            &mut out,
            ["ID", "NAME"],
            &[
                ["a".to_owned(), "longer".to_owned()],
                ["longer-id".to_owned(), "x".to_owned()],
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ID         NAME\na          longer\nlonger-id  x\n"
        );
    }

    #[test]
    fn table_uses_the_header_when_it_is_widest_and_prints_it_alone_without_rows() {
        let mut out = Vec::new();
        table(
            &mut out,
            ["LONG HEADER", "VALUE"],
            &[["a".to_owned(), "b".to_owned()]],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "LONG HEADER  VALUE\na            b\n"
        );

        let mut out = Vec::new();
        table(&mut out, ["ID", "NAME"], &[]).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "ID  NAME\n");
    }

    #[test]
    fn table_with_one_column_prints_each_value_on_its_own_line() {
        let mut out = Vec::new();
        table(
            &mut out,
            ["ONLY"],
            &[["a".to_owned()], ["longer".to_owned()]],
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "ONLY\na\nlonger\n");
    }

    #[test]
    fn table_measures_width_in_characters_not_bytes() {
        let mut out = Vec::new();
        table(
            &mut out,
            ["ID", "V"],
            &[
                ["ééé".to_owned(), "y".to_owned()],
                ["a".to_owned(), "z".to_owned()],
            ],
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "ID   V\nééé  y\na    z\n");
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("no space"))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn table_reports_write_errors() {
        let error = table(
            &mut FailingWriter,
            ["A", "B"],
            &[["a".to_owned(), "b".to_owned()]],
        )
        .unwrap_err();
        assert!(error.to_string().contains("no space"), "{error}");
    }

    #[tokio::test]
    async fn runs_config_check_through_run() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_config(dir.path(), None);
        cli_with_config(&path, &["config", "check"])
            .run()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_admin_lists_and_reports_unknown_users() {
        let dir = tempfile::tempdir().unwrap();
        let (path, database) = write_config(dir.path(), None);
        cli_with_config(&path, &["admin", "list"])
            .run()
            .await
            .unwrap();
        assert!(database.exists());

        let error = cli_with_config(&path, &["admin", "remove", "nope"])
            .run()
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "there is no user nope");
        // The database is closed even when the command fails, so a later command still works.
        cli_with_config(&path, &["admin", "list"])
            .run()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_apikey_lists_and_reports_unknown_ids() {
        let dir = tempfile::tempdir().unwrap();
        let (path, database) = write_config(dir.path(), None);
        cli_with_config(&path, &["apikey", "list"])
            .run()
            .await
            .unwrap();
        assert!(database.exists());

        let error = cli_with_config(&path, &["apikey", "revoke", "nope"])
            .run()
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "API key nope does not exist");
        cli_with_config(&path, &["apikey", "list"])
            .run()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_healthcheck_answers_against_a_live_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // Closing with unread bytes resets the connection, so read the whole request.
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap();
                assert!(read > 0, "the request ended early");
                request.extend_from_slice(&chunk[..read]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_config(dir.path(), Some(&addr.to_string()));
        cli_with_config(&path, &["healthcheck"])
            .run()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_healthcheck_fails_when_nothing_listens() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_config(dir.path(), Some(&addr.to_string()));
        let error = cli_with_config(&path, &["healthcheck"])
            .run()
            .await
            .unwrap_err();
        assert!(error.to_string().contains(&addr.to_string()), "{error:#}");
    }

    #[tokio::test]
    async fn run_recover_responses_with_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let (path, database) = write_config(dir.path(), None);
        cli_with_config(&path, &["recover-responses", "--confirm-offline"])
            .run()
            .await
            .unwrap();
        assert!(database.exists());
    }

    #[tokio::test]
    async fn run_serve_reports_a_busy_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = write_config(dir.path(), Some(&addr.to_string()));
        let error = cli_with_config(&path, &["serve"]).run().await.unwrap_err();
        assert!(error.to_string().contains("listening on"), "{error:#}");
        assert!(error.to_string().contains(&addr.to_string()), "{error:#}");
    }

    #[tokio::test]
    async fn run_reports_a_missing_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.yaml");
        let cli = Cli::parse_from([
            "llama-lb",
            "--config",
            missing.to_str().unwrap(),
            "config",
            "check",
        ]);
        let error = cli.run().await.unwrap_err();
        assert!(error.to_string().contains("reading"), "{error:#}");
        assert!(
            format!("{error:#}").contains(&missing.display().to_string()),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn check_reports_an_unopenable_database() {
        let dir = tempfile::tempdir().unwrap();
        let (path, database) = write_config(dir.path(), None);
        fs::create_dir(&database).unwrap();
        let cli = cli_with_config(&path, &["config", "check"]);
        let mut out = Vec::new();
        let error = cli
            .check(config::load(&path).unwrap(), &mut out)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("opening the database"),
            "{error:#}"
        );
        assert_eq!(out, Vec::<u8>::new());
    }
}
