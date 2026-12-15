use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use zeroize::Zeroizing;

use super::{Fingerprint, Fingerprints, SelfWrites};

pub(crate) const CREDENTIALS_FILE: &str = "credentials.json";

const CREDENTIALS_LOCK: &str = "credentials.lock";

const LOCKS_DIR: &str = "locks";

#[derive(Debug, Clone)]
pub(super) struct PlaintextStore {
    home: PathBuf,
}

impl PlaintextStore {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
        }
    }

    pub(super) async fn lock(&self, name: &str, wait: Duration) -> Result<std::fs::File> {
        crate::config::valid_name(name)?;

        crate::storage::lock(
            &self.home.join(LOCKS_DIR).join(format!("{name}.lock")),
            wait,
        )
        .await
    }

    pub(super) async fn read_string(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        crate::config::valid_name(name)?;

        let entries = self.load_entries().await?;
        let Some(value) = entries.get(name) else {
            return Ok(None);
        };

        match value {
            Value::String(text) => Ok(Some(Zeroizing::new(text.as_bytes().to_vec()))),
            _ => bail!("expected string credential for {name} in {CREDENTIALS_FILE}"),
        }
    }

    pub(super) async fn read_json(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        crate::config::valid_name(name)?;
        self.read_object(name, "credential").await
    }

    pub(super) async fn read_headers(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        crate::config::valid_name(name)?;
        self.read_object(&headers_key(name), "secret headers").await
    }

    pub(super) async fn write_string(&self, name: &str, plaintext: &[u8]) -> Result<()> {
        crate::config::valid_name(name)?;

        let text = std::str::from_utf8(plaintext).context("credential must be valid UTF-8")?;
        self.set_entry(name, Value::String(text.to_owned())).await
    }

    pub(super) async fn write_json(
        &self,
        name: &str,
        value: &Value,
        self_writes: Option<&SelfWrites>,
    ) -> Result<()> {
        crate::config::valid_name(name)?;

        if !value.is_object() {
            bail!("structured credential for {name} must be a JSON object");
        }

        let fingerprint = fingerprint_value(value)?;
        if let Some(tracker) = self_writes {
            tracker.record(name, fingerprint);
        }
        if let Err(error) = self.set_entry(name, value.clone()).await {
            if let Some(tracker) = self_writes {
                tracker.forget(name, &fingerprint);
            }
            return Err(error);
        }

        Ok(())
    }

    pub(super) async fn write_headers(&self, name: &str, value: &Value) -> Result<()> {
        crate::config::valid_name(name)?;
        if !value.is_object() {
            bail!("secret headers for {name} must be a JSON object");
        }
        self.set_entry(&headers_key(name), value.clone()).await
    }

    pub(super) async fn remove_primary(&self, name: &str) -> Result<()> {
        crate::config::valid_name(name)?;
        self.remove_keys(&[name]).await
    }

    pub(super) async fn remove(&self, name: &str) -> Result<()> {
        crate::config::valid_name(name)?;
        let headers = headers_key(name);
        self.remove_keys(&[name, headers.as_str()]).await
    }

    pub(super) async fn fingerprints(&self, names: &BTreeSet<String>) -> Result<Fingerprints> {
        if names.is_empty() {
            return Ok(Fingerprints::default());
        }

        for name in names {
            crate::config::valid_name(name)?;
        }

        let bytes = match crate::storage::read_private_if_exists(&self.path()).await {
            Ok(Some(bytes)) => Zeroizing::new(bytes),
            Ok(None) => return Ok(Fingerprints::default()),
            Err(_) => {
                return Ok(Fingerprints {
                    unreadable: names.clone(),
                    ..Fingerprints::default()
                });
            }
        };

        let entries = parse_entries(&bytes)?;
        let mut result = Fingerprints::default();
        for name in names {
            if let Some(value) = entries.get(name) {
                result
                    .entries
                    .insert(name.clone(), fingerprint_value(value)?);
            }
            if let Some(value) = entries.get(&headers_key(name)) {
                result
                    .headers
                    .insert(name.clone(), fingerprint_value(value)?);
            }
        }

        Ok(result)
    }

    fn path(&self) -> PathBuf {
        self.home.join(CREDENTIALS_FILE)
    }

    async fn load_entries(&self) -> Result<BTreeMap<String, Value>> {
        let Some(bytes) = crate::storage::read_private_if_exists(&self.path()).await? else {
            return Ok(BTreeMap::new());
        };
        let bytes = Zeroizing::new(bytes);

        parse_entries(&bytes)
    }

    async fn read_object(
        &self,
        key: &str,
        kind: &'static str,
    ) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let entries = self.load_entries().await?;
        let Some(value) = entries.get(key) else {
            return Ok(None);
        };

        match value {
            Value::Object(_) => Ok(Some(Zeroizing::new(serde_json::to_vec(value)?))),
            _ => bail!("expected JSON object {kind} for {key} in {CREDENTIALS_FILE}"),
        }
    }

    async fn set_entry(&self, key: &str, value: Value) -> Result<()> {
        let _guard =
            crate::storage::lock(&self.home.join(CREDENTIALS_LOCK), crate::storage::LOCK_WAIT)
                .await?;

        let mut entries = self.load_entries().await?;
        entries.insert(key.to_owned(), value);
        self.write_entries(&entries).await
    }

    async fn remove_keys(&self, keys: &[&str]) -> Result<()> {
        let _guard =
            crate::storage::lock(&self.home.join(CREDENTIALS_LOCK), crate::storage::LOCK_WAIT)
                .await?;

        let mut entries = self.load_entries().await?;
        let mut changed = false;
        for key in keys {
            if entries.remove(*key).is_some() {
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }

        self.write_entries(&entries).await
    }

    async fn write_entries(&self, entries: &BTreeMap<String, Value>) -> Result<()> {
        let mut serialized = Zeroizing::new(serde_json::to_vec_pretty(&entries)?);
        serialized.push(b'\n');
        crate::storage::write_private(&self.path(), &serialized).await
    }
}

fn headers_key(name: &str) -> String {
    format!("{name}.headers")
}

fn parse_entries(bytes: &[u8]) -> Result<BTreeMap<String, Value>> {
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("invalid JSON in {CREDENTIALS_FILE}"))
}

fn fingerprint_value(value: &Value) -> Result<Fingerprint> {
    let bytes = Zeroizing::new(serde_json::to_vec(value)?);
    Ok(super::sha256(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stores_strings_and_json_objects_in_owner_only_credentials_json() {
        let directory = tempfile::tempdir().unwrap();
        let store = PlaintextStore::new(directory.path());

        assert!(store.read_string("endurance").await.unwrap().is_none());

        store
            .write_string("endurance", b"bearer-token-123")
            .await
            .unwrap();
        store
            .write_string("json-like-bearer", b"{\"raw\":true}")
            .await
            .unwrap();
        store
            .write_json(
                "stdio-server",
                &serde_json::json!({"API_KEY": "secret-env"}),
                None,
            )
            .await
            .unwrap();

        assert!(!directory.path().join("vault").exists());
        let file = directory.path().join(CREDENTIALS_FILE);
        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(parsed["endurance"], "bearer-token-123");
        assert_eq!(parsed["json-like-bearer"], "{\"raw\":true}");
        assert_eq!(parsed["stdio-server"]["API_KEY"], "secret-env");

        assert_eq!(
            store
                .read_string("endurance")
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"bearer-token-123"
        );
        assert!(store.read_json("endurance").await.is_err());
        assert!(store.read_string("stdio-server").await.is_err());
        assert_eq!(
            store
                .read_string("json-like-bearer")
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"{\"raw\":true}"
        );
        let stdio: BTreeMap<String, String> = serde_json::from_slice(
            store
                .read_json("stdio-server")
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        assert_eq!(stdio.get("API_KEY").map(String::as_str), Some("secret-env"));

        store.remove("endurance").await.unwrap();
        store.remove("endurance").await.unwrap();
        assert!(store.read_string("endurance").await.unwrap().is_none());
        assert!(store.read_json("stdio-server").await.unwrap().is_some());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(store.read_json("stdio-server").await.is_err());
        }
    }

    #[tokio::test]
    async fn concurrent_writes_preserve_all_entries() {
        let directory = tempfile::tempdir().unwrap();
        let store = PlaintextStore::new(directory.path());

        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..12 {
            let store = store.clone();
            tasks.spawn(async move {
                let name = format!("server-{index}");
                let secret = format!("token-{index}");
                store.write_string(&name, secret.as_bytes()).await.unwrap();
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }

        for index in 0..12 {
            let name = format!("server-{index}");
            let expected = format!("token-{index}");
            assert_eq!(
                store.read_string(&name).await.unwrap().unwrap().as_slice(),
                expected.as_bytes()
            );
        }
    }

    #[tokio::test]
    async fn per_server_lock_does_not_deadlock_writes() {
        let directory = tempfile::tempdir().unwrap();
        let store = PlaintextStore::new(directory.path());

        let _guard = store
            .lock("vercel", crate::storage::LOCK_WAIT)
            .await
            .unwrap();
        store
            .write_json("vercel", &serde_json::json!({"access_token": "tok"}), None)
            .await
            .unwrap();
        assert!(store.read_json("vercel").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn rejects_invalid_json_entry_types() {
        let directory = tempfile::tempdir().unwrap();
        let store = PlaintextStore::new(directory.path());
        crate::storage::write_private(&directory.path().join(CREDENTIALS_FILE), b"{\"bad\": 42}\n")
            .await
            .unwrap();

        assert!(store.read_string("bad").await.is_err());
        assert!(store.read_json("bad").await.is_err());
        assert!(
            store
                .write_json("bad", &serde_json::json!("not-an-object"), None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn load_entries_sanitizes_malformed_json_errors() {
        let directory = tempfile::tempdir().unwrap();
        let store = PlaintextStore::new(directory.path());
        let secret = "ghp_top_level_secret_value";
        crate::storage::write_private(
            &directory.path().join(CREDENTIALS_FILE),
            format!("\"{secret}\"").as_bytes(),
        )
        .await
        .unwrap();

        let read_err = store.read_string("alpha").await.unwrap_err();
        let read_msg = format!("{read_err:#}");
        assert!(read_msg.contains("invalid JSON in credentials.json"));
        assert!(!read_msg.contains(secret));

        let names = BTreeSet::from(["alpha".to_owned()]);
        let fp_err = store.fingerprints(&names).await.unwrap_err();
        let fp_msg = format!("{fp_err:#}");
        assert!(fp_msg.contains("invalid JSON in credentials.json"));
        assert!(!fp_msg.contains(secret));
    }

    #[tokio::test]
    async fn fingerprints_marks_names_unreadable_on_private_file_violations() {
        let directory = tempfile::tempdir().unwrap();
        let store = PlaintextStore::new(directory.path());
        store.write_string("alpha", b"tok-alpha").await.unwrap();
        store.write_string("beta", b"tok-beta").await.unwrap();

        let names = BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]);
        let healthy = store.fingerprints(&names).await.unwrap();
        assert_eq!(healthy.entries.len(), 2);
        assert!(healthy.unreadable.is_empty());

        let file = directory.path().join(CREDENTIALS_FILE);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
            let widened = store.fingerprints(&names).await.unwrap();
            assert!(widened.entries.is_empty());
            assert_eq!(widened.unreadable, names);

            let target = directory.path().join("target.json");
            crate::storage::write_private(&target, b"{\"alpha\":\"tok\"}")
                .await
                .unwrap();
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(&target, &file).unwrap();
            let symlinked = store.fingerprints(&names).await.unwrap();
            assert!(symlinked.entries.is_empty());
            assert_eq!(symlinked.unreadable, names);
        }

        let _ = std::fs::remove_file(&file);
        std::fs::create_dir(&file).unwrap();
        let dir_result = store.fingerprints(&names).await.unwrap();
        assert!(dir_result.entries.is_empty());
        assert_eq!(dir_result.unreadable, names);
    }
}
