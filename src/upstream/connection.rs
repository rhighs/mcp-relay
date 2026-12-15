use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rmcp::service::{Peer, RoleClient, RunningService};
use tokio::sync::{Notify, Semaphore};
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
    in_flight: usize,
}

#[derive(Debug)]
struct ConnectionInner {
    config: Upstream,
    progress: Progress,
    inbox: Inbox,
    state: Mutex<ConnectionState>,
    drained: Notify,
    reconnect: Semaphore,
    evicted: CancellationToken,
    closing: CancellationToken,
}

#[must_use]
#[derive(Debug)]
pub(crate) struct InFlightGuard(Arc<ConnectionInner>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let notify = {
            let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.in_flight = state.in_flight.saturating_sub(1);
            state.in_flight == 0
        };
        if notify {
            self.0.drained.notify_waiters();
        }
    }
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
            drained: Notify::new(),
            reconnect: Semaphore::new(1),
            evicted: CancellationToken::new(),
            closing: CancellationToken::new(),
        }))
    }

    pub(crate) fn config(&self) -> &Upstream {
        &self.0.config
    }

    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.healthy_peer().ok().flatten().is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.state().closed
    }

    pub(crate) fn progress(&self) -> &Progress {
        &self.0.progress
    }

    pub(crate) fn inbox(&self) -> &Inbox {
        &self.0.inbox
    }

    pub(crate) fn evict(&self) {
        self.0.evicted.cancel();
    }

    pub(crate) fn eviction_token(&self) -> CancellationToken {
        self.0.evicted.child_token()
    }

    pub(crate) fn track(&self) -> InFlightGuard {
        self.state().in_flight += 1;
        InFlightGuard(Arc::clone(&self.0))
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

    pub(crate) async fn retire(&self, shutdown: CancellationToken) {
        loop {
            let notified = self.0.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.state().in_flight == 0 {
                break;
            }

            tokio::select! {
                () = &mut notified => {}
                () = shutdown.cancelled() => break,
            }
        }

        self.close().await;
    }

    pub(crate) async fn close(&self) {
        self.0.evicted.cancel();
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
    assert_send_sync::<InFlightGuard>();
    let _ = |connection: &Connection, vault: &Vault, name: &str| {
        assert_future_send(connection.peer(vault, name));
        assert_future_send(connection.retire(CancellationToken::new()));
        assert_future_send(connection.close());
    };
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UpstreamDisclosure;

    fn sample_connection() -> Connection {
        Connection::new(Upstream::Stdio {
            command: "fixture".into(),
            args: Vec::new(),
            enabled: true,
            disclosure: UpstreamDisclosure::Inherit,
        })
    }

    #[tokio::test]
    async fn retire_closes_immediately_when_idle() {
        let connection = sample_connection();
        tokio::time::timeout(
            Duration::from_millis(200),
            connection.retire(CancellationToken::new()),
        )
        .await
        .unwrap();
        assert!(connection.is_closed());
    }

    #[tokio::test]
    async fn retire_waits_for_in_flight_guards_before_closing() {
        let connection = sample_connection();
        let first = connection.track();
        let second = connection.track();

        let retiring = connection.clone();
        let task = tokio::spawn(async move {
            retiring.retire(CancellationToken::new()).await;
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!connection.is_closed());
        assert!(!task.is_finished());

        drop(first);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!connection.is_closed());
        assert!(!task.is_finished());

        drop(second);
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .unwrap()
            .unwrap();
        assert!(connection.is_closed());
    }

    #[tokio::test]
    async fn retire_aborts_drain_when_shutdown_cancels() {
        let connection = sample_connection();
        let _guard = connection.track();
        let shutdown = CancellationToken::new();

        let retiring = connection.clone();
        let token = shutdown.clone();
        let task = tokio::spawn(async move {
            retiring.retire(token).await;
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!connection.is_closed());

        shutdown.cancel();
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .unwrap()
            .unwrap();
        assert!(connection.is_closed());
    }

    #[tokio::test]
    async fn evict_cancels_derived_tokens_without_closing_draining_calls() {
        let connection = sample_connection();
        let guard = connection.track();
        let first = connection.eviction_token();
        let second = connection.eviction_token();

        first.cancel();
        assert!(!second.is_cancelled());

        connection.evict();
        assert!(second.is_cancelled());
        assert!(!connection.is_closed());

        let retiring = connection.clone();
        let task = tokio::spawn(async move {
            retiring.retire(CancellationToken::new()).await;
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!connection.is_closed());

        drop(guard);
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .unwrap()
            .unwrap();
        assert!(connection.is_closed());
    }
}
