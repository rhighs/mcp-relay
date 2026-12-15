mod encrypted;
mod plaintext;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub(crate) use encrypted::{has_encrypted_entries, keygen};
pub(crate) use plaintext::CREDENTIALS_FILE;

use crate::config::Credentials;

pub(crate) type Fingerprint = [u8; 32];

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Fingerprints {
    pub(crate) entries: BTreeMap<String, Fingerprint>,
    pub(crate) unreadable: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FingerprintState {
    Missing,
    Present(Fingerprint),
    Unreadable,
}

impl Fingerprints {
    fn state(&self, name: &str) -> FingerprintState {
        if let Some(fingerprint) = self.entries.get(name) {
            FingerprintState::Present(*fingerprint)
        } else if self.unreadable.contains(name) {
            FingerprintState::Unreadable
        } else {
            FingerprintState::Missing
        }
    }

    pub(crate) fn invalidated(&self, next: &Self, name: &str, vault: &Vault) -> bool {
        let old = self.state(name);
        let new = next.state(name);
        if old == new {
            return false;
        }
        !matches!(new, FingerprintState::Present(fp) if vault.consume_self_write(name, &fp))
    }
}

const MAX_SELF_WRITES: usize = 16;

pub(crate) fn sha256(bytes: &[u8]) -> Fingerprint {
    Sha256::digest(bytes).into()
}

#[derive(Debug, Clone, Default)]
pub(super) struct SelfWrites(Arc<Mutex<HashMap<String, Vec<Fingerprint>>>>);

impl SelfWrites {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Vec<Fingerprint>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn record(&self, name: &str, fingerprint: Fingerprint) {
        let mut writes = self.lock();
        let entry = writes.entry(name.to_owned()).or_default();
        if !entry.contains(&fingerprint) {
            if entry.len() >= MAX_SELF_WRITES {
                entry.remove(0);
            }
            entry.push(fingerprint);
        }
    }

    pub(super) fn forget(&self, name: &str, fingerprint: &Fingerprint) {
        let mut writes = self.lock();
        if let Some(entry) = writes.get_mut(name) {
            entry.retain(|item| item != fingerprint);
            if entry.is_empty() {
                writes.remove(name);
            }
        }
    }

    pub(super) fn clear(&self, name: &str) {
        self.lock().remove(name);
    }

    pub(super) fn consume(&self, name: &str, fingerprint: &Fingerprint) -> bool {
        let mut writes = self.lock();
        let Some(entry) = writes.get_mut(name) else {
            return false;
        };
        let Some(position) = entry.iter().position(|item| item == fingerprint) else {
            return false;
        };
        entry.drain(..=position);
        if entry.is_empty() {
            writes.remove(name);
        }
        true
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Vault {
    backend: Backend,
    self_writes: SelfWrites,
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

        Ok(Self {
            backend,
            self_writes: SelfWrites::default(),
        })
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
            Backend::Encrypted(vault) => vault.write(name, binding, plaintext, None).await,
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
                vault
                    .write(name, binding, &bytes, Some(&self.self_writes))
                    .await
            }
            Backend::Plaintext(store) => {
                store.write_json(name, value, Some(&self.self_writes)).await
            }
        }
    }

    pub(crate) async fn remove(&self, name: &str) -> Result<()> {
        self.self_writes.clear(name);
        match &self.backend {
            Backend::Encrypted(vault) => vault.remove(name).await,
            Backend::Plaintext(store) => store.remove(name).await,
        }
    }

    pub(crate) async fn fingerprints(&self, names: &BTreeSet<String>) -> Result<Fingerprints> {
        match &self.backend {
            Backend::Encrypted(vault) => vault.fingerprints(names).await,
            Backend::Plaintext(store) => store.fingerprints(names).await,
        }
    }

    fn consume_self_write(&self, name: &str, fingerprint: &Fingerprint) -> bool {
        self.self_writes.consume(name, fingerprint)
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: std::future::Future + Send>(_: F) {}

    assert_send_sync::<Vault>();
    let _ = |home: &Path, storage: Credentials, key_file: Option<&Path>| {
        assert_future_send(Vault::open(home, storage, key_file))
    };
    let _ = |vault: &Vault,
             name: &str,
             binding: &str,
             data: &[u8],
             value: &serde_json::Value,
             names: &BTreeSet<String>| {
        assert_future_send(vault.lock(name, Duration::ZERO));
        assert_future_send(vault.read_string(name, binding));
        assert_future_send(vault.read_json(name, binding));
        assert_future_send(vault.write(name, binding, data));
        assert_future_send(vault.write_json(name, binding, value));
        assert_future_send(vault.remove(name));
        assert_future_send(vault.fingerprints(names));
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

    #[tokio::test]
    async fn fingerprints_and_self_writes_track_per_upstream_changes_in_both_backends() {
        let directory = tempfile::tempdir().unwrap();
        let key = directory.path().join("key");
        keygen(&key).await.unwrap();

        let file_dir = directory.path().join("file");
        let enc_dir = directory.path().join("enc");
        for (home, storage, key_file) in [
            (file_dir.as_path(), Credentials::File, None),
            (enc_dir.as_path(), Credentials::Vault, Some(key.as_path())),
        ] {
            let daemon = Vault::open(home, storage, key_file).await.unwrap();
            let external = Vault::open(home, storage, key_file).await.unwrap();
            let names = BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]);

            let empty = daemon.fingerprints(&names).await.unwrap();
            assert!(empty.entries.is_empty() && empty.unreadable.is_empty());

            external.write("alpha", "alpha|b", b"tok-1").await.unwrap();
            external.write("beta", "beta|b", b"tok-beta").await.unwrap();
            let first = daemon.fingerprints(&names).await.unwrap();
            assert_eq!(first.entries.len(), 2);
            assert!(first.unreadable.is_empty());
            assert!(!daemon.consume_self_write("alpha", &first.entries["alpha"]));

            external.write("alpha", "alpha|b", b"tok-2").await.unwrap();
            let rotated = daemon.fingerprints(&names).await.unwrap();
            assert_ne!(rotated.entries["alpha"], first.entries["alpha"]);
            assert_eq!(rotated.entries["beta"], first.entries["beta"]);

            daemon
                .write_json(
                    "alpha",
                    "alpha|b",
                    &serde_json::json!({"access_token": "refreshed"}),
                )
                .await
                .unwrap();
            let refreshed = daemon.fingerprints(&names).await.unwrap();
            assert_ne!(refreshed.entries["alpha"], rotated.entries["alpha"]);
            assert!(daemon.consume_self_write("alpha", &refreshed.entries["alpha"]));
            assert!(!daemon.consume_self_write("alpha", &refreshed.entries["alpha"]));

            daemon
                .write_json(
                    "alpha",
                    "alpha|b",
                    &serde_json::json!({"access_token": "pending"}),
                )
                .await
                .unwrap();
            let before_remove = daemon.fingerprints(&names).await.unwrap();
            daemon.remove("alpha").await.unwrap();
            assert!(!daemon.consume_self_write("alpha", &before_remove.entries["alpha"]));

            let after_remove = daemon.fingerprints(&names).await.unwrap();
            assert!(!after_remove.entries.contains_key("alpha"));
            assert_eq!(after_remove.entries["beta"], first.entries["beta"]);
        }
    }
}
