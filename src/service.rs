use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub(crate) async fn install(home: &Path, key_file: Option<&Path>) -> Result<()> {
    let config = crate::config::Config::load(home).await?;
    let vault = crate::vault::Vault::open(home, key_file).await?;
    crate::cli::access_token(&vault).await?;
    let binary = user_home()?.join(".local/bin/mcp-relay");
    tokio::fs::create_dir_all(binary.parent().context("binary directory missing")?).await?;
    let current = std::env::current_exe()?;
    if current != binary {
        let staged = binary.with_extension("new");
        tokio::fs::copy(current, &staged).await?;
        tokio::fs::rename(staged, &binary).await?;
    }
    let service = definition(&binary, home, key_file)?;
    let path = definition_path()?;
    crate::storage::write_private(&path, service.as_bytes()).await?;
    #[cfg(target_os = "macos")]
    {
        let domain = domain().await?;
        let _ = command(
            "launchctl",
            &["bootout", &format!("{domain}/to.superaligned.mcp-relay")],
        )
        .await;
        bootstrap(&domain, path.to_str().context("invalid service path")?).await?;
    }
    #[cfg(target_os = "linux")]
    {
        command("systemctl", &["--user", "daemon-reload"]).await?;
        command(
            "systemctl",
            &["--user", "enable", "--now", "mcp-relay.service"],
        )
        .await?;
    }
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            if crate::cli::health(&config, &vault).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .context("service installed but not healthy; inspect service.log")?;
    println!("Background service is healthy. It starts on user login and restarts after failure.");
    Ok(())
}

pub(crate) async fn restart() -> Result<()> {
    #[cfg(target_os = "macos")]
    command(
        "launchctl",
        &[
            "kickstart",
            "-k",
            &format!("{}/to.superaligned.mcp-relay", domain().await?),
        ],
    )
    .await?;
    #[cfg(target_os = "linux")]
    command("systemctl", &["--user", "restart", "mcp-relay.service"]).await?;
    Ok(())
}

pub(crate) async fn uninstall() -> Result<()> {
    #[cfg(target_os = "macos")]
    command(
        "launchctl",
        &[
            "bootout",
            &format!("{}/to.superaligned.mcp-relay", domain().await?),
        ],
    )
    .await?;
    #[cfg(target_os = "linux")]
    command(
        "systemctl",
        &["--user", "disable", "--now", "mcp-relay.service"],
    )
    .await?;
    tokio::fs::remove_file(definition_path()?).await?;
    println!("Removed service. Configuration and vault were retained.");
    Ok(())
}

fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn definition_path() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    return Ok(user_home()?.join("Library/LaunchAgents/to.superaligned.mcp-relay.plist"));
    #[cfg(target_os = "linux")]
    return Ok(user_home()?.join(".config/systemd/user/mcp-relay.service"));
}

pub(crate) fn is_installed_binary(binary: &Path) -> Result<bool> {
    Ok(binary == user_home()?.join(".local/bin/mcp-relay") && definition_path()?.is_file())
}

pub(crate) fn definition(binary: &Path, home: &Path, key_file: Option<&Path>) -> Result<String> {
    let mut args = vec![
        binary.to_string_lossy().into_owned(),
        "--home".into(),
        home.to_string_lossy().into_owned(),
    ];
    if let Some(key) = key_file {
        args.extend([
            "--vault-key-file".into(),
            key.to_string_lossy().into_owned(),
        ]);
    }
    args.push("serve".into());
    #[cfg(target_os = "macos")]
    {
        let args = args
            .iter()
            .map(|arg| format!("<string>{}</string>", xml(arg)))
            .collect::<String>();
        let home = xml(&home.to_string_lossy());
        Ok(format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>to.superaligned.mcp-relay</string><key>ProgramArguments</key><array>{args}</array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>10</integer><key>StandardOutPath</key><string>{home}/service.log</string><key>StandardErrorPath</key><string>{home}/service.log</string></dict></plist>\n"
        ))
    }
    #[cfg(target_os = "linux")]
    {
        let args = args
            .iter()
            .map(|arg| systemd_arg(arg))
            .collect::<Result<Vec<_>>>()?
            .join(" ");
        Ok(format!(
            "[Unit]\nDescription=Local MCP relay\nAfter=network-online.target\n\n[Service]\nExecStart={args}\nRestart=always\nRestartSec=5\nUMask=0077\nNoNewPrivileges=true\n\n[Install]\nWantedBy=default.target\n"
        ))
    }
}

#[cfg(target_os = "macos")]
fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
async fn bootstrap(domain: &str, path: &str) -> Result<()> {
    let started = std::time::Instant::now();
    loop {
        match command("launchctl", &["bootstrap", domain, path]).await {
            Ok(()) => return Ok(()),
            Err(_) if started.elapsed() < std::time::Duration::from_secs(5) => {
                // bootout acknowledges before launchd finishes releasing the job.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn command(program: &str, args: &[&str]) -> Result<()> {
    let output = tokio::process::Command::new(program)
        .args(args)
        .output()
        .await?;
    if !output.status.success() {
        bail!(
            "{program} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_definition_keeps_paths_as_arguments() {
        let content = definition(
            Path::new("/tmp/my tool/mcp-relay"),
            Path::new("/tmp/a & b"),
            Some(Path::new("/private/key")),
        )
        .unwrap();
        assert!(content.contains("serve"));
        assert!(content.contains("/private/key"));
        #[cfg(target_os = "macos")]
        {
            assert!(content.contains("<string>/tmp/my tool/mcp-relay</string>"));
            assert!(content.contains("/tmp/a &amp; b"));
            assert!(content.contains("KeepAlive"));
        }
    }
}
