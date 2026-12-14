use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::credentials::AuthCommand;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use zeroize::Zeroizing;

use crate::config::{Auth, Config, Upstream};
use crate::vault::Vault;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "A local MCP server aggregator for all your agents",
    after_help = "Quick start:\n  mcp-relay init\n  mcp-relay add vercel --url https://mcp.vercel.com --auth oauth\n  mcp-relay auth login vercel\n  mcp-relay service install\n  mcp-relay doctor"
)]
struct Cli {
    #[arg(long, env = "MCP_RELAY_HOME", global = true)]
    home: Option<PathBuf>,
    #[arg(long, env = "MCP_RELAY_VAULT_KEY_FILE", global = true)]
    vault_key_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(
        about = "Download and verify a release, replace this binary, and restart its service"
    )]
    Update {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        version: Option<String>,
    },
    #[command(
        about = "Create configuration and an encrypted vault without replacing existing state"
    )]
    Init {
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
    },
    #[command(about = "Run the daemon in the foreground, container, or OS service")]
    Serve {
        #[arg(long, hide = true)]
        background: bool,
    },
    #[command(about = "Register a server. Restart the service after configuration changes")]
    Add {
        name: String,
        #[arg(long, conflicts_with = "command", required_unless_present = "command")]
        url: Option<String>,
        #[arg(long, conflicts_with = "url", required_unless_present = "url")]
        command: Option<String>,
        #[arg(long, value_enum, default_value = "none")]
        auth: AuthMode,
        #[arg(last = true)]
        args: Vec<String>,
    },
    #[command(about = "Remove a server and its locally stored credentials")]
    Remove { name: String },
    #[command(about = "List configured servers without displaying secrets")]
    List,
    #[command(about = "Check the daemon and upstreams with read-only protocol requests")]
    Doctor,
    #[command(about = "Check the running daemon")]
    Status,
    #[command(about = "Manage encrypted upstream credentials")]
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    #[command(
        about = "Generate a 32-byte vault key file for Linux or containers; store it separately from the vault"
    )]
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    #[command(about = "Install or control the native background service")]
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    #[command(about = "Print a Codex configuration snippet without embedded credentials")]
    ClientConfig,
    #[command(hide = true)]
    CredentialHeader,
    #[command(
        about = "Invoke MCP tools, prompts and resources through the running relay; does not start a server"
    )]
    Run(crate::run::RunArgs),
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AuthMode {
    None,
    Bearer,
    Oauth,
}

#[derive(Debug, Subcommand)]
enum ServiceCommand {
    Install,
    Restart,
    Uninstall,
}

pub(crate) async fn run() -> Result<std::process::ExitCode> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => return Ok(crate::run::argv_failure(err)),
    };
    let home = if cfg!(windows) {
        cli.home
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("mcp-relay"))
            })
            .context("relay home directory not found; set --home or LOCALAPPDATA")?
    } else {
        cli.home
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/mcp-relay"))
            })
            .context("relay home directory not found; set --home or HOME")?
    };
    if !home.is_absolute() {
        bail!("--home must be an absolute path");
    }
    let background = matches!(cli.command, Command::Serve { background: true }) && cfg!(windows);
    init_tracing(if background {
        detach_console();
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
        Command::Init { .. } | Command::Add { .. } | Command::Remove { .. }
    ) {
        Some(crate::storage::lock(&home.join("config.lock"), crate::storage::LOCK_WAIT).await?)
    } else {
        None
    };
    let outcome = match cli.command {
        Command::Run(args) => return crate::run::run(&home, key_file, args).await,
        Command::Update { check, version } => {
            crate::update::run(
                &home,
                version.as_deref(),
                if check {
                    crate::update::Mode::Check
                } else {
                    crate::update::Mode::Install
                },
            )
            .await
        }
        Command::Init { listen } => init(&home, key_file, listen).await,
        Command::Serve { .. } => crate::server::run(&home, key_file)
            .await
            .inspect_err(|err| {
                if background {
                    tracing::error!("{err:#}");
                }
            }),
        Command::Keygen { out } => crate::vault::keygen(&out).await,
        Command::Service { command } => match command {
            ServiceCommand::Install => crate::service::install(&home, key_file).await,
            ServiceCommand::Restart => crate::service::restart(&home).await,
            ServiceCommand::Uninstall => crate::service::uninstall().await,
        },
        Command::Add {
            name,
            url,
            command,
            auth,
            args,
        } => {
            crate::config::valid_name(&name)?;
            let upstream = match (url, command) {
                (Some(url), None) => Upstream::Http {
                    url,
                    auth: match auth {
                        AuthMode::None => Auth::None,
                        AuthMode::Bearer => Auth::Bearer,
                        AuthMode::Oauth => Auth::Oauth,
                    },
                },
                (None, Some(command)) => {
                    if !matches!(auth, AuthMode::None) {
                        bail!("stdio servers do not accept HTTP authentication");
                    }
                    Upstream::Stdio { command, args }
                }
                _ => bail!("choose exactly one of --url or --command"),
            };
            let mut config = Config::load(&home).await?;
            if config.upstreams.contains_key(&name) {
                bail!("server {name} already exists; remove it first with mcp-relay remove {name}");
            }
            config.upstreams.insert(name.clone(), upstream);
            config.save(&home).await?;
            println!("Added {name}. Restart the relay after changes.");
            Ok(())
        }
        Command::Remove { name } => {
            let mut config = Config::load(&home).await?;
            if config.upstreams.remove(&name).is_none() {
                bail!("unknown server {name}; run mcp-relay list to see configured servers");
            }
            Vault::open(&home, key_file).await?.remove(&name).await?;
            config.save(&home).await?;
            println!("Removed {name}. Restart the relay after changes.");
            Ok(())
        }
        Command::List => {
            for (name, upstream) in Config::load(&home).await?.upstreams {
                match upstream {
                    Upstream::Http { url, auth } => println!("{name:20} http   {auth:?}   {url}"),
                    Upstream::Stdio { command, .. } => println!("{name:20} stdio  {command}"),
                }
            }
            Ok(())
        }
        Command::Auth { command } => crate::credentials::run(&home, key_file, command).await,
        command @ (Command::Doctor | Command::Status) => {
            let config = Config::load(&home).await?;
            let vault = Vault::open(&home, key_file).await?;
            health(&config, &vault).await?;
            println!("Relay healthy: {}", endpoint(&config));
            if matches!(command, Command::Doctor) {
                doctor(&config, &vault).await?;
            }
            Ok(())
        }
        Command::ClientConfig => {
            let config = Config::load(&home).await?;
            let binary = std::env::current_exe()?;
            let mut command = format!("{} --home {}", quote(&binary), quote(&home));
            if let Some(key) = key_file {
                command.push_str(&format!(" --vault-key-file {}", quote(key)));
            }
            command.push_str(" credential-header");
            println!(
                "[mcp_servers.relay]\nurl = {}\nhttp_headers_helper = {}",
                toml::Value::String(endpoint(&config)),
                toml::Value::String(command)
            );
            Ok(())
        }
        Command::CredentialHeader => {
            let vault = Vault::open(&home, key_file).await?;
            let token = access_token(&vault).await?;
            println!(
                "{}",
                serde_json::json!({"Authorization": format!("Bearer {}", std::str::from_utf8(&token)?)})
            );
            Ok(())
        }
    };
    outcome.map(|()| std::process::ExitCode::SUCCESS)
}

async fn init(
    home: &Path,
    key_file: Option<&Path>,
    listen: Option<std::net::SocketAddr>,
) -> Result<()> {
    let vault = Vault::open(home, key_file).await?;
    if vault.read("relay-access", "local-access").await?.is_none() {
        let mut random = Zeroizing::new([0_u8; 32]);
        getrandom::fill(random.as_mut())
            .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;
        let token = Zeroizing::new(
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        );
        vault
            .write("relay-access", "local-access", token.as_bytes())
            .await?;
    }
    if !tokio::fs::try_exists(home.join("config.toml")).await? {
        let mut config = Config::default();
        if let Some(listen) = listen {
            config.listen = listen;
        }
        config.save(home).await?;
    }
    println!(
        "Ready: {}\nCredentials are encrypted; the master key is stored separately.",
        home.display()
    );
    Ok(())
}

pub(crate) async fn access_token(vault: &Vault) -> Result<Zeroizing<Vec<u8>>> {
    vault
        .read("relay-access", "local-access")
        .await?
        .context("relay access token missing; run mcp-relay init")
}

pub(crate) fn endpoint(config: &Config) -> String {
    let address = if config.listen.ip().is_unspecified() {
        format!("127.0.0.1:{}", config.listen.port())
    } else {
        config.listen.to_string()
    };
    format!("http://{address}/mcp")
}

#[cfg(not(windows))]
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(windows)]
fn quote(path: &Path) -> String {
    crate::schtasks::quote(&path.to_string_lossy())
}

#[cfg(windows)]
fn detach_console() {
    crate::schtasks::detach_console();
}

#[cfg(not(windows))]
fn detach_console() {}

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

pub(crate) async fn health(config: &Config, vault: &Vault) -> Result<()> {
    let token = access_token(vault).await?;
    reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(endpoint(config).replace("/mcp", "/health"))
        .bearer_auth(std::str::from_utf8(&token)?)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .context("relay unavailable; run mcp-relay serve or mcp-relay service install")?
        .error_for_status()?;
    Ok(())
}

async fn doctor(config: &Config, vault: &Vault) -> Result<()> {
    let mut failed = false;
    for (name, upstream) in &config.upstreams {
        let result = tokio::time::timeout(
            crate::upstream::CONNECT_TIMEOUT,
            crate::upstream::connect(upstream, vault, name, crate::upstream::client_config()),
        )
        .await;
        match result {
            Ok(Ok(client)) => {
                println!("{name:20} connected");
                let _ = client.cancel().await;
            }
            _ => {
                eprintln!("{name:20} unavailable (check login, executable, and URL)");
                failed = true;
            }
        }
    }
    if failed {
        bail!("one or more upstreams are unavailable");
    }
    Ok(())
}
