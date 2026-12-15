use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use tokio::io::AsyncReadExt;
use zeroize::Zeroizing;

use crate::config::{Auth, Config, Credentials, Upstream};
use crate::vault::Vault;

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
}

enum SecretSource {
    Prompt,
    Stdin,
}

pub(crate) async fn run(home: &Path, key_file: Option<&Path>, command: AuthCommand) -> Result<()> {
    let config = Config::load(home).await?;
    let vault = Vault::open(home, config.credentials, key_file).await?;

    let _guard = match &command {
        AuthCommand::Login { .. } => None,
        AuthCommand::Set { name, .. } | AuthCommand::Logout { name } => {
            Some(vault.lock(name, crate::storage::LOCK_WAIT).await?)
        }
    };

    match command {
        AuthCommand::Login {
            name,
            client_id,
            scope,
        } => crate::login::login(home, vault, &name, client_id, scope).await,
        AuthCommand::Logout { name } => {
            if !config.upstreams.contains_key(&name) {
                bail!("unknown server {name}; run mcp-relay list to see configured servers");
            }
            vault.remove(&name).await?;
            println!("Local credential removed. Restart the relay.");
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
            url,
            auth: Auth::Bearer,
        } if env.is_none() => format!("{name}|{url}"),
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

    if let Some(key) = env {
        let bytes = vault.read(&name, &binding).await?;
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
        Credentials::Vault => println!("Credential encrypted. Restart the relay."),
        Credentials::File => println!("Credential saved to credentials.json. Restart the relay."),
    }
    Ok(())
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
