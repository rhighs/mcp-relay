use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::{Result, bail};
use zeroize::Zeroizing;

use super::args::{AuthMode, ClientFormat};
use crate::config::{Auth, Config, Credentials, Disclosure, Upstream, UpstreamDisclosure};
use crate::relay::{ACCESS_BINDING, ACCESS_NAME, access_token, endpoint, read_access_token};
use crate::vault::{CREDENTIALS_FILE, Vault, has_encrypted_entries};

const ACCESS_TOKEN_BYTES: usize = 32;

pub(super) async fn init(
    home: &Path,
    key_file: Option<&Path>,
    listen: Option<SocketAddr>,
    storage: Option<Credentials>,
    disclosure: Option<Disclosure>,
) -> Result<()> {
    let config_path = home.join("config.toml");
    let existing = if tokio::fs::try_exists(&config_path).await? {
        Some(Config::load(home).await?)
    } else {
        None
    };

    let effective = storage.unwrap_or_else(|| {
        existing
            .as_ref()
            .map_or(Credentials::File, |config| config.credentials)
    });
    let effective_disclosure = disclosure.unwrap_or_else(|| {
        existing
            .as_ref()
            .map_or(Disclosure::Flat, |config| config.disclosure)
    });

    let vault = Vault::open(home, effective, key_file).await?;

    if read_access_token(&vault).await?.is_none() {
        let token = Zeroizing::new(crate::storage::random_hex_bytes(ACCESS_TOKEN_BYTES)?);
        vault
            .write(ACCESS_NAME, ACCESS_BINDING, token.as_bytes())
            .await?;
    }

    match existing {
        Some(mut config)
            if config.credentials != effective || config.disclosure != effective_disclosure =>
        {
            config.credentials = effective;
            config.disclosure = effective_disclosure;
            config.save(home).await?;
        }
        Some(_) => {}
        None => {
            let mut config = Config {
                credentials: effective,
                disclosure: effective_disclosure,
                ..Config::default()
            };
            if let Some(listen) = listen {
                config.listen = listen;
            }
            config.save(home).await?;
        }
    }

    match effective {
        Credentials::Vault => {
            println!(
                "Ready: {}\nCredentials are encrypted; the master key is stored separately.",
                home.display()
            );
            if tokio::fs::try_exists(home.join(CREDENTIALS_FILE)).await? {
                println!(
                    "Existing plaintext {CREDENTIALS_FILE} was left untouched; re-add upstream credentials with mcp-relay auth set or auth login."
                );
            }
        }
        Credentials::File => {
            println!(
                "Ready: {}\nCredentials are stored in plaintext JSON at {}/{CREDENTIALS_FILE} (no keychain or vault).",
                home.display(),
                home.display()
            );
            if has_encrypted_entries(home)? {
                println!(
                    "Existing encrypted files in vault/ were left untouched; re-add upstream credentials with mcp-relay auth set or auth login."
                );
            }
        }
    }
    if effective_disclosure == Disclosure::Progressive {
        println!("Tool disclosure mode: progressive.");
    }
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
            headers: BTreeMap::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        },
        (None, Some(command)) => {
            if !matches!(auth, AuthMode::None) {
                bail!("stdio servers do not accept HTTP authentication");
            }
            Upstream::Stdio {
                command,
                args,
                enabled: true,
                disclosure: UpstreamDisclosure::Inherit,
            }
        }
        _ => bail!("choose exactly one of --url or --command"),
    };

    let mut config = Config::load(home).await?;
    if config.upstreams.contains_key(&name) {
        bail!("server {name} already exists; remove it first with mcp-relay remove {name}");
    }

    config.upstreams.insert(name.clone(), upstream);
    config.save(home).await?;

    println!("Added {name}. Running relays reload automatically.");
    Ok(())
}

pub(super) async fn remove(home: &Path, key_file: Option<&Path>, name: String) -> Result<()> {
    let mut config = Config::load(home).await?;
    if config.upstreams.remove(&name).is_none() {
        bail!("unknown server {name}; run mcp-relay list to see configured servers");
    }
    crate::config::strip_profile_server(&mut config.profiles, &name);

    let vault = Vault::open(home, config.credentials, key_file).await?;
    let _guard = vault.lock(&name, crate::storage::LOCK_WAIT).await?;
    vault.remove(&name).await?;
    config.save(home).await?;

    println!("Removed {name}. Running relays reload automatically.");
    Ok(())
}

pub(super) async fn list(home: &Path) -> Result<()> {
    for (name, upstream) in Config::load(home).await?.upstreams {
        let auth = upstream.auth_label();
        let mut tags = Vec::new();
        if !upstream.is_enabled() {
            tags.push("disabled");
        }
        match upstream.disclosure() {
            UpstreamDisclosure::Inherit => {}
            UpstreamDisclosure::Flat => tags.push("flat"),
            UpstreamDisclosure::Progressive => tags.push("progressive"),
        }
        let suffix = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        match upstream {
            Upstream::Http { url, .. } => println!("{name:20} http   {auth:6} {url}{suffix}"),
            Upstream::Stdio { command, .. } => println!("{name:20} stdio  {command}{suffix}"),
        }
    }

    Ok(())
}

pub(super) async fn config_show(home: &Path) -> Result<()> {
    let config = Config::load(home).await?;
    print!("{}", toml::to_string_pretty(&config)?);
    Ok(())
}

pub(super) async fn config_set(home: &Path, key: &str, value: &str) -> Result<()> {
    let mut config = Config::load(home).await?;
    crate::config::set_value(&mut config, key, value)?;
    config.save(home).await?;
    if key == "listen" {
        println!("Updated {key}. Restart the relay to apply the new listen address.");
    } else {
        println!("Updated {key}. Running relays reload automatically.");
    }
    Ok(())
}

pub(super) async fn client_config(
    home: &Path,
    key_file: Option<&Path>,
    client: ClientFormat,
    profile: Option<&str>,
) -> Result<()> {
    let config = Config::load(home).await?;
    let (selection, _) = crate::relay::select(&config, profile)?;
    if config.credentials == Credentials::File && key_file.is_some() {
        bail!("--vault-key-file cannot be used when credentials are stored in {CREDENTIALS_FILE}");
    }
    let binary = std::env::current_exe()?;

    let mut command = format!("{} --home {}", quote(&binary), quote(home));
    if let Some(key) = key_file {
        let _ = write!(&mut command, " --vault-key-file {}", quote(key));
    }
    command.push_str(" credential-header");

    let url = endpoint(&config, &selection);
    match client {
        ClientFormat::Codex => {
            println!(
                "[mcp_servers.relay]\nurl = {}\nhttp_headers_helper = {}",
                toml::Value::String(url),
                toml::Value::String(command)
            );
        }
        ClientFormat::Claude => {
            println!(
                "claude mcp add --transport http relay {} --header \"Authorization: $({} | jq -r .Authorization)\"",
                toml::Value::String(url),
                command
            );
        }
        ClientFormat::ClaudeDesktop => {
            let value = claude_desktop_config(&binary, home, key_file, profile);
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        ClientFormat::Agy => {
            let value = serde_json::json!({
                "mcpServers": {
                    "relay": {
                        "serverUrl": url,
                        "headers": {
                            "Authorization": format!("Bearer <output of: {command}>")
                        }
                    }
                }
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        ClientFormat::Opencode => {
            let value = serde_json::json!({
                "mcp": {
                    "relay": {
                        "type": "remote",
                        "url": url,
                        "headers": {
                            "Authorization": format!("Bearer <output of: {command}>")
                        }
                    }
                }
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
    }
    Ok(())
}

pub(super) async fn credential_header(home: &Path, key_file: Option<&Path>) -> Result<()> {
    let config = Config::load(home).await?;
    let vault = Vault::open(home, config.credentials, key_file).await?;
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

fn claude_desktop_config(
    binary: &Path,
    home: &Path,
    key_file: Option<&Path>,
    profile: Option<&str>,
) -> serde_json::Value {
    let mut args = vec!["--home".to_owned(), home.to_string_lossy().into_owned()];
    if let Some(key) = key_file {
        args.push("--vault-key-file".to_owned());
        args.push(key.to_string_lossy().into_owned());
    }
    args.push("stdio".to_owned());
    if let Some(profile) = profile {
        args.push("--profile".to_owned());
        args.push(profile.to_owned());
    }

    serde_json::json!({
        "mcpServers": {
            "relay": {
                "command": binary.to_string_lossy(),
                "args": args,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn claude_desktop_config_emits_secret_free_stdio_command_and_args() {
        let binary = Path::new("/usr/local/bin/mcp-relay");
        let home = Path::new("/tmp/relay-home");

        let plain = claude_desktop_config(binary, home, None, None);
        assert_eq!(
            plain["mcpServers"]["relay"]["command"],
            "/usr/local/bin/mcp-relay"
        );
        assert_eq!(
            plain["mcpServers"]["relay"]["args"],
            serde_json::json!(["--home", "/tmp/relay-home", "stdio"])
        );
        let plain_text = serde_json::to_string(&plain).unwrap();
        assert!(!plain_text.contains("Authorization"));
        assert!(!plain_text.contains("Bearer"));
        assert!(!plain_text.contains("--vault-key-file"));

        let keyed = claude_desktop_config(binary, home, Some(Path::new("/tmp/relay.key")), None);
        assert_eq!(
            keyed["mcpServers"]["relay"]["command"],
            "/usr/local/bin/mcp-relay"
        );
        assert_eq!(
            keyed["mcpServers"]["relay"]["args"],
            serde_json::json!([
                "--home",
                "/tmp/relay-home",
                "--vault-key-file",
                "/tmp/relay.key",
                "stdio"
            ])
        );
        let keyed_text = serde_json::to_string(&keyed).unwrap();
        assert!(!keyed_text.contains("Authorization"));
        assert!(!keyed_text.contains("Bearer"));

        let profiled = claude_desktop_config(binary, home, None, Some("sre+analytics"));
        assert_eq!(
            profiled["mcpServers"]["relay"]["args"],
            serde_json::json!([
                "--home",
                "/tmp/relay-home",
                "stdio",
                "--profile",
                "sre+analytics"
            ])
        );
    }
}
