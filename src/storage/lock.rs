use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(5);

const LOCK_POLL: Duration = Duration::from_millis(25);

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
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() >= deadline => {
                break;
            }
            Err(std::fs::TryLockError::WouldBlock) => tokio::time::sleep(LOCK_POLL).await,
        }
    }

    bail!("another credential or configuration operation is active; wait and retry")
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn lock_gives_up_after_its_wait() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("name.lock");
        let _held = lock(&path, LOCK_WAIT).await.unwrap();

        assert!(lock(&path, Duration::from_millis(100)).await.is_err());
    }
}
