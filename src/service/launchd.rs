use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::service::{command, user_home, xml};

const LABEL: &str = "to.superaligned.mcp-relay";

const BOOTSTRAP_RETRY: Duration = Duration::from_secs(crate::server::SHUTDOWN_DRAIN.as_secs() + 5);

const BOOTSTRAP_POLL: Duration = Duration::from_millis(100);

pub(super) fn definition_path() -> Result<PathBuf> {
    Ok(user_home()?.join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

pub(super) fn definition(args: &[String], home: &Path) -> Vec<u8> {
    let args = args
        .iter()
        .map(|arg| format!("<string>{}</string>", xml(arg)))
        .collect::<String>();
    let home = xml(&home.to_string_lossy());

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array>{args}</array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer><key>StandardOutPath</key><string>{home}/service.log</string><key>StandardErrorPath</key><string>{home}/service.log</string></dict></plist>\n"
    )
    .into_bytes()
}

pub(super) async fn install(path: &Path) -> Result<()> {
    let domain = domain().await?;
    let _ = command("launchctl", &["bootout", &format!("{domain}/{LABEL}")]).await;

    bootstrap(&domain, path.to_str().context("invalid service path")?).await
}

pub(super) async fn restart() -> Result<()> {
    let target = format!("{}/{LABEL}", domain().await?);
    command("launchctl", &["kickstart", "-k", &target]).await
}

pub(super) async fn uninstall() -> Result<()> {
    let target = format!("{}/{LABEL}", domain().await?);
    let _ = command("launchctl", &["bootout", &target]).await;
    Ok(())
}

async fn domain() -> Result<String> {
    let output = tokio::process::Command::new("id")
        .arg("-u")
        .output()
        .await?;

    if !output.status.success() {
        bail!("could not determine user ID");
    }

    Ok(format!("gui/{}", String::from_utf8(output.stdout)?.trim()))
}

async fn bootstrap(domain: &str, path: &str) -> Result<()> {
    let started = Instant::now();

    loop {
        match command("launchctl", &["bootstrap", domain, path]).await {
            Ok(()) => return Ok(()),
            Err(_) if started.elapsed() < BOOTSTRAP_RETRY => {
                tokio::time::sleep(BOOTSTRAP_POLL).await;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_retry_outlasts_the_shutdown_drain() {
        assert!(BOOTSTRAP_RETRY > crate::server::SHUTDOWN_DRAIN);
    }
}
