use std::time::Duration;

use anyhow::{Context, Result, bail};
use zeroize::Zeroizing;

use crate::config::Config;
use crate::vault::Vault;

pub(crate) const ACCESS_NAME: &str = "relay-access";

pub(crate) const ACCESS_BINDING: &str = "local-access";

const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn read_access_token(vault: &Vault) -> Result<Option<Zeroizing<Vec<u8>>>> {
    vault.read(ACCESS_NAME, ACCESS_BINDING).await
}

pub(crate) async fn access_token(vault: &Vault) -> Result<Zeroizing<Vec<u8>>> {
    read_access_token(vault)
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

pub(crate) async fn health(config: &Config, vault: &Vault) -> Result<()> {
    let token = access_token(vault).await?;

    reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(endpoint(config).replace("/mcp", "/health"))
        .bearer_auth(std::str::from_utf8(&token)?)
        .timeout(HEALTH_TIMEOUT)
        .send()
        .await
        .context("relay unavailable; run mcp-relay serve or mcp-relay service install")?
        .error_for_status()?;

    Ok(())
}

pub(crate) async fn doctor(config: &Config, vault: &Vault) -> Result<()> {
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
