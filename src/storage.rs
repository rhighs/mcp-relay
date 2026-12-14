use std::path::Path;
use std::time::Duration;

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
        ".{}.{}.{}.tmp",
        path.file_name()
            .context("file name missing")?
            .to_string_lossy(),
        std::process::id(),
        random_hex()?
    ));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(&temp).await.context("create atomic write")?;
    let result = async {
        let mut file = file;
        file.write_all(bytes).await?;
        file.sync_all().await?;
        drop(file);
        rename(&temp, path).await?;
        #[cfg(unix)]
        tokio::fs::File::open(parent).await?.sync_all().await?;
        anyhow::Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result
}

fn random_hex() -> Result<String> {
    let mut random = [0_u8; 8];
    getrandom::fill(&mut random)
        .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

async fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempts = 0;
    loop {
        match tokio::fs::rename(from, to).await {
            Err(err)
                if cfg!(windows)
                    && attempts < 20
                    && (err.kind() == std::io::ErrorKind::PermissionDenied
                        || err.raw_os_error() == Some(32)) =>
            {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            res => return res,
        }
    }
}

#[cfg(not(windows))]
pub(crate) async fn replace_exe(staged: &Path, dst: &Path) -> Result<()> {
    Ok(tokio::fs::rename(staged, dst).await?)
}

#[cfg(windows)]
pub(crate) async fn replace_exe(staged: &Path, dst: &Path) -> Result<()> {
    let dir = dst.parent().context("binary has no parent directory")?;
    let prefix = format!(
        "{}.old-",
        dst.file_stem()
            .context("binary has no name")?
            .to_string_lossy()
    );
    sweep(dir, &prefix).await;
    let old = dir.join(format!("{prefix}{}.exe", random_hex()?));
    let moved = match rename(dst, &old).await {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if let Err(err) = rename(staged, dst).await {
        if moved && let Err(rollback) = rename(&old, dst).await {
            bail!(
                "replace failed ({err}); rollback of {} failed ({rollback})",
                old.display()
            );
        }
        return Err(err.into());
    }
    sweep(dir, &prefix).await;
    Ok(())
}

#[cfg(windows)]
async fn sweep(dir: &Path, prefix: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(prefix) && name.ends_with(".exe") {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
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

const LOCK_POLL: Duration = Duration::from_millis(25);

const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(300);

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
        let guard = self
            .vault
            .lock(&self.name, REFRESH_LOCK_WAIT)
            .await
            .map_err(auth_error)?;
        Ok(Some(rmcp::transport::auth::CredentialRefreshGuard::new(
            guard,
        )))
    }
}

fn auth_error(error: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(5);

pub(crate) async fn lock(path: &Path, wait: Duration) -> Result<std::fs::File> {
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
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error)
                if error.kind() != std::io::ErrorKind::WouldBlock
                    && error.raw_os_error() != fs2::lock_contended_error().raw_os_error() =>
            {
                return Err(error.into());
            }
            Err(_) if tokio::time::Instant::now() >= deadline => break,
            Err(_) => tokio::time::sleep(LOCK_POLL).await,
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
        assert_eq!(
            std::fs::read_dir(directory.path().join("nested"))
                .unwrap()
                .count(),
            1
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_private(&path).await.is_err());
        }
    }

    #[tokio::test]
    async fn stale_temp_file_from_a_crashed_writer_does_not_block_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token");
        let stale = directory
            .path()
            .join(format!(".token.{}.tmp", std::process::id()));
        std::fs::write(&stale, b"partial").unwrap();
        write_private(&path, b"fresh").await.unwrap();
        write_private(&path, b"fresher").await.unwrap();
        assert_eq!(read_private(&path).await.unwrap(), b"fresher");
    }

    #[tokio::test]
    async fn lock_waits_for_the_holder_instead_of_failing_early() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("name.lock");
        let held = lock(&path, LOCK_WAIT).await.unwrap();
        let waiter = tokio::spawn({
            let path = path.clone();
            async move { lock(&path, Duration::from_secs(30)).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiter.is_finished());
        drop(held);
        assert!(waiter.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn replace_exe_swaps_a_binary_that_is_held_open() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("mcp-relay.exe");
        let staged = dir.path().join("mcp-relay.new");
        std::fs::write(&dst, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        let held = std::fs::File::open(&dst).unwrap();
        replace_exe(&staged, &dst).await.unwrap();
        drop(held);
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert!(!staged.exists());
    }

    #[tokio::test]
    async fn replace_exe_restores_original_on_missing_staged_file() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("mcp-relay.exe");
        let missing = dir.path().join("missing.new");
        std::fs::write(&dst, b"old").unwrap();
        assert!(replace_exe(&missing, &dst).await.is_err());
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn replace_exe_retries_transient_sharing_violations() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("mcp-relay.exe");
        let staged = dir.path().join("mcp-relay.new");
        std::fs::write(&dst, b"old").unwrap();
        std::fs::write(&staged, b"new").unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&staged)
            .unwrap();
        let releaser = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            drop(lock);
        });
        replace_exe(&staged, &dst).await.unwrap();
        releaser.await.unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
    }

    #[tokio::test]
    async fn lock_gives_up_after_its_wait() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("name.lock");
        let _held = lock(&path, LOCK_WAIT).await.unwrap();
        assert!(lock(&path, Duration::from_millis(100)).await.is_err());
    }
}
