use std::path::PathBuf;

use anyhow::{Result, bail};

use super::service::{command, user_home};

const UNIT: &str = "mcp-relay.service";

pub(super) fn definition_path() -> Result<PathBuf> {
    Ok(user_home()?.join(format!(".config/systemd/user/{UNIT}")))
}

pub(super) fn definition(args: &[String]) -> Result<Vec<u8>> {
    let args = args
        .iter()
        .map(|arg| systemd_arg(arg))
        .collect::<Result<Vec<_>>>()?
        .join(" ");

    Ok(format!(
        "[Unit]\nDescription=Local MCP relay\nAfter=network-online.target\n\n[Service]\nExecStart={args}\nRestart=always\nRestartSec=5\nUMask=0077\nNoNewPrivileges=true\n\n[Install]\nWantedBy=default.target\n"
    )
    .into_bytes())
}

pub(super) async fn install() -> Result<()> {
    command("systemctl", &["--user", "daemon-reload"]).await?;
    command("systemctl", &["--user", "enable", UNIT]).await?;
    command("systemctl", &["--user", "restart", UNIT]).await
}

pub(super) async fn restart() -> Result<()> {
    command("systemctl", &["--user", "restart", UNIT]).await
}

pub(super) async fn uninstall() {
    let _ = command("systemctl", &["--user", "disable", "--now", UNIT]).await;
}

pub(super) async fn reload() -> Result<()> {
    command("systemctl", &["--user", "daemon-reload"]).await
}

fn systemd_arg(value: &str) -> Result<String> {
    if value.contains(['\n', '\r', '\0']) {
        bail!("invalid service argument");
    }

    Ok(format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    ))
}
