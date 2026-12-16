#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

use rmcp::ErrorData;
use rmcp::model::{CallToolRequestParams, RequestMetaObject};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::aggregate::{self, Target, Targets};
use super::failure::Relay;
use super::parked::{Key, Parked};
use super::progressive::{self, Discovery, MetaTool};
use crate::config::{Config, Disclosure, ProgressiveConfig};
use crate::naming::{UPSTREAM_SCOPE, prefixed, split_name};
use crate::upstream::{Connection, Connections, InFlightGuard};

#[derive(Debug)]
pub(super) struct Snapshot {
    pub(super) connections: Connections,
    pub(super) permits: Arc<Semaphore>,
    pub(super) concurrency: usize,
    pub(super) timeout: Duration,
    pub(super) disclosure: Disclosure,
    pub(super) progressive: ProgressiveConfig,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "profile filtering is wired into routing by mcp-relay#3"
        )
    )]
    pub(super) profiles: BTreeMap<String, Vec<String>>,
}

impl Snapshot {
    pub(super) fn progressive_active(&self) -> bool {
        progressive::is_active(self.disclosure, &self.connections)
    }

    fn acquire_upstream(self: &Arc<Self>, name: &str) -> Result<AcquiredUpstream, ErrorData> {
        let (name, connection) = self
            .connections
            .get_key_value(name)
            .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
        let in_flight = connection.track();

        Ok(AcquiredUpstream {
            snapshot: Arc::clone(self),
            name: name.clone(),
            connection: connection.clone(),
            _in_flight: in_flight,
        })
    }

    fn acquire_route(self: &Arc<Self>, qualified: &str) -> Result<AcquiredRoute, ErrorData> {
        let (upstream, item) = split_name(qualified)?;
        let upstream = self.acquire_upstream(upstream)?;

        Ok(AcquiredRoute {
            upstream,
            item: item.to_owned(),
        })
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
pub(super) enum ToolList {
    Progressive(Vec<Target>),
    Catalogue(Targets),
}

#[derive(Debug)]
pub(super) enum CallPlan {
    Discovery(Arc<Snapshot>, Discovery),
    Forward(AcquiredUpstream, Key, CallToolRequestParams),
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
                profiles: config.profiles.clone(),
            })),
            parked: Parked::new(config.concurrency, timeout),
            shutdown: CancellationToken::new(),
            draining: Mutex::new(JoinSet::new()),
        }))
    }

    pub(super) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.read_snapshot())
    }

    pub(super) fn with_snapshot<T>(&self, read: impl FnOnce(&Arc<Snapshot>) -> T) -> T {
        let guard = self.read_snapshot();
        read(&guard)
    }

    pub(super) fn parked(&self) -> &Parked {
        &self.0.parked
    }

    pub(super) fn acquire_upstream(&self, name: &str) -> Result<AcquiredUpstream, ErrorData> {
        self.with_snapshot(|snapshot| snapshot.acquire_upstream(name))
    }

    pub(super) fn acquire_route(&self, qualified: &str) -> Result<AcquiredRoute, ErrorData> {
        self.with_snapshot(|snapshot| snapshot.acquire_route(qualified))
    }

    pub(super) fn acquire_catalogue(
        &self,
        meta: &RequestMetaObject,
    ) -> Result<(Arc<Snapshot>, Targets), ErrorData> {
        self.with_snapshot(|snapshot| {
            Ok((
                Arc::clone(snapshot),
                aggregate::targets(&snapshot.connections, meta)?,
            ))
        })
    }

    pub(super) fn acquire_tool_list(
        &self,
        meta: &RequestMetaObject,
    ) -> Result<(Arc<Snapshot>, ToolList), ErrorData> {
        self.with_snapshot(|snapshot| {
            let plan = if snapshot.progressive_active() && !meta.contains_key(UPSTREAM_SCOPE) {
                ToolList::Progressive(progressive::list_targets(snapshot))
            } else {
                ToolList::Catalogue(aggregate::targets(&snapshot.connections, meta)?)
            };
            Ok((Arc::clone(snapshot), plan))
        })
    }

    pub(super) fn acquire_tool_call(
        &self,
        request: CallToolRequestParams,
        meta: &RequestMetaObject,
    ) -> Result<CallPlan, ErrorData> {
        self.with_snapshot(|snapshot| {
            if snapshot.progressive_active()
                && let Some(meta_tool) =
                    progressive::resolve_meta_tool(&snapshot.progressive, &request.name)
            {
                if meta_tool != MetaTool::Execute {
                    let discovery =
                        progressive::prepare_discovery(meta_tool, &request, &snapshot.connections)?;
                    return Ok(CallPlan::Discovery(Arc::clone(snapshot), discovery));
                }
                let (server, forwarded) = progressive::prepare_execute(request)?;
                let target = snapshot.acquire_upstream(&server)?;
                let key = Key::Tool(prefixed(&target.name, &forwarded.name));
                return Ok(CallPlan::Forward(target, key, forwarded));
            }

            let mut request = request;
            let key = Key::Tool(request.name.to_string());
            let route = snapshot.acquire_route(&request.name)?;
            if snapshot.progressive_active() {
                progressive::check_direct_call(
                    snapshot,
                    &route.upstream.connection,
                    meta,
                    &request.name,
                )?;
            }
            request.name = route.item.into();
            Ok(CallPlan::Forward(route.upstream, key, request))
        })
    }

    pub(super) fn reconcile(&self, config: &Config, invalidated: &BTreeSet<String>) {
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
                    existing.evict();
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
                profiles: config.profiles.clone(),
            });
        }

        self.0.parked.reconfigure(config.concurrency, timeout);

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
        let active: Vec<Connection> = self.with_snapshot(|snapshot| {
            snapshot
                .connections
                .values()
                .inspect(|connection| connection.evict())
                .cloned()
                .collect()
        });
        self.0.parked.clear();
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
