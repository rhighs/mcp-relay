use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use tokio::io::AsyncReadExt;
use zeroize::Zeroizing;

use crate::config::{Auth, Config, Credentials, Upstream};
use crate::vault::{CREDENTIALS_FILE, Vault};

const MAX_SECRET_BYTES: usize = 64 * 1024;

const MAX_ENV_NAME_LEN: usize = 128;

const RESERVED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "LANG",
    "LD_PRELOAD",
    "DYLD_INSERT_LIBRARIES",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
];

#[derive(Debug, Subcommand)]
pub(crate) enum AuthCommand {
    #[command(about = "Authorize an OAuth server in a browser")]
    Login {
        name: String,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        scope: Vec<String>,
        #[arg(long)]
        redirect_port: Option<u16>,
    },
    #[command(
        about = "Store a bearer token or stdio environment secret from a masked prompt or stdin"
    )]
    Set {
        name: String,
        #[arg(long)]
        env: Option<String>,
        #[arg(long)]
        stdin: bool,
    },
    #[command(about = "Delete local credentials; provider-side grants are not revoked")]
    Logout { name: String },
    #[command(about = "Show stored credential status for configured servers without secrets")]
    Status,
}

enum SecretSource {
    Prompt,
    Stdin,
}

pub(crate) async fn run(home: &Path, key_file: Option<&Path>, command: AuthCommand) -> Result<()> {
    let config = Config::load(home).await?;
    let vault = Vault::open(home, config.credentials, key_file).await?;

    let _guard = match &command {
        AuthCommand::Login { .. } | AuthCommand::Status => None,
        AuthCommand::Set { name, .. } | AuthCommand::Logout { name } => {
            Some(vault.lock(name, crate::storage::LOCK_WAIT).await?)
        }
    };

    match command {
        AuthCommand::Login {
            name,
            client_id,
            scope,
            redirect_port,
        } => crate::login::login(&config, vault, &name, client_id, scope, redirect_port).await,
        AuthCommand::Logout { name } => {
            if !config.upstreams.contains_key(&name) {
                bail!("unknown server {name}; run mcp-relay list to see configured servers");
            }
            vault.remove(&name).await?;
            println!("Local credential removed. Running relays reload automatically.");
            Ok(())
        }
        AuthCommand::Set { name, env, stdin } => {
            let source = if stdin {
                SecretSource::Stdin
            } else {
                SecretSource::Prompt
            };
            set(&config, &vault, name, env, source).await
        }
        AuthCommand::Status => status(&config, &vault).await,
    }
}

async fn set(
    config: &Config,
    vault: &Vault,
    name: String,
    env: Option<String>,
    source: SecretSource,
) -> Result<()> {
    let upstream = config.upstreams.get(&name).with_context(|| {
        format!("unknown server {name}; run mcp-relay list to see configured servers")
    })?;

    let binding = match upstream {
        Upstream::Http {
            auth: Auth::Bearer, ..
        } if env.is_none() => upstream.binding(&name)?,
        Upstream::Stdio { .. } if env.is_some() => upstream.binding(&name)?,
        _ => bail!(
            "credential target does not match server {name}; use --auth bearer for HTTP servers or --env VARIABLE for stdio servers"
        ),
    };

    if let Some(key) = &env {
        valid_env_name(key)?;
    }

    let secret = read_secret(source).await?;
    if secret.is_empty() || secret.chars().any(char::is_control) {
        bail!("secret is empty or contains control characters");
    }
    if env.is_none() && secret.chars().any(char::is_whitespace) {
        bail!("bearer token cannot contain whitespace");
    }

    if let Some(key) = env {
        let bytes = vault.read_json(&name, &binding).await?;
        let mut variables: BTreeMap<String, String> = match bytes {
            Some(bytes) => serde_json::from_slice(&bytes)?,
            None => BTreeMap::new(),
        };
        variables.insert(key, secret.to_string());
        let value = serde_json::to_value(&variables)?;
        vault.write_json(&name, &binding, &value).await?;
    } else {
        vault.write(&name, &binding, secret.as_bytes()).await?;
    }

    match vault.storage() {
        Credentials::Vault => {
            println!("Credential encrypted. Running relays reload automatically.")
        }
        Credentials::File => {
            println!("Credential saved to {CREDENTIALS_FILE}. Running relays reload automatically.")
        }
    }
    Ok(())
}

async fn status(config: &Config, vault: &Vault) -> Result<()> {
    for (name, upstream) in &config.upstreams {
        let binding = upstream.binding(name)?;
        let summary = match upstream {
            Upstream::Http {
                auth: Auth::None, ..
            } => "no auth required".to_owned(),
            Upstream::Http {
                auth: Auth::Bearer, ..
            } => match vault.read_string(name, &binding).await {
                Ok(Some(_)) => "bearer token stored".to_owned(),
                Ok(None) => format!("missing bearer token (run mcp-relay auth set {name})"),
                Err(_) => format!("invalid credential (run mcp-relay auth set {name})"),
            },
            Upstream::Http {
                auth: Auth::Oauth, ..
            } => match vault.read_json(name, &binding).await {
                Ok(Some(bytes)) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(value) => describe_oauth_status(name, &value),
                    Err(_) => format!("invalid credential (run mcp-relay auth login {name})"),
                },
                Ok(None) => format!("not logged in (run mcp-relay auth login {name})"),
                Err(_) => format!("invalid credential (run mcp-relay auth login {name})"),
            },
            Upstream::Stdio { .. } => match vault.read_json(name, &binding).await {
                Ok(Some(bytes)) => match serde_json::from_slice::<BTreeMap<String, String>>(&bytes)
                {
                    Ok(vars) if !vars.is_empty() => {
                        let keys: Vec<&str> = vars.keys().map(String::as_str).collect();
                        format!("env secrets: {}", keys.join(", "))
                    }
                    _ => "no env secrets".to_owned(),
                },
                Ok(None) => "no env secrets".to_owned(),
                Err(_) => "invalid env credential".to_owned(),
            },
        };
        println!(
            "{name:20} {:6} {:7} {summary}",
            upstream.kind(),
            upstream.auth_label()
        );
    }

    Ok(())
}

fn describe_oauth_status(name: &str, value: &serde_json::Value) -> String {
    let Some(token) = value
        .get("token_response")
        .and_then(serde_json::Value::as_object)
    else {
        return format!("incomplete oauth state (run mcp-relay auth login {name})");
    };
    let refreshable = token
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|token| !token.is_empty());
    let expired = token
        .get("expires_in")
        .and_then(serde_json::Value::as_u64)
        .zip(
            value
                .get("token_received_at")
                .and_then(serde_json::Value::as_u64),
        )
        .zip(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs()),
        )
        .is_some_and(|((expires_in, received_at), now)| {
            received_at.saturating_add(expires_in) <= now
        });

    match (expired, refreshable) {
        (true, true) => "oauth token expired (refreshable)".to_owned(),
        (true, false) => format!("oauth token expired (run mcp-relay auth login {name})"),
        (false, true) => "oauth token stored (refreshable)".to_owned(),
        (false, false) => "oauth token stored".to_owned(),
    }
}

async fn read_secret(source: SecretSource) -> Result<Zeroizing<String>> {
    match source {
        SecretSource::Stdin => {
            let limit = u64::try_from(MAX_SECRET_BYTES)? + 1;
            let mut input = Zeroizing::new(String::new());
            tokio::io::stdin()
                .take(limit)
                .read_to_string(&mut input)
                .await?;

            if input.len() > MAX_SECRET_BYTES {
                bail!("secret exceeds 64 KiB");
            }

            Ok(Zeroizing::new(
                input.trim_end_matches(['\r', '\n']).to_owned(),
            ))
        }
        SecretSource::Prompt => Ok(Zeroizing::new(
            tokio::task::spawn_blocking(|| rpassword::prompt_password("Secret value: ")).await??,
        )),
    }
}

pub(crate) fn valid_env_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_ENV_NAME_LEN
        || name
            .bytes()
            .next()
            .is_none_or(|byte| !(byte.is_ascii_uppercase() || byte == b'_'))
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
    {
        bail!(
            "environment name must use uppercase letters, digits and underscores, starting with a letter or underscore"
        );
    }

    if RESERVED_ENV.contains(&name) {
        bail!("reserved runtime environment variable {name}");
    }

    Ok(())
}
