use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use zeroize::Zeroizing;

use crate::config::{Auth, Config, Upstream};
use crate::vault::Vault;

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

pub(crate) async fn run(home: &Path, key_file: Option<&Path>, command: AuthCommand) -> Result<()> {
    let vault = Vault::open(home, key_file).await?;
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
            if !Config::load(home).await?.upstreams.contains_key(&name) {
                bail!("unknown server {name}; run mcp-relay list to see configured servers");
            }
            vault.remove(&name).await?;
            println!("Local credential removed. Restart the relay.");
            Ok(())
        }
        AuthCommand::Set { name, env, stdin } => {
            let config = Config::load(home).await?;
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
            let secret = if stdin {
                use tokio::io::AsyncReadExt;
                let mut input = Zeroizing::new(String::new());
                tokio::io::stdin()
                    .take(65_537)
                    .read_to_string(&mut input)
                    .await?;
                if input.len() > 65_536 {
                    bail!("secret exceeds 64 KiB");
                }
                Zeroizing::new(input.trim_end_matches(['\r', '\n']).to_owned())
            } else {
                Zeroizing::new(
                    tokio::task::spawn_blocking(|| rpassword::prompt_password("Secret value: "))
                        .await??,
                )
            };
            if secret.is_empty() || secret.chars().any(char::is_control) {
                bail!("secret is empty or contains control characters");
            }
            if let Some(key) = env {
                let bytes = vault.read(&name, &binding).await?;
                let mut variables: std::collections::BTreeMap<String, String> = match bytes {
                    Some(bytes) => serde_json::from_slice(&bytes)?,
                    None => Default::default(),
                };
                variables.insert(key, secret.to_string());
                let bytes = Zeroizing::new(serde_json::to_vec(&variables)?);
                vault.write(&name, &binding, &bytes).await?;
            } else {
                vault.write(&name, &binding, secret.as_bytes()).await?;
            }
            println!("Credential encrypted. Restart the relay.");
            Ok(())
        }
    }
}

pub(crate) fn valid_env_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 128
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
    if [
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
    ]
    .contains(&name)
    {
        bail!("reserved runtime environment variable {name}");
    }
    Ok(())
}
