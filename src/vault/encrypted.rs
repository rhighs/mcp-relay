use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use zeroize::Zeroizing;

use super::{Fingerprints, SelfWrites};

const MAGIC: &[u8] = b"MCPV1";

const NONCE_LENGTH: usize = 24;

const KEY_LENGTH: usize = 32;

const TAG_LENGTH: usize = 16;

#[cfg(any(target_os = "macos", windows))]
const KEYCHAIN_LOCK_WAIT: Duration = Duration::from_secs(120);

#[cfg(target_os = "macos")]
const KEYSTORE_FAILURE: &str = "cannot access macOS Keychain; unlock it and retry";

#[cfg(windows)]
const KEYSTORE_FAILURE: &str = "cannot access Windows Credential Manager; unlock it and retry";

#[derive(Clone)]
pub(super) struct EncryptedVault {
    directory: PathBuf,
    key: Arc<Zeroizing<[u8; KEY_LENGTH]>>,
}

impl fmt::Debug for EncryptedVault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EncryptedVault")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl EncryptedVault {
    pub(super) async fn lock(&self, name: &str, wait: Duration) -> Result<std::fs::File> {
        crate::config::valid_name(name)?;

        crate::storage::lock(&self.directory.join(format!("{name}.lock")), wait).await
    }

    pub(super) async fn open(home: &Path, key_file: Option<&Path>) -> Result<Self> {
        let key = match key_file {
            Some(path) => {
                let bytes = Zeroizing::new(crate::storage::read_private(path).await?);
                Zeroizing::new(
                    <[u8; KEY_LENGTH]>::try_from(bytes.as_slice())
                        .context("vault key must contain exactly 32 raw bytes")?,
                )
            }
            None => {
                #[cfg(any(target_os = "macos", windows))]
                let _guard =
                    crate::storage::lock(&home.join("keychain.lock"), KEYCHAIN_LOCK_WAIT).await?;

                let account = home.to_string_lossy().into_owned();
                let directory = home.join("vault");
                tokio::task::spawn_blocking(move || platform_key(&account, &directory)).await??
            }
        };

        Ok(Self {
            directory: home.join("vault"),
            key: Arc::new(key),
        })
    }

    pub(super) async fn read(
        &self,
        name: &str,
        binding: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>> {
        crate::config::valid_name(name)?;
        self.read_path(&self.primary_path(name), binding).await
    }

    pub(super) async fn read_headers(
        &self,
        name: &str,
        binding: &str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>> {
        crate::config::valid_name(name)?;
        self.read_path(&self.headers_path(name), &headers_binding(binding))
            .await
    }

    pub(super) async fn write(
        &self,
        name: &str,
        binding: &str,
        plaintext: &[u8],
        self_writes: Option<&SelfWrites>,
    ) -> Result<()> {
        crate::config::valid_name(name)?;

        let encrypted = self.encrypt(plaintext, binding)?;
        let fingerprint = super::sha256(&encrypted);
        if let Some(tracker) = self_writes {
            tracker.record(name, fingerprint);
        }
        if let Err(error) =
            crate::storage::write_private(&self.primary_path(name), &encrypted).await
        {
            if let Some(tracker) = self_writes {
                tracker.forget(name, &fingerprint);
            }
            return Err(error);
        }

        Ok(())
    }

    pub(super) async fn write_headers(
        &self,
        name: &str,
        binding: &str,
        plaintext: &[u8],
    ) -> Result<()> {
        crate::config::valid_name(name)?;

        let encrypted = self.encrypt(plaintext, &headers_binding(binding))?;
        crate::storage::write_private(&self.headers_path(name), &encrypted).await
    }

    pub(super) async fn remove_primary(&self, name: &str) -> Result<()> {
        crate::config::valid_name(name)?;
        remove_if_exists(&self.primary_path(name)).await
    }

    pub(super) async fn remove(&self, name: &str) -> Result<()> {
        crate::config::valid_name(name)?;
        remove_if_exists(&self.primary_path(name)).await?;
        remove_if_exists(&self.headers_path(name)).await
    }

    pub(super) async fn fingerprints(&self, names: &BTreeSet<String>) -> Result<Fingerprints> {
        let mut result = Fingerprints::default();
        for name in names {
            crate::config::valid_name(name)?;
            match crate::storage::read_private_if_exists(&self.primary_path(name)).await {
                Ok(Some(bytes)) => {
                    result.entries.insert(name.clone(), super::sha256(&bytes));
                }
                Ok(None) => {}
                Err(_) => {
                    result.unreadable.insert(name.clone());
                }
            }
            match crate::storage::read_private_if_exists(&self.headers_path(name)).await {
                Ok(Some(bytes)) => {
                    result.headers.insert(name.clone(), super::sha256(&bytes));
                }
                Ok(None) => {}
                Err(_) => {
                    result.unreadable.insert(name.clone());
                }
            }
        }

        Ok(result)
    }

    fn primary_path(&self, name: &str) -> PathBuf {
        self.directory.join(format!("{name}.enc"))
    }

    fn headers_path(&self, name: &str) -> PathBuf {
        self.directory.join(format!("{name}.headers.enc"))
    }

    async fn read_path(&self, path: &Path, binding: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let Some(bytes) = crate::storage::read_private_if_exists(path).await? else {
            return Ok(None);
        };
        Ok(Some(Zeroizing::new(self.decrypt(&bytes, binding)?)))
    }

    fn encrypt(&self, plaintext: &[u8], binding: &str) -> Result<Vec<u8>> {
        let cipher = XChaCha20Poly1305::new_from_slice(self.key.as_ref().as_ref())
            .map_err(|_| anyhow::anyhow!("invalid vault key"))?;

        let mut nonce = [0_u8; NONCE_LENGTH];
        getrandom::fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;

        let encrypted = cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: binding.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("vault encryption failed"))?;

        Ok([MAGIC, &nonce, &encrypted].concat())
    }

    fn decrypt(&self, bytes: &[u8], binding: &str) -> Result<Vec<u8>> {
        if bytes.len() < MAGIC.len() + NONCE_LENGTH + TAG_LENGTH || !bytes.starts_with(MAGIC) {
            bail!("invalid encrypted vault entry");
        }

        let cipher = XChaCha20Poly1305::new_from_slice(self.key.as_ref().as_ref())
            .map_err(|_| anyhow::anyhow!("invalid vault key"))?;

        cipher
            .decrypt(
                XNonce::from_slice(&bytes[MAGIC.len()..MAGIC.len() + NONCE_LENGTH]),
                Payload {
                    msg: &bytes[MAGIC.len() + NONCE_LENGTH..],
                    aad: binding.as_bytes(),
                },
            )
            .map_err(|_| {
                anyhow::anyhow!(
                    "vault authentication failed: wrong key, changed upstream configuration, or tampered entry"
                )
            })
    }
}

fn headers_binding(binding: &str) -> String {
    format!("{binding}|headers")
}

async fn remove_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) async fn keygen(path: &Path) -> Result<()> {
    let mut key = Zeroizing::new([0_u8; KEY_LENGTH]);
    getrandom::fill(key.as_mut())
        .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;

    crate::storage::write_private_new(path, key.as_ref()).await
}

pub(crate) fn has_encrypted_entries(home: &Path) -> Result<bool> {
    directory_has_encrypted_entries(&home.join("vault"))
}

fn directory_has_encrypted_entries(directory: &Path) -> Result<bool> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };

    for entry in entries {
        if entry?
            .path()
            .extension()
            .is_some_and(|extension| extension == "enc")
        {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(any(target_os = "macos", windows))]
fn platform_key(account: &str, directory: &Path) -> Result<Zeroizing<[u8; KEY_LENGTH]>> {
    let entry = keyring::Entry::new("to.superaligned.mcp-relay.vault", account)?;

    match entry.get_secret() {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            let key = <[u8; KEY_LENGTH]>::try_from(bytes.as_slice())
                .context("invalid stored vault key")?;
            Ok(Zeroizing::new(key))
        }
        Err(keyring::Error::NoEntry) => {
            refuse_key_for_existing_entries(account, directory)?;

            let mut key = Zeroizing::new([0_u8; KEY_LENGTH]);
            getrandom::fill(key.as_mut())
                .map_err(|_| anyhow::anyhow!("secure random source unavailable"))?;
            entry.set_secret(key.as_ref())?;

            Ok(key)
        }
        Err(error) => Err(error).context(KEYSTORE_FAILURE),
    }
}

#[cfg(any(target_os = "macos", windows, test))]
fn refuse_key_for_existing_entries(account: &str, directory: &Path) -> Result<()> {
    if directory_has_encrypted_entries(directory)? {
        bail!(
            "no stored vault key exists for {account}, but {} already holds encrypted credentials; use the exact --home spelling the vault was created with",
            directory.display()
        );
    }

    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_key(_account: &str, _directory: &Path) -> Result<Zeroizing<[u8; KEY_LENGTH]>> {
    bail!(
        "vault key file required on this platform; create one with mcp-relay keygen and pass --vault-key-file or set MCP_RELAY_VAULT_KEY_FILE"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::{any, proptest};

    fn vault(key: u8) -> EncryptedVault {
        EncryptedVault {
            directory: PathBuf::new(),
            key: Arc::new(Zeroizing::new([key; KEY_LENGTH])),
        }
    }

    proptest! {
        #[test]
        fn encrypted_round_trip(bytes in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let vault = vault(42);
            let ciphertext = vault.encrypt(&bytes, "vercel|https://mcp.vercel.com").unwrap();
            proptest::prop_assert_eq!(vault.decrypt(&ciphertext, "vercel|https://mcp.vercel.com").unwrap(), bytes);
        }

        #[test]
        fn untrusted_ciphertext_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let _ = vault(42).decrypt(&bytes, "binding");
        }
    }

    #[test]
    fn rejects_wrong_key_changed_binding_and_tampering() {
        let vault = vault(42);
        let mut ciphertext = vault.encrypt(b"test-secret-value", "name|url").unwrap();

        assert!(
            super::tests::vault(43)
                .decrypt(&ciphertext, "name|url")
                .is_err()
        );
        assert!(vault.decrypt(&ciphertext, "other|url").is_err());
        assert_ne!(
            ciphertext,
            vault.encrypt(b"test-secret-value", "name|url").unwrap()
        );

        let last = ciphertext.len() - 1;
        ciphertext[last] ^= 1;
        assert!(vault.decrypt(&ciphertext, "name|url").is_err());
    }

    #[tokio::test]
    async fn credentials_survive_reopening_without_plaintext_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let key_path = directory.path().join("key");
        keygen(&key_path).await.unwrap();

        let vault = EncryptedVault::open(directory.path(), Some(&key_path))
            .await
            .unwrap();
        vault
            .write("test", "url", b"very-secret-token", None)
            .await
            .unwrap();

        let stored = tokio::fs::read(directory.path().join("vault/test.enc"))
            .await
            .unwrap();
        assert!(
            !stored
                .windows(17)
                .any(|bytes| bytes == b"very-secret-token")
        );
        drop(vault);

        let reopened = EncryptedVault::open(directory.path(), Some(&key_path))
            .await
            .unwrap();
        assert_eq!(
            reopened
                .read("test", "url")
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"very-secret-token"
        );

        reopened.remove("test").await.unwrap();
        reopened.remove("test").await.unwrap();
        assert!(reopened.read("test", "url").await.unwrap().is_none());
        assert!(keygen(&key_path).await.is_err());
    }

    #[test]
    fn new_keychain_key_is_refused_when_the_vault_already_holds_entries() {
        let directory = tempfile::tempdir().unwrap();
        let vault = directory.path().join("vault");
        assert!(refuse_key_for_existing_entries("/home", &vault).is_ok());

        std::fs::create_dir(&vault).unwrap();
        std::fs::write(vault.join("name.lock"), b"").unwrap();
        std::fs::write(vault.join(".name.enc.1.00.tmp"), b"").unwrap();
        assert!(refuse_key_for_existing_entries("/home", &vault).is_ok());

        std::fs::write(vault.join("name.enc"), b"").unwrap();
        let error = refuse_key_for_existing_entries("/home", &vault).unwrap_err();
        assert!(error.to_string().contains("--home spelling"));
    }
}
