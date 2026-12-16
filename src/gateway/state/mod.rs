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
use super::profile::{Filter, Selection};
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
    pub(super) profiles: BTreeMap<String, Vec<String>>,
}

impl Snapshot {
    pub(super) fn progressive_active(&self) -> bool {
        progressive::is_active(self.disclosure, &self.connections)
    }

    fn filter(&self, selection: &Selection) -> Result<Filter, ErrorData> {
        selection
            .resolve(&self.profiles)
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))
    }

    fn acquire_upstream(
        self: &Arc<Self>,
        name: &str,
        filter: &Filter,
    ) -> Result<AcquiredUpstream, ErrorData> {
        let (name, connection) = self
            .connections
            .get_key_value(name)
            .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
        if !filter.allows_server(name) {
            return Err(not_in_profile("server", name));
        }
        let in_flight = connection.track();

        Ok(AcquiredUpstream {
            snapshot: Arc::clone(self),
            name: name.clone(),
            connection: connection.clone(),
            _in_flight: in_flight,
        })
    }

    fn acquire_route(
        self: &Arc<Self>,
        qualified: &str,
        filter: &Filter,
    ) -> Result<AcquiredRoute, ErrorData> {
        let (upstream, item) = split_name(qualified)?;
        let upstream = self.acquire_upstream(upstream, filter)?;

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

    pub(super) fn acquire_upstream(
        &self,
        name: &str,
        selection: &Selection,
    ) -> Result<AcquiredUpstream, ErrorData> {
        self.with_snapshot(|snapshot| snapshot.acquire_upstream(name, &snapshot.filter(selection)?))
    }

    pub(super) fn acquire_route(
        &self,
        qualified: &str,
        selection: &Selection,
    ) -> Result<AcquiredRoute, ErrorData> {
        self.with_snapshot(|snapshot| {
            snapshot.acquire_route(qualified, &snapshot.filter(selection)?)
        })
    }

    pub(super) fn acquire_catalogue(
        &self,
        meta: &RequestMetaObject,
        selection: &Selection,
    ) -> Result<(Arc<Snapshot>, Filter, Targets), ErrorData> {
        self.with_snapshot(|snapshot| {
            let filter = snapshot.filter(selection)?;
            let targets = aggregate::targets(&filter.connections(&snapshot.connections), meta)?;
            Ok((Arc::clone(snapshot), filter, targets))
        })
    }

    pub(super) fn acquire_tool_list(
        &self,
        meta: &RequestMetaObject,
        selection: &Selection,
    ) -> Result<(Arc<Snapshot>, Filter, ToolList), ErrorData> {
        self.with_snapshot(|snapshot| {
            let filter = snapshot.filter(selection)?;
            let connections = filter.connections(&snapshot.connections);
            let plan = if snapshot.progressive_active() && !meta.contains_key(UPSTREAM_SCOPE) {
                ToolList::Progressive(progressive::list_targets(snapshot, &connections))
            } else {
                ToolList::Catalogue(aggregate::targets(&connections, meta)?)
            };
            Ok((Arc::clone(snapshot), filter, plan))
        })
    }

    pub(super) fn acquire_tool_call(
        &self,
        request: CallToolRequestParams,
        meta: &RequestMetaObject,
        selection: &Selection,
    ) -> Result<CallPlan, ErrorData> {
        self.with_snapshot(|snapshot| {
            let filter = snapshot.filter(selection)?;
            if snapshot.progressive_active()
                && let Some(meta_tool) =
                    progressive::resolve_meta_tool(&snapshot.progressive, &request.name)
            {
                if meta_tool != MetaTool::Execute {
                    let connections = filter.connections(&snapshot.connections);
                    let discovery =
                        progressive::prepare_discovery(meta_tool, &request, connections, filter)?;
                    return Ok(CallPlan::Discovery(Arc::clone(snapshot), discovery));
                }
                let (server, forwarded) = progressive::prepare_execute(request)?;
                if !filter.allows_tool(&server, &forwarded.name) {
                    return Err(not_in_profile("tool", &prefixed(&server, &forwarded.name)));
                }
                let target = snapshot.acquire_upstream(&server, &filter)?;
                let key = Key::Tool(prefixed(&target.name, &forwarded.name));
                return Ok(CallPlan::Forward(target, key, forwarded));
            }

            let mut request = request;
            let key = Key::Tool(request.name.to_string());
            let (server, tool) = split_name(&request.name)?;
            if !filter.allows_tool(server, tool) {
                return Err(not_in_profile("tool", &request.name));
            }
            let route = snapshot.acquire_route(&request.name, &filter)?;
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

fn not_in_profile(kind: &str, name: &str) -> ErrorData {
    ErrorData::invalid_params(format!("{kind} not in profile {name}"), None)
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: std::future::Future + Send>(_: F) {}

    assert_send_sync::<State>();
    let _ = |state: &State| assert_future_send(state.close());
};
