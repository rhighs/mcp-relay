use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use zeroize::Zeroizing;

use crate::vault::Vault;

const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(300);

const CLIENT_SECRET_FIELD: &str = "client_secret";

const TOKEN_ENDPOINT_FIELD: &str = "token_endpoint";

pub(crate) struct LoadedOAuth {
    pub(crate) credentials: StoredCredentials,
    pub(crate) client_secret: Option<Zeroizing<String>>,
    pub(crate) token_endpoint: Option<String>,
}

impl fmt::Debug for LoadedOAuth {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedOAuth")
            .field("credentials", &self.credentials)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_endpoint", &self.token_endpoint)
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct OAuthStore {
    vault: Vault,
    name: String,
    binding: String,
    client_secret: Option<Arc<Zeroizing<String>>>,
    token_endpoint: Option<String>,
}

impl fmt::Debug for OAuthStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthStore")
            .field("vault", &self.vault)
            .field("name", &self.name)
            .field("binding", &self.binding)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("token_endpoint", &self.token_endpoint)
            .finish()
    }
}

impl OAuthStore {
    pub(crate) fn new(vault: Vault, name: &str, binding: String) -> Self {
        Self {
            vault,
            name: name.to_owned(),
            binding,
            client_secret: None,
            token_endpoint: None,
        }
    }

    pub(crate) fn with_client_secret(mut self, secret: Zeroizing<String>) -> Self {
        self.client_secret = (!secret.is_empty()).then(|| Arc::new(secret));
        self
    }

    pub(crate) fn with_token_endpoint(mut self, endpoint: String) -> Self {
        self.token_endpoint = (!endpoint.trim().is_empty()).then_some(endpoint);
        self
    }

    pub(crate) async fn load_stored(&self) -> Result<Option<LoadedOAuth>, AuthError> {
        let Some(bytes) = self
            .vault
            .read_json(&self.name, &self.binding)
            .await
            .map_err(auth_error)?
        else {
            return Ok(None);
        };

        let value: serde_json::Value = serde_json::from_slice(bytes.as_slice())
            .map_err(|_| auth_error("invalid stored OAuth credentials"))?;
        let serde_json::Value::Object(mut object) = value else {
            return Err(auth_error("stored OAuth credentials must be a JSON object"));
        };

        let client_secret = match object.remove(CLIENT_SECRET_FIELD) {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(secret)) if !secret.is_empty() => {
                Some(Zeroizing::new(secret))
            }
            Some(serde_json::Value::String(_)) => None,
            Some(_) => {
                return Err(auth_error(
                    "invalid client_secret in stored OAuth credentials",
                ));
            }
        };

        let token_endpoint = match object.remove(TOKEN_ENDPOINT_FIELD) {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(endpoint)) if !endpoint.trim().is_empty() => {
                Some(endpoint)
            }
            Some(serde_json::Value::String(_)) => None,
            Some(_) => {
                return Err(auth_error(
                    "invalid token_endpoint in stored OAuth credentials",
                ));
            }
        };

        let credentials: StoredCredentials =
            serde_json::from_value(serde_json::Value::Object(object))
                .map_err(|_| auth_error("invalid stored OAuth credentials"))?;

        Ok(Some(LoadedOAuth {
            credentials,
            client_secret,
            token_endpoint,
        }))
    }
}

#[async_trait::async_trait]
impl CredentialStore for OAuthStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.load_stored().await?.map(|loaded| loaded.credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let mut value = serde_json::to_value(&credentials).map_err(auth_error)?;
        if credentials.token_response.is_some()
            && (self.client_secret.is_some() || self.token_endpoint.is_some())
        {
            let object = value
                .as_object_mut()
                .ok_or_else(|| auth_error("OAuth credentials must serialize as a JSON object"))?;
            if let Some(secret) = &self.client_secret {
                object.insert(
                    CLIENT_SECRET_FIELD.to_owned(),
                    serde_json::Value::String(secret.as_str().to_owned()),
                );
            }
            if let Some(endpoint) = &self.token_endpoint {
                object.insert(
                    TOKEN_ENDPOINT_FIELD.to_owned(),
                    serde_json::Value::String(endpoint.clone()),
                );
            }
        }

        self.vault
            .write_json(&self.name, &self.binding, &value)
            .await
            .map_err(auth_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.vault
            .remove_primary(&self.name)
            .await
            .map_err(auth_error)
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        let guard = self
            .vault
            .lock(&self.name, REFRESH_LOCK_WAIT)
            .await
            .map_err(auth_error)?;

        Ok(Some(CredentialRefreshGuard::new(guard)))
    }
}

fn auth_error(error: impl fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<LoadedOAuth>();
    assert_send_sync::<OAuthStore>();
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::config::Credentials;
    use crate::vault::keygen;

    fn sample_token_response() -> rmcp::transport::auth::OAuthTokenResponse {
        serde_json::from_value(serde_json::json!({
            "access_token": "sample-access",
            "token_type": "Bearer"
        }))
        .unwrap()
    }

    fn sample_credentials(client_id: &str, received_at: u64) -> StoredCredentials {
        StoredCredentials::new(
            client_id.to_owned(),
            Some(sample_token_response()),
            vec!["read".to_owned()],
            Some(received_at),
        )
        .with_issuer(Some("https://auth.example".to_owned()))
    }

    #[tokio::test]
    async fn persists_preserves_across_refresh_redacts_debug_and_keeps_headers_on_clear() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        keygen(&key).await.unwrap();

        for (sub, storage, key_file) in [
            ("file", Credentials::File, None),
            ("vault", Credentials::Vault, Some(key.as_path())),
        ] {
            let home = dir.path().join(sub);
            let vault = Vault::open(&home, storage, key_file).await.unwrap();
            let binding = "conf|binding".to_owned();
            let secret = "confidential-oauth-secret-xyz";
            let token_endpoint = "https://auth.example/token";

            let store = OAuthStore::new(vault.clone(), "conf", binding.clone())
                .with_client_secret(Zeroizing::new(secret.to_owned()))
                .with_token_endpoint(token_endpoint.to_owned());
            assert!(!format!("{store:?}").contains(secret));
            assert!(format!("{store:?}").contains("[REDACTED]"));

            store.save(sample_credentials("cid-1", 100)).await.unwrap();
            let loaded = store.load_stored().await.unwrap().unwrap();
            assert_eq!(loaded.credentials.client_id, "cid-1");
            assert_eq!(loaded.credentials.token_received_at, Some(100));
            assert_eq!(
                loaded.client_secret.as_deref().map(String::as_str),
                Some(secret)
            );
            assert_eq!(loaded.token_endpoint.as_deref(), Some(token_endpoint));
            assert!(!format!("{loaded:?}").contains(secret));
            assert!(format!("{loaded:?}").contains("[REDACTED]"));

            store.save(sample_credentials("cid-1", 200)).await.unwrap();
            let reloaded = OAuthStore::new(vault.clone(), "conf", binding.clone())
                .load_stored()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reloaded.credentials.token_received_at, Some(200));
            assert_eq!(
                reloaded.client_secret.as_deref().map(String::as_str),
                Some(secret)
            );
            assert_eq!(reloaded.token_endpoint.as_deref(), Some(token_endpoint));

            let headers = BTreeMap::from([("X-Api-Key".to_owned(), "hdr-secret".to_owned())]);
            vault
                .write_headers("conf", &binding, &headers)
                .await
                .unwrap();
            store.clear().await.unwrap();
            assert!(store.load_stored().await.unwrap().is_none());
            assert_eq!(
                vault.read_headers("conf", &binding).await.unwrap(),
                Some(headers)
            );
        }
    }

    #[tokio::test]
    async fn loads_legacy_entries_without_client_secret_and_rejects_malformed_secret() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), Credentials::File, None)
            .await
            .unwrap();
        let binding = "legacy|binding".to_owned();
        let legacy = sample_credentials("public-client", 50);
        vault
            .write_json("legacy", &binding, &serde_json::to_value(&legacy).unwrap())
            .await
            .unwrap();

        let store = OAuthStore::new(vault.clone(), "legacy", binding.clone());
        let loaded = store.load_stored().await.unwrap().unwrap();
        assert_eq!(loaded.credentials.client_id, "public-client");
        assert!(loaded.client_secret.is_none());
        assert!(loaded.token_endpoint.is_none());
        assert_eq!(
            store.load().await.unwrap().unwrap().client_id,
            "public-client"
        );

        for malformed in [
            serde_json::json!({
                "client_id": "public-client",
                "token_response": null,
                "client_secret": 12345
            }),
            serde_json::json!({
                "client_id": "public-client",
                "token_response": null,
                "token_endpoint": 12345
            }),
        ] {
            vault
                .write_json("legacy", &binding, &malformed)
                .await
                .unwrap();
            assert!(store.load_stored().await.is_err());
        }
    }

    #[tokio::test]
    async fn omits_client_secret_and_token_endpoint_when_token_response_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::open(dir.path(), Credentials::File, None)
            .await
            .unwrap();
        let binding = "cimd|binding".to_owned();
        let store = OAuthStore::new(vault, "cimd", binding)
            .with_client_secret(Zeroizing::new("confidential-secret".to_owned()))
            .with_token_endpoint("https://idp.example/token".to_owned());

        let stripped = StoredCredentials::new(
            "https://client.example/metadata.json".to_owned(),
            None,
            Vec::new(),
            None,
        )
        .with_issuer(Some("https://other-idp.example".to_owned()));
        store.save(stripped).await.unwrap();

        let loaded = store.load_stored().await.unwrap().unwrap();
        assert!(loaded.credentials.token_response.is_none());
        assert!(loaded.client_secret.is_none());
        assert!(loaded.token_endpoint.is_none());
    }
}
