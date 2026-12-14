use anyhow::{Context, Result};

pub(crate) async fn run(home: &std::path::Path, version: Option<&str>, mode: Mode) -> Result<()> {
    let github = crate::distribution::Github::new()?;
    let release = github.release(version).await?;
    let latest = crate::distribution::parse_version(&release.tag_name)?;
    let current = crate::distribution::parse_version(env!("CARGO_PKG_VERSION"))?;

    if mode == Mode::Check {
        println!("Installed: {current}\nLatest:    {latest}");
        return Ok(());
    }

    if version.is_none() && latest <= current {
        println!("mcp-relay {current} is up to date.");
        return Ok(());
    }

    let executable = std::env::current_exe().context("cannot locate installed binary")?;
    let _guard = crate::storage::lock(
        &executable.with_extension("update.lock"),
        crate::storage::LOCK_WAIT,
    )
    .await?;
    let asset = crate::distribution::platform_asset().await?;

    println!("Downloading {asset} ({latest})...");
    github.install(&release, &asset, &executable).await?;
    println!(
        "Updated {} to {latest} (SHA-256 verified).",
        executable.display()
    );

    let Some(service) = crate::service::installed_service_binary()? else {
        return Ok(());
    };
    crate::service::copy_binary(&executable, &service)
        .await
        .context(
            "binary updated, but replacing the background service binary failed; run mcp-relay service install",
        )?;
    crate::service::restart(home)
        .await
        .context(
            "binary updated, but restarting the background service failed; run mcp-relay service restart",
        )?;
    println!("Restarted the background service at {}.", service.display());

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Check,
    Install,
}
