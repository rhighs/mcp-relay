mod encrypted;
mod plaintext;
#[cfg(test)]
mod tests;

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
    pub(crate) headers: BTreeMap<String, Fingerprint>,
    pub(crate) unreadable: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FingerprintState {
    Missing,
    Present(Fingerprint),
    Unreadable,
}

impl Fingerprints {
    fn primary_state(&self, name: &str) -> FingerprintState {
        if let Some(fingerprint) = self.entries.get(name) {
            FingerprintState::Present(*fingerprint)
        } else if self.unreadable.contains(name) {
            FingerprintState::Unreadable
        } else {
            FingerprintState::Missing
        }
    }

    fn headers_state(&self, name: &str) -> FingerprintState {
        if let Some(fingerprint) = self.headers.get(name) {
            FingerprintState::Present(*fingerprint)
        } else if self.unreadable.contains(name) {
            FingerprintState::Unreadable
        } else {
            FingerprintState::Missing
        }
    }

    pub(crate) fn invalidated(&self, next: &Self, name: &str, vault: &Vault) -> bool {
        let old_primary = self.primary_state(name);
        let new_primary = next.primary_state(name);
        let primary_changed = old_primary != new_primary
            && !matches!(new_primary, FingerprintState::Present(fp) if vault.consume_self_write(name, &fp));
        let headers_changed = self.headers_state(name) != next.headers_state(name);
        primary_changed || headers_changed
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

    pub(crate) async fn read_headers(
        &self,
        name: &str,
        binding: &str,
    ) -> Result<Option<BTreeMap<String, String>>> {
        let bytes = match &self.backend {
            Backend::Encrypted(vault) => vault.read_headers(name, binding).await?,
            Backend::Plaintext(store) => store.read_headers(name).await?,
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let headers: BTreeMap<String, String> = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("invalid secret headers for {name}"))?;
        Ok(Some(headers))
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

    pub(crate) async fn write_headers(
        &self,
        name: &str,
        binding: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<()> {
        let value = serde_json::to_value(headers)?;
        match &self.backend {
            Backend::Encrypted(vault) => {
                let bytes = Zeroizing::new(serde_json::to_vec(&value)?);
                vault.write_headers(name, binding, &bytes).await
            }
            Backend::Plaintext(store) => store.write_headers(name, &value).await,
        }
    }

    pub(crate) async fn remove_primary(&self, name: &str) -> Result<()> {
        self.self_writes.clear(name);
        match &self.backend {
            Backend::Encrypted(vault) => vault.remove_primary(name).await,
            Backend::Plaintext(store) => store.remove_primary(name).await,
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
             headers: &BTreeMap<String, String>,
             names: &BTreeSet<String>| {
        assert_future_send(vault.lock(name, Duration::ZERO));
        assert_future_send(vault.read_string(name, binding));
        assert_future_send(vault.read_json(name, binding));
        assert_future_send(vault.read_headers(name, binding));
        assert_future_send(vault.write(name, binding, data));
        assert_future_send(vault.write_json(name, binding, value));
        assert_future_send(vault.write_headers(name, binding, headers));
        assert_future_send(vault.remove_primary(name));
        assert_future_send(vault.remove(name));
        assert_future_send(vault.fingerprints(names));
    };
};
