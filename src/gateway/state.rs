use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use rmcp::ErrorData;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::failure::Relay;
use super::parked::Parked;
use super::progressive;
use crate::config::{Config, Disclosure, ProgressiveConfig};
use crate::naming::split_name;
use crate::upstream::{Connection, Connections, InFlightGuard};

#[derive(Debug)]
pub(super) struct Snapshot {
    pub(super) connections: Connections,
    pub(super) permits: Arc<Semaphore>,
    pub(super) concurrency: usize,
    pub(super) timeout: Duration,
    pub(super) disclosure: Disclosure,
    pub(super) progressive: ProgressiveConfig,
}

impl Snapshot {
    pub(super) fn progressive_active(&self) -> bool {
        progressive::is_active(self.disclosure, &self.connections)
    }
}

#[derive(Debug)]
pub(super) struct AcquiredUpstream {
    pub(super) snapshot: Arc<Snapshot>,
    pub(super) name: String,
    pub(super) connection: Connection,
    pub(super) _in_flight: InFlightGuard,
}

#[derive(Debug)]
pub(super) struct AcquiredRoute {
    pub(super) upstream: AcquiredUpstream,
    pub(super) item: String,
}

#[derive(Debug)]
struct StateInner {
    snapshot: RwLock<Arc<Snapshot>>,
    parked: Parked,
    shutdown: CancellationToken,
    draining: Mutex<JoinSet<()>>,
}

#[derive(Debug, Clone)]
pub(super) struct State(Arc<StateInner>);

impl State {
    pub(super) fn new(config: &Config) -> Self {
        let connections = config
            .upstreams
            .iter()
            .filter(|(_, upstream)| upstream.is_enabled())
            .map(|(name, upstream)| (name.clone(), Connection::new(upstream.clone())))
            .collect();
        let timeout = Duration::from_secs(config.timeout_seconds);

        Self(Arc::new(StateInner {
            snapshot: RwLock::new(Arc::new(Snapshot {
                connections,
                permits: Arc::new(Semaphore::new(config.concurrency)),
                concurrency: config.concurrency,
                timeout,
                disclosure: config.disclosure,
                progressive: config.progressive.clone(),
            })),
            parked: Parked::new(config.concurrency, timeout),
            shutdown: CancellationToken::new(),
            draining: Mutex::new(JoinSet::new()),
        }))
    }

    pub(super) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.read_snapshot())
    }

    pub(super) fn parked(&self) -> &Parked {
        &self.0.parked
    }

    pub(super) fn acquire_upstream(&self, name: &str) -> Result<AcquiredUpstream, ErrorData> {
        let guard = self.read_snapshot();
        let (name, connection) = guard
            .connections
            .get_key_value(name)
            .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
        let in_flight = connection.track();

        Ok(AcquiredUpstream {
            snapshot: Arc::clone(&guard),
            name: name.clone(),
            connection: connection.clone(),
            _in_flight: in_flight,
        })
    }

    pub(super) fn acquire_route(&self, qualified: &str) -> Result<AcquiredRoute, ErrorData> {
        let (upstream, item) = split_name(qualified)?;
        let upstream = self.acquire_upstream(upstream)?;

        Ok(AcquiredRoute {
            upstream,
            item: item.to_owned(),
        })
    }

    pub(super) fn reconcile(&self, config: &Config, invalidated: &BTreeSet<String>) {
        let mut evicted_names = Vec::new();
        let mut evicted_connections = Vec::new();
        let timeout = Duration::from_secs(config.timeout_seconds);

        {
            let mut guard = self.write_snapshot();
            let current = Arc::clone(&guard);
            let mut next_connections = Connections::new();

            for (name, upstream) in &config.upstreams {
                if !upstream.is_enabled() {
                    continue;
                }

                let connection = match current.connections.get(name) {
                    Some(existing)
                        if !invalidated.contains(name) && existing.config() == upstream =>
                    {
                        existing.clone()
                    }
                    _ => Connection::new(upstream.clone()),
                };
                next_connections.insert(name.clone(), connection);
            }

            for (name, existing) in &current.connections {
                let kept = next_connections
                    .get(name)
                    .is_some_and(|next| next.same_instance(existing));
                if !kept {
                    evicted_names.push(name.clone());
                    evicted_connections.push(existing.clone());
                }
            }

            let permits = if current.concurrency == config.concurrency {
                Arc::clone(&current.permits)
            } else {
                Arc::new(Semaphore::new(config.concurrency))
            };

            *guard = Arc::new(Snapshot {
                connections: next_connections,
                permits,
                concurrency: config.concurrency,
                timeout,
                disclosure: config.disclosure,
                progressive: config.progressive.clone(),
            });
        }

        self.0.parked.reconfigure(config.concurrency, timeout);
        for name in &evicted_names {
            self.0.parked.evict_upstream(name);
        }

        if !evicted_connections.is_empty() {
            let mut draining = self.draining();
            while draining.try_join_next().is_some() {}
            for connection in evicted_connections {
                let shutdown = self.0.shutdown.child_token();
                draining.spawn(async move {
                    connection.retire(shutdown).await;
                });
            }
        }
    }

    pub(super) async fn close(&self) {
        self.0.shutdown.cancel();
        self.0.parked.clear();

        let active: Vec<Connection> = self.snapshot().connections.values().cloned().collect();
        let mut tasks = std::mem::take(&mut *self.draining());
        for connection in active {
            tasks.spawn(async move { connection.close().await });
        }

        while tasks.join_next().await.is_some() {}
    }

    fn read_snapshot(&self) -> RwLockReadGuard<'_, Arc<Snapshot>> {
        self.0
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write_snapshot(&self) -> RwLockWriteGuard<'_, Arc<Snapshot>> {
        self.0
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn draining(&self) -> MutexGuard<'_, JoinSet<()>> {
        self.0
            .draining
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: std::future::Future + Send>(_: F) {}

    assert_send_sync::<State>();
    let _ = |state: &State| assert_future_send(state.close());
};

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::sync::{mpsc, oneshot};

    use super::*;
    use crate::config::{Auth, Upstream, UpstreamDisclosure};
    use crate::gateway::parked::{Call, Key, Step};

    #[derive(Clone, Copy)]
    enum Status {
        Enabled,
        Disabled,
    }

    fn http_upstream(url: &str, status: Status) -> Upstream {
        Upstream::Http {
            url: url.into(),
            auth: Auth::Bearer,
            enabled: matches!(status, Status::Enabled),
            disclosure: UpstreamDisclosure::Inherit,
        }
    }

    fn base_config() -> Config {
        let mut config = Config {
            concurrency: 6,
            timeout_seconds: 30,
            ..Config::default()
        };
        config.upstreams.insert(
            "keep".into(),
            http_upstream("https://keep.test/mcp", Status::Enabled),
        );
        config.upstreams.insert(
            "remove".into(),
            http_upstream("https://remove.test/mcp", Status::Enabled),
        );
        config.upstreams.insert(
            "disable".into(),
            http_upstream("https://disable.test/mcp", Status::Enabled),
        );
        config.upstreams.insert(
            "reconf".into(),
            http_upstream("https://reconf-v1.test/mcp", Status::Enabled),
        );
        config.upstreams.insert(
            "cred".into(),
            http_upstream("https://cred.test/mcp", Status::Enabled),
        );
        config
    }

    fn park(parked: &Parked, key: Key) -> oneshot::Receiver<rmcp::model::ElicitResult> {
        let (reply, rx) = oneshot::channel();
        let (_tx, steps) = mpsc::channel::<Step>(1);
        let call = Call {
            key,
            steps,
            done: CancellationToken::new(),
            created: Instant::now(),
        };
        parked.insert(call, reply).unwrap();
        rx
    }

    #[tokio::test]
    async fn reconcile_preserves_unchanged_evicts_changed_and_updates_settings() {
        let initial = base_config();
        let state = State::new(&initial);
        let before = state.snapshot();

        let mut rx_keep = park(state.parked(), Key::Tool("keep__echo".into()));
        let mut rx_remove = park(state.parked(), Key::Tool("remove__echo".into()));
        let mut rx_disable = park(state.parked(), Key::Tool("disable__echo".into()));
        let mut rx_reconf = park(state.parked(), Key::Tool("reconf__echo".into()));
        let mut rx_cred = park(state.parked(), Key::Tool("cred__echo".into()));

        let in_flight = state.acquire_upstream("disable").unwrap();

        let mut next = base_config();
        next.upstreams.remove("remove");
        next.upstreams.insert(
            "disable".into(),
            http_upstream("https://disable.test/mcp", Status::Disabled),
        );
        next.upstreams.insert(
            "reconf".into(),
            http_upstream("https://reconf-v2.test/mcp", Status::Enabled),
        );
        next.upstreams.insert(
            "added".into(),
            http_upstream("https://added.test/mcp", Status::Enabled),
        );
        next.disclosure = Disclosure::Progressive;
        next.progressive.expose_list_servers = true;
        next.timeout_seconds = 12;

        let invalidated = BTreeSet::from(["cred".to_owned()]);
        state.reconcile(&next, &invalidated);

        let after = state.snapshot();
        assert!(Arc::ptr_eq(&before.permits, &after.permits));
        assert!(after.connections["keep"].same_instance(&before.connections["keep"]));
        assert!(!after.connections.contains_key("remove"));
        assert!(!after.connections.contains_key("disable"));
        assert!(!after.connections["reconf"].same_instance(&before.connections["reconf"]));
        assert!(!after.connections["cred"].same_instance(&before.connections["cred"]));
        assert!(after.connections.contains_key("added"));
        assert_eq!(after.disclosure, Disclosure::Progressive);
        assert!(after.progressive.expose_list_servers);
        assert_eq!(after.timeout, Duration::from_secs(12));
        assert_eq!(state.parked().timeout(), Duration::from_secs(12));

        assert!(matches!(
            rx_keep.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        for rx in [
            &mut rx_remove,
            &mut rx_disable,
            &mut rx_reconf,
            &mut rx_cred,
        ] {
            assert!(matches!(
                rx.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
        }

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(before.connections["remove"].is_closed());
        assert!(before.connections["reconf"].is_closed());
        assert!(before.connections["cred"].is_closed());
        assert!(!before.connections["keep"].is_closed());
        assert!(!before.connections["disable"].is_closed());

        drop(in_flight);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(before.connections["disable"].is_closed());

        let mut resized = next.clone();
        resized.concurrency = 8;
        state.reconcile(&resized, &BTreeSet::new());
        let resized_snap = state.snapshot();
        assert!(!Arc::ptr_eq(&after.permits, &resized_snap.permits));
        assert_eq!(resized_snap.concurrency, 8);
        assert_eq!(resized_snap.permits.available_permits(), 8);

        let kept_before_close = resized_snap.connections["keep"].clone();
        let draining_guard = state.acquire_upstream("added").unwrap();
        let mut without_added = resized.clone();
        without_added.upstreams.remove("added");
        state.reconcile(&without_added, &BTreeSet::new());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!draining_guard.connection.is_closed());

        state.close().await;
        assert!(kept_before_close.is_closed());
        assert!(draining_guard.connection.is_closed());
    }
}
