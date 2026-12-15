use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::service::{Peer, RoleClient, RunningService};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::connect::{CONNECT_TIMEOUT, client_config, connect};
use super::inbox::{Inbox, UpstreamClient};
use super::progress::Progress;
use crate::config::Upstream;
use crate::vault::Vault;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

type Running = RunningService<RoleClient, UpstreamClient>;

pub(crate) type Connections = BTreeMap<String, Connection>;

#[derive(Debug, Default)]
struct ConnectionState {
    running: Option<Running>,
    closed: bool,
}

#[derive(Debug)]
struct ConnectionInner {
    config: Upstream,
    progress: Progress,
    inbox: Inbox,
    state: Mutex<ConnectionState>,
    reconnect: Semaphore,
    closing: CancellationToken,
}

#[derive(Debug, Clone)]
pub(crate) struct Connection(Arc<ConnectionInner>);

impl Connection {
    pub(crate) fn new(config: Upstream) -> Self {
        Self(Arc::new(ConnectionInner {
            config,
            progress: Progress::default(),
            inbox: Inbox::default(),
            state: Mutex::new(ConnectionState::default()),
            reconnect: Semaphore::new(1),
            closing: CancellationToken::new(),
        }))
    }

    pub(crate) fn config(&self) -> &Upstream {
        &self.0.config
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.healthy_peer().ok().flatten().is_some()
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.0.progress
    }

    pub(crate) fn inbox(&self) -> &Inbox {
        &self.0.inbox
    }

    pub(crate) async fn peer(&self, vault: &Vault, name: &str) -> Result<Peer<RoleClient>> {
        if let Some(peer) = self.healthy_peer()? {
            return Ok(peer);
        }

        let connection = self.clone();
        let vault = vault.clone();
        let name = name.to_owned();

        tokio::spawn(async move { connection.establish(&vault, &name).await })
            .await
            .context("upstream connect task failed")?
    }

    pub(crate) async fn close(&self) {
        self.0.closing.cancel();

        let client = {
            let mut state = self.state();
            state.closed = true;
            state.running.take()
        };

        if let Some(client) = client {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, client.cancel()).await;
        }
    }

    async fn establish(&self, vault: &Vault, name: &str) -> Result<Peer<RoleClient>> {
        let _permit = tokio::select! {
            permit = self.0.reconnect.acquire() => permit.context("upstream reconnect gate closed")?,
            () = self.0.closing.cancelled() => bail!("upstream connection closed"),
        };

        if let Some(peer) = self.healthy_peer()? {
            return Ok(peer);
        }

        let old = self.state().running.take();
        if let Some(old) = old {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, old.cancel()).await;
        }

        let handler = UpstreamClient {
            info: client_config(),
            progress: self.0.progress.clone(),
            inbox: self.0.inbox.clone(),
        };

        let client = tokio::select! {
            () = self.0.closing.cancelled() => bail!("upstream connection closed"),
            result = tokio::time::timeout(
                CONNECT_TIMEOUT,
                connect(&self.0.config, vault, name, handler),
            ) => result
                .with_context(|| format!("connect upstream {name} timed out"))?
                .with_context(|| format!("connect upstream {name}"))?,
        };

        client
            .peer()
            .set_response_cache_config(rmcp::ClientCacheConfig::disabled())
            .await;

        let peer = client.peer().clone();
        let discarded = {
            let mut state = self.state();
            if state.closed {
                Some(client)
            } else {
                state.running = Some(client);
                None
            }
        };

        if let Some(client) = discarded {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, client.cancel()).await;
            bail!("upstream connection closed");
        }

        Ok(peer)
    }

    fn healthy_peer(&self) -> Result<Option<Peer<RoleClient>>> {
        let state = self.state();
        if state.closed {
            bail!("upstream connection closed");
        }

        Ok(state
            .running
            .as_ref()
            .filter(|client| !client.is_closed() && !client.peer().is_transport_closed())
            .map(|client| client.peer().clone()))
    }

    fn state(&self) -> MutexGuard<'_, ConnectionState> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: std::future::Future + Send>(_: F) {}

    assert_send_sync::<Connection>();
    let _ = |connection: &Connection, vault: &Vault, name: &str| {
        assert_future_send(connection.peer(vault, name));
        assert_future_send(connection.close());
    };
};
