use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

const HEALTH_WAIT: Duration = Duration::from_secs(crate::server::BIND_RETRY.as_secs() + 8);

const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[cfg(target_os = "linux")]
const HEALTH_FAILURE: &str =
    "service installed but not healthy; inspect logs with journalctl --user -u mcp-relay.service";

#[cfg(not(target_os = "linux"))]
const HEALTH_FAILURE: &str = "service installed but not healthy; inspect service.log";

pub(crate) async fn install(home: &Path, key_file: Option<&Path>) -> Result<()> {
    let config = crate::config::Config::load(home).await?;
    let vault = crate::vault::Vault::open(home, config.credentials, key_file).await?;
    crate::relay::access_token(&vault).await?;

    let binary = service_binary()?;
    copy_binary(&std::env::current_exe()?, &binary).await?;

    let service = definition(&binary, home, key_file).await?;
    let path = definition_path()?;
    crate::storage::write_private(&path, &service).await?;

    #[cfg(windows)]
    super::schtasks::install(&path, config.listen).await?;

    #[cfg(target_os = "macos")]
    super::launchd::install(&path).await?;

    #[cfg(target_os = "linux")]
    super::systemd::install().await?;

    tokio::time::timeout(HEALTH_WAIT, async {
        loop {
            if crate::relay::health(&config, &vault).await.is_ok() {
                break;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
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
        super::schtasks::restart(config.listen).await?;
    }

    #[cfg(not(windows))]
    let _ = home;

    #[cfg(target_os = "macos")]
    super::launchd::restart().await?;

    #[cfg(target_os = "linux")]
    super::systemd::restart().await?;

    Ok(())
}

pub(crate) async fn uninstall() -> Result<()> {
    #[cfg(target_os = "macos")]
    super::launchd::uninstall().await?;

    #[cfg(target_os = "linux")]
    super::systemd::uninstall().await;

    #[cfg(windows)]
    super::schtasks::uninstall().await;

    match tokio::fs::remove_file(definition_path()?).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }

    #[cfg(target_os = "linux")]
    super::systemd::reload().await?;

    println!("Removed service. Configuration and vault were retained.");
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn definition_path() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    return super::launchd::definition_path();

    #[cfg(target_os = "linux")]
    return super::systemd::definition_path();

    #[cfg(windows)]
    return super::schtasks::definition_path();
}

fn service_binary() -> Result<PathBuf> {
    #[cfg(windows)]
    return super::schtasks::service_binary();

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

    let parent = destination.parent().context("binary directory missing")?;
    tokio::fs::create_dir_all(parent).await?;
    let name = destination
        .file_name()
        .context("binary name missing")?
        .to_string_lossy();
    let staged = parent.join(format!(".{name}.{}", crate::storage::random_hex()?));
    let result = async {
        tokio::fs::copy(source, &staged).await?;
        crate::storage::replace_exe(&staged, destination).await
    }
    .await;

    if result.is_err() {
        let _ = tokio::fs::remove_file(&staged).await;
    }

    result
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

async fn definition(binary: &Path, home: &Path, key_file: Option<&Path>) -> Result<Vec<u8>> {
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
    return Ok(super::launchd::definition(&args, home));

    #[cfg(target_os = "linux")]
    return super::systemd::definition(&args);

    #[cfg(windows)]
    super::schtasks::definition(&args).await
}

#[cfg(any(target_os = "macos", windows))]
pub(super) fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(super) async fn command(program: &str, args: &[&str]) -> Result<()> {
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
    #[tokio::test]
    async fn service_definition_keeps_paths_as_arguments() {
        let content = definition(
            Path::new("/tmp/my tool/mcp-relay"),
            Path::new("/tmp/a & b"),
            Some(Path::new("/private/key")),
        )
        .await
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
        assert!(HEALTH_WAIT >= crate::server::BIND_RETRY + Duration::from_secs(5));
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
