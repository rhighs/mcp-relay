use std::fmt::Write;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Result, bail};
use zeroize::Zeroizing;

use super::args::AuthMode;
use crate::config::{Auth, Config, Upstream};
use crate::relay::{ACCESS_BINDING, ACCESS_NAME, access_token, endpoint, read_access_token};
use crate::vault::Vault;

const ACCESS_TOKEN_BYTES: usize = 32;

pub(super) async fn init(
    home: &Path,
    key_file: Option<&Path>,
    listen: Option<SocketAddr>,
) -> Result<()> {
    let vault = Vault::open(home, key_file).await?;

    if read_access_token(&vault).await?.is_none() {
        let mut random = Zeroizing::new([0_u8; ACCESS_TOKEN_BYTES]);
        getrandom::fill(random.as_mut())
            .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;
        let token = Zeroizing::new(
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        );
        vault
            .write(ACCESS_NAME, ACCESS_BINDING, token.as_bytes())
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

pub(super) async fn add(
    home: &Path,
    name: String,
    url: Option<String>,
    command: Option<String>,
    auth: AuthMode,
    args: Vec<String>,
) -> Result<()> {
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

    let mut config = Config::load(home).await?;
    if config.upstreams.contains_key(&name) {
        bail!("server {name} already exists; remove it first with mcp-relay remove {name}");
    }

    config.upstreams.insert(name.clone(), upstream);
    config.save(home).await?;

    println!("Added {name}. Restart the relay after changes.");
    Ok(())
}

pub(super) async fn remove(home: &Path, key_file: Option<&Path>, name: String) -> Result<()> {
    let mut config = Config::load(home).await?;
    if config.upstreams.remove(&name).is_none() {
        bail!("unknown server {name}; run mcp-relay list to see configured servers");
    }

    Vault::open(home, key_file).await?.remove(&name).await?;
    config.save(home).await?;

    println!("Removed {name}. Restart the relay after changes.");
    Ok(())
}

pub(super) async fn list(home: &Path) -> Result<()> {
    for (name, upstream) in Config::load(home).await?.upstreams {
        match upstream {
            Upstream::Http { url, auth } => println!("{name:20} http   {auth:?}   {url}"),
            Upstream::Stdio { command, .. } => println!("{name:20} stdio  {command}"),
        }
    }

    Ok(())
}

pub(super) async fn client_config(home: &Path, key_file: Option<&Path>) -> Result<()> {
    let config = Config::load(home).await?;
    let binary = std::env::current_exe()?;

    let mut command = format!("{} --home {}", quote(&binary), quote(home));
    if let Some(key) = key_file {
        let _ = write!(&mut command, " --vault-key-file {}", quote(key));
    }
    command.push_str(" credential-header");

    println!(
        "[mcp_servers.relay]\nurl = {}\nhttp_headers_helper = {}",
        toml::Value::String(endpoint(&config)),
        toml::Value::String(command)
    );
    Ok(())
}

pub(super) async fn credential_header(home: &Path, key_file: Option<&Path>) -> Result<()> {
    let vault = Vault::open(home, key_file).await?;
    let token = access_token(&vault).await?;

    println!(
        "{}",
        serde_json::json!({"Authorization": format!("Bearer {}", std::str::from_utf8(&token)?)})
    );
    Ok(())
}

#[cfg(not(windows))]
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[cfg(windows)]
fn quote(path: &Path) -> String {
    crate::service::quote(&path.to_string_lossy())
}
