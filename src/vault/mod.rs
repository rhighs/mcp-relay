mod encrypted;
mod plaintext;

use std::path::Path;
use std::time::Duration;

use anyhow::{Result, bail};
use zeroize::Zeroizing;

pub(crate) use encrypted::{has_encrypted_entries, keygen};
pub(crate) use plaintext::CREDENTIALS_FILE;

use crate::config::Credentials;

#[derive(Debug, Clone)]
pub(crate) struct Vault {
    backend: Backend,
}

#[derive(Debug, Clone)]
enum Backend {
    Encrypted(encrypted::EncryptedVault),
    Plaintext(plaintext::PlaintextStore),
}

impl Vault {
    pub(crate) async fn open(
        home: &Path,
        storage: Credentials,
        key_file: Option<&Path>,
    ) -> Result<Self> {
        let backend = match storage {
            Credentials::Vault => {
                Backend::Encrypted(encrypted::EncryptedVault::open(home, key_file).await?)
            }
            Credentials::File => {
                if key_file.is_some() {
                    bail!(
                        "--vault-key-file cannot be used when credentials are stored in {CREDENTIALS_FILE}"
                    );
                }
                Backend::Plaintext(plaintext::PlaintextStore::new(home))
            }
        };

        Ok(Self { backend })
    }

    pub(crate) fn storage(&self) -> Credentials {
        match &self.backend {
            Backend::Encrypted(_) => Credentials::Vault,
            Backend::Plaintext(_) => Credentials::File,
        }
    }

    pub(crate) async fn lock(&self, name: &str, wait: Duration) -> Result<std::fs::File> {
        match &self.backend {
            Backend::Encrypted(vault) => vault.lock(name, wait).await,
            Backend::Plaintext(store) => store.lock(name, wait).await,
        }
    }

    pub(crate) async fn read_string(
        &self,
        name: &str,
        binding: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>> {
        match &self.backend {
            Backend::Encrypted(vault) => vault.read(name, binding).await,
            Backend::Plaintext(store) => store.read_string(name).await,
        }
    }

    pub(crate) async fn read_json(
        &self,
        name: &str,
        binding: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>> {
        match &self.backend {
            Backend::Encrypted(vault) => vault.read(name, binding).await,
            Backend::Plaintext(store) => store.read_json(name).await,
        }
    }

    pub(crate) async fn write(&self, name: &str, binding: &str, plaintext: &[u8]) -> Result<()> {
        match &self.backend {
            Backend::Encrypted(vault) => vault.write(name, binding, plaintext).await,
            Backend::Plaintext(store) => store.write_string(name, plaintext).await,
        }
    }

    pub(crate) async fn write_json(
        &self,
        name: &str,
        binding: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        match &self.backend {
            Backend::Encrypted(vault) => {
                let bytes = Zeroizing::new(serde_json::to_vec(value)?);
                vault.write(name, binding, &bytes).await
            }
            Backend::Plaintext(store) => store.write_json(name, value).await,
        }
    }

    pub(crate) async fn remove(&self, name: &str) -> Result<()> {
        match &self.backend {
            Backend::Encrypted(vault) => vault.remove(name).await,
            Backend::Plaintext(store) => store.remove(name).await,
        }
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: std::future::Future + Send>(_: F) {}

    assert_send_sync::<Vault>();
    let _ = |home: &Path, storage: Credentials, key_file: Option<&Path>| {
        assert_future_send(Vault::open(home, storage, key_file))
    };
    let _ = |vault: &Vault, name: &str, binding: &str, data: &[u8], value: &serde_json::Value| {
        assert_future_send(vault.lock(name, Duration::ZERO));
        assert_future_send(vault.read_string(name, binding));
        assert_future_send(vault.read_json(name, binding));
        assert_future_send(vault.write(name, binding, data));
        assert_future_send(vault.write_json(name, binding, value));
        assert_future_send(vault.remove(name));
    };
};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn file_storage_rejects_vault_key_file() {
        let directory = tempfile::tempdir().unwrap();
        let key = directory.path().join("key");

        let error = Vault::open(directory.path(), Credentials::File, Some(&key))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--vault-key-file"));
    }
}
