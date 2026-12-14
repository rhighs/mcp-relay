use std::time::Duration;

use rmcp::transport::auth::{
    AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials,
};
use zeroize::Zeroizing;

use crate::vault::Vault;

const REFRESH_LOCK_WAIT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub(crate) struct OAuthStore {
    vault: Vault,
    name: String,
    binding: String,
}

impl OAuthStore {
    pub(crate) fn new(vault: Vault, name: &str, url: &str) -> Self {
        Self {
            vault,
            name: name.to_owned(),
            binding: format!("{name}|{url}"),
        }
    }
}

#[async_trait::async_trait]
impl CredentialStore for OAuthStore {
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
        let bytes = Zeroizing::new(serde_json::to_vec(&credentials).map_err(auth_error)?);

        self.vault
            .write(&self.name, &self.binding, &bytes)
            .await
            .map_err(auth_error)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.vault.remove(&self.name).await.map_err(auth_error)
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

fn auth_error(error: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(error.to_string())
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<OAuthStore>();
};
