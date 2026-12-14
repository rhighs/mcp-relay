use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const HEALTH_WAIT: std::time::Duration =
    std::time::Duration::from_secs(crate::server::BIND_RETRY.as_secs() + 8);

#[cfg(target_os = "macos")]
const BOOTSTRAP_RETRY: std::time::Duration =
    std::time::Duration::from_secs(crate::server::SHUTDOWN_DRAIN.as_secs() + 5);

#[cfg(target_os = "linux")]
const HEALTH_FAILURE: &str =
    "service installed but not healthy; inspect logs with journalctl --user -u mcp-relay.service";

#[cfg(not(target_os = "linux"))]
const HEALTH_FAILURE: &str = "service installed but not healthy; inspect service.log";

pub(crate) async fn install(home: &Path, key_file: Option<&Path>) -> Result<()> {
    let config = crate::config::Config::load(home).await?;
    let vault = crate::vault::Vault::open(home, key_file).await?;
    crate::cli::access_token(&vault).await?;
    let binary = service_binary()?;
    copy_binary(&std::env::current_exe()?, &binary).await?;
    let service = definition(&binary, home, key_file)?;
    let path = definition_path()?;
    crate::storage::write_private(&path, &service).await?;
    #[cfg(windows)]
    crate::schtasks::install(&path, config.listen).await?;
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
        command("systemctl", &["--user", "enable", "mcp-relay.service"]).await?;
        command("systemctl", &["--user", "restart", "mcp-relay.service"]).await?;
    }
    tokio::time::timeout(HEALTH_WAIT, async {
        loop {
            if crate::cli::health(&config, &vault).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .context(HEALTH_FAILURE)?;
    println!("Background service is healthy. It starts on user login and restarts after failure.");
    Ok(())
}

pub(crate) async fn restart(home: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let config = crate::config::Config::load(home).await?;
        crate::schtasks::restart(config.listen).await?;
    }
    #[cfg(not(windows))]
    let _ = home;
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
    let _ = command(
        "launchctl",
        &[
            "bootout",
            &format!("{}/to.superaligned.mcp-relay", domain().await?),
        ],
    )
    .await;
    #[cfg(target_os = "linux")]
    let _ = command(
        "systemctl",
        &["--user", "disable", "--now", "mcp-relay.service"],
    )
    .await;
    #[cfg(windows)]
    crate::schtasks::uninstall().await;
    match tokio::fs::remove_file(definition_path()?).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    #[cfg(target_os = "linux")]
    command("systemctl", &["--user", "daemon-reload"]).await?;
    println!("Removed service. Configuration and vault were retained.");
    Ok(())
}

#[cfg(not(windows))]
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
    #[cfg(windows)]
    return Ok(crate::schtasks::programs()?.join("mcp-relay-task.xml"));
}

fn service_binary() -> Result<PathBuf> {
    #[cfg(windows)]
    return Ok(crate::schtasks::programs()?.join("mcp-relay.exe"));
    #[cfg(not(windows))]
    Ok(user_home()?.join(".local/bin/mcp-relay"))
}

pub(crate) fn installed_service_binary() -> Result<Option<PathBuf>> {
    definition_path()?
        .is_file()
        .then(service_binary)
        .transpose()
}

pub(crate) async fn copy_binary(source: &Path, destination: &Path) -> Result<()> {
    if same_file(source, destination).await {
        return Ok(());
    }
    tokio::fs::create_dir_all(destination.parent().context("binary directory missing")?).await?;
    let staged = destination.with_extension("new");
    tokio::fs::copy(source, &staged).await?;
    crate::storage::replace_exe(&staged, destination).await?;
    Ok(())
}

async fn same_file(left: &Path, right: &Path) -> bool {
    match (
        tokio::fs::canonicalize(left).await,
        tokio::fs::canonicalize(right).await,
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

pub(crate) fn definition(binary: &Path, home: &Path, key_file: Option<&Path>) -> Result<Vec<u8>> {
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
        ).into_bytes())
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
        ).into_bytes())
    }
    #[cfg(windows)]
    crate::schtasks::definition(&args)
}

#[cfg(any(target_os = "macos", windows))]
pub(crate) fn xml(value: &str) -> String {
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
            Err(_) if started.elapsed() < BOOTSTRAP_RETRY => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) async fn command(program: &str, args: &[&str]) -> Result<()> {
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

    #[cfg(not(windows))]
    #[test]
    fn service_definition_keeps_paths_as_arguments() {
        let content = definition(
            Path::new("/tmp/my tool/mcp-relay"),
            Path::new("/tmp/a & b"),
            Some(Path::new("/private/key")),
        )
        .unwrap();
        let content = String::from_utf8(content).unwrap();
        assert!(content.contains("serve"));
        assert!(content.contains("/private/key"));
        #[cfg(target_os = "macos")]
        {
            assert!(content.contains("<string>/tmp/my tool/mcp-relay</string>"));
            assert!(content.contains("/tmp/a &amp; b"));
            assert!(content.contains("KeepAlive"));
        }
    }

    #[test]
    fn health_wait_outlasts_bind_retry() {
        assert!(crate::server::BIND_RETRY > crate::server::SHUTDOWN_DRAIN);
        assert!(HEALTH_WAIT >= crate::server::BIND_RETRY + std::time::Duration::from_secs(5));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bootstrap_retry_outlasts_the_shutdown_drain() {
        assert!(BOOTSTRAP_RETRY > crate::server::SHUTDOWN_DRAIN);
    }

    #[tokio::test]
    async fn copy_binary_replaces_other_paths_and_skips_the_same_file() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("bin/mcp-relay");
        tokio::fs::write(&source, b"new").await.unwrap();
        copy_binary(&source, &destination).await.unwrap();
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), b"new");
        assert!(!destination.with_extension("new").exists());
        #[cfg(unix)]
        {
            let link = directory.path().join("link");
            tokio::fs::symlink(&destination, &link).await.unwrap();
            tokio::fs::write(&destination, b"kept").await.unwrap();
            copy_binary(&link, &destination).await.unwrap();
            assert_eq!(tokio::fs::read(&destination).await.unwrap(), b"kept");
        }
    }
}
