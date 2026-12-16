use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tracing_subscriber::fmt::writer::BoxMakeWriter;

use super::args::{Cli, Command, ConfigCommand, DisclosureMode, ProfileCommand, ServiceCommand};
use super::commands;
use crate::config::{Config, Credentials, Disclosure};
use crate::vault::Vault;

fn disclosure_mode(mode: DisclosureMode) -> Disclosure {
    match mode {
        DisclosureMode::Flat => Disclosure::Flat,
        DisclosureMode::Progressive => Disclosure::Progressive,
    }
}

pub(crate) async fn run() -> Result<ExitCode> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => return Ok(crate::run::argv_failure(err)),
    };

    let home = resolve_home(cli.home)?;
    let background = matches!(
        cli.command,
        Command::Serve {
            background: true,
            ..
        }
    ) && cfg!(windows);

    init_tracing(if background {
        crate::console::detach();
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(home.join("service.log"))
            .context("open service.log")?;
        BoxMakeWriter::new(std::sync::Mutex::new(log))
    } else {
        BoxMakeWriter::new(std::io::stderr)
    });

    let key_file = cli
        .vault_key_file
        .map(std::path::absolute)
        .transpose()
        .context("resolve --vault-key-file")?;
    let key_file = key_file.as_deref();

    let _config_lock = if matches!(
        &cli.command,
        Command::Init { .. }
            | Command::Add { .. }
            | Command::Remove { .. }
            | Command::Config {
                command: ConfigCommand::Set { .. }
            }
            | Command::Profile {
                command: ProfileCommand::Add { .. } | ProfileCommand::Rm { .. }
            }
            | Command::Service {
                command: ServiceCommand::Install { vault: true }
            }
    ) {
        Some(crate::storage::lock(&home.join("config.lock"), crate::storage::LOCK_WAIT).await?)
    } else {
        None
    };

    let outcome = match cli.command {
        Command::Run(args) => return crate::run::run(&home, key_file, args).await,
        Command::Update { check, version } => {
            let mode = if check {
                crate::update::Mode::Check
            } else {
                crate::update::Mode::Install
            };
            crate::update::run(&home, version.as_deref(), mode).await
        }
        Command::Init {
            listen,
            vault,
            disclosure,
        } => {
            let storage = (vault || key_file.is_some()).then_some(Credentials::Vault);
            commands::init(
                &home,
                key_file,
                listen,
                storage,
                disclosure.map(disclosure_mode),
            )
            .await
        }
        Command::Serve { disclosure, .. } => {
            crate::server::run(&home, key_file, disclosure.map(disclosure_mode))
                .await
                .inspect_err(|err| {
                    if background {
                        tracing::error!("{err:#}");
                    }
                })
        }
        Command::Keygen { out } => crate::vault::keygen(&out).await,
        Command::Service { command } => match command {
            ServiceCommand::Install { vault } => {
                if vault {
                    commands::init(&home, key_file, None, Some(Credentials::Vault), None).await?;
                }
                crate::service::install(&home, key_file).await
            }
            ServiceCommand::Restart => crate::service::restart(&home).await,
            ServiceCommand::Uninstall => crate::service::uninstall().await,
        },
        Command::Add {
            name,
            url,
            command,
            auth,
            args,
        } => commands::add(&home, name, url, command, auth, args).await,
        Command::Remove { name } => commands::remove(&home, key_file, name).await,
        Command::List => commands::list(&home).await,
        Command::Auth { command } => crate::credentials::run(&home, key_file, command).await,
        command @ (Command::Doctor | Command::Status) => {
            let config = Config::load(&home).await?;
            let vault = Vault::open(&home, config.credentials, key_file).await?;
            crate::relay::health(&config, &vault).await?;
            println!(
                "Relay healthy: {}",
                crate::relay::endpoint(&config, &crate::gateway::Selection::Root)
            );
            if matches!(command, Command::Doctor) {
                crate::relay::doctor(&config, &vault).await?;
            }
            Ok(())
        }
        Command::Config { command } => match command {
            ConfigCommand::Show => commands::config_show(&home).await,
            ConfigCommand::Set { key, value } => commands::config_set(&home, &key, &value).await,
        },
        Command::Profile { command } => super::profile::run(&home, command).await,
        Command::ClientConfig { client, profile } => {
            commands::client_config(&home, key_file, client, profile.as_deref()).await
        }
        Command::CredentialHeader => commands::credential_header(&home, key_file).await,
        Command::Stdio { server, profile } => {
            crate::stdio::run(&home, key_file, server, profile).await
        }
    };

    outcome.map(|()| ExitCode::SUCCESS)
}

fn resolve_home(override_home: Option<PathBuf>) -> Result<PathBuf> {
    let home = if cfg!(windows) {
        override_home
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("mcp-relay"))
            })
            .context("relay home directory not found; set --home or LOCALAPPDATA")?
    } else {
        override_home
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/mcp-relay"))
            })
            .context("relay home directory not found; set --home or HOME")?
    };

    if !home.is_absolute() {
        bail!("--home must be an absolute path");
    }

    Ok(home)
}

fn init_tracing(writer: BoxMakeWriter) {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(writer)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mcp_relay=info".into()),
        )
        .init();
}
