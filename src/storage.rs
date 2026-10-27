use std::path::Path;

use anyhow::{Context, Result, bail};
use rmcp::transport::auth::{AuthError, CredentialStore, StoredCredentials};
use tokio::io::AsyncWriteExt;

pub(crate) async fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("file needs a parent directory")?;
    let mut directory = tokio::fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    directory.mode(0o700);
    directory.create(parent).await?;
    let temp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .context("file name missing")?
            .to_string_lossy(),
        std::process::id()
    ));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&temp)
        .await
        .context("create atomic write; another write may be active")?;
    let result = async {
        file.write_all(bytes).await?;
        file.sync_all().await?;
        tokio::fs::rename(&temp, path).await?;
        anyhow::Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result
}

pub(crate) async fn read_private(path: &Path) -> Result<Vec<u8>> {
    let metadata = tokio::fs::symlink_metadata(path).await?;
    if !metadata.is_file() {
        bail!("credential must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("credential file must be owner-only (chmod 600)");
        }
    }
    if metadata.len() > 1024 * 1024 {
        bail!("credential file is too large");
    }
    Ok(tokio::fs::read(path).await?)
}

#[derive(Debug, Clone)]
pub(crate) struct Credentials {
    vault: crate::vault::Vault,
    name: String,
    binding: String,
}

impl Credentials {
    pub(crate) fn new(vault: crate::vault::Vault, name: &str, url: &str) -> Self {
        Self {
            vault,
            name: name.to_owned(),
            binding: format!("{name}|{url}"),
        }
    }
}

#[async_trait::async_trait]
impl CredentialStore for Credentials {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        let Some(bytes) = self
            .vault
            .read(&self.name, &self.binding)
            .await
            .map_err(auth_error)?
        else {
            return Ok(None);
        };
        serde_json::from_slice(bytes.as_slice())
            .map(Some)
            .map_err(auth_error)
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let bytes = zeroize::Zeroizing::new(serde_json::to_vec(&credentials).map_err(auth_error)?);
        self.vault
            .write(&self.name, &self.binding, &bytes)
            .await
            .map_err(auth_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.vault.remove(&self.name).await.map_err(auth_error)
    }

    async fn acquire_refresh_guard(
        &self,
    ) -> Result<Option<rmcp::transport::auth::CredentialRefreshGuard>, AuthError> {
        let guard = self.vault.lock(&self.name).await.map_err(auth_error)?;
        Ok(Some(rmcp::transport::auth::CredentialRefreshGuard::new(
            guard,
        )))
    }
}

fn auth_error(error: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

pub(crate) async fn lock(path: &Path) -> Result<std::fs::File> {
    let parent = path.parent().context("lock directory missing")?;
    let mut directory = tokio::fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    directory.mode(0o700);
    directory.create(parent).await?;
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(path).await?.into_std().await;
    for _ in 0..200 {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    bail!("another credential or configuration operation is active")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn durable_owner_only_atomic_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested/token");
        write_private(&path, b"first").await.unwrap();
        write_private(&path, b"second").await.unwrap();
        assert_eq!(read_private(&path).await.unwrap(), b"second");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_private(&path).await.is_err());
        }
    }
}
