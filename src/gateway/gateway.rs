use std::collections::BTreeSet;
use std::future::Future;

use anyhow::Result;
use rmcp::ErrorData;
use rmcp::model::{ClientRequest, PaginatedRequestParams, RequestMetaObject, ServerResult};
use rmcp::service::{RequestContext, RoleServer};
use tokio::sync::Semaphore;

use super::aggregate::{self, Item};
use super::failure::{self, Relay, Scope};
use super::forward;
use super::handler::reject_cursor;
use super::legacy;
use super::parked::Key;
use super::profile::Selection;
use super::state::{AcquiredUpstream, Snapshot, State};
use super::surface::Surface;
use crate::config::Config;
use crate::vault::Vault;

#[derive(Debug, Clone)]
pub(crate) struct Gateway {
    pub(super) vault: Vault,
    pub(super) state: State,
}

impl Gateway {
    pub(crate) fn new(config: &Config, vault: Vault) -> Self {
        Self {
            vault,
            state: State::new(config),
        }
    }

    pub(crate) fn reconcile(&self, config: &Config, invalidated: &BTreeSet<String>) {
        self.state.reconcile(config, invalidated);
    }

    pub(crate) fn profile_names(&self) -> Vec<String> {
        self.state.snapshot().profiles.keys().cloned().collect()
    }

    pub(crate) async fn close(&self) {
        self.state.close().await;
    }

    #[cfg(test)]
    pub(crate) fn connection(&self, name: &str) -> Option<crate::upstream::Connection> {
        self.state.snapshot().connections.get(name).cloned()
    }

    #[cfg(test)]
    pub(crate) fn disclosure(&self) -> crate::config::Disclosure {
        self.state.snapshot().disclosure
    }

    #[cfg(test)]
    pub(crate) fn connection_count(&self) -> usize {
        self.state.snapshot().connections.len()
    }

    #[cfg(test)]
    pub(crate) fn filter(&self, segment: &str) -> anyhow::Result<super::profile::Filter> {
        super::profile::Selection::parse(Some(segment))?.resolve(&self.state.snapshot().profiles)
    }

    pub(super) async fn admit<T>(
        permits: &Semaphore,
        context: &RequestContext<RoleServer>,
        operation: impl Future<Output = Result<T, ErrorData>>,
    ) -> Result<T, ErrorData> {
        let _permit = permits
            .try_acquire()
            .map_err(|_| Relay::Busy.error("relay is busy; retry later"))?;

        tokio::select! {
            () = context.ct.cancelled() => Err(Relay::Cancelled.error("request cancelled")),
            result = operation => result,
        }
    }

    pub(super) async fn bounded<T>(
        snapshot: &Snapshot,
        context: &RequestContext<RoleServer>,
        upstream: &str,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T, ErrorData> {
        let surface = Surface::of(context);

        Self::admit(&snapshot.permits, context, async {
            tokio::time::timeout(snapshot.timeout, operation)
                .await
                .map_err(|_| {
                    Relay::Timeout.error("upstream request timed out; call was not retried")
                })?
                .map_err(|error| failure::classify(&error, upstream, surface, Scope::General))
        })
        .await
    }

    pub(super) async fn catalogue<T: Item>(
        &self,
        request: Option<PaginatedRequestParams>,
        context: &RequestContext<RoleServer>,
    ) -> Result<Vec<T>, ErrorData> {
        reject_cursor(request)?;
        let (snapshot, filter, targets) = self
            .state
            .acquire_catalogue(&context.meta, &Selection::of(context))?;
        let surface = Surface::of(context);

        Self::admit(
            &snapshot.permits,
            context,
            aggregate::aggregate(targets, &filter, &self.vault, snapshot.timeout, surface),
        )
        .await
    }

    pub(super) async fn forward_interactive<T>(
        &self,
        context: &RequestContext<RoleServer>,
        target: AcquiredUpstream,
        key: Key,
        request: ClientRequest,
        map: fn(ServerResult, &RequestMetaObject, Surface, &str) -> Result<T>,
    ) -> Result<T, ErrorData> {
        let surface = Surface::of(context);
        let scope = match key {
            Key::Resource(_) => Scope::ReadResource,
            Key::Tool(_) | Key::Prompt(_) => Scope::General,
        };
        let classify =
            |error: &anyhow::Error| failure::classify(error, &target.name, surface, scope);

        Self::admit(&target.snapshot.permits, context, async {
            let deadline = tokio::time::Instant::now() + target.snapshot.timeout;
            let peer = tokio::time::timeout_at(
                deadline,
                target.connection.peer(&self.vault, &target.name),
            )
            .await
            .map_err(|_| Relay::Timeout.error("upstream request timed out; call was not retried"))?
            .map_err(|error| classify(&error))?;

            if !forward::modern(&peer)
                && let Some((state, responses)) = legacy::relay_resume(&request)
            {
                let parked = self.state.parked();
                let result = parked
                    .resume(
                        &state,
                        key,
                        &target.connection,
                        responses,
                        &context.meta,
                        surface,
                    )
                    .await
                    .map_err(|error| classify(&error))?;
                return map(result, &context.meta, surface, &target.name)
                    .map_err(|error| classify(&error));
            }

            tokio::time::timeout_at(deadline, async {
                let result = forward::send(
                    &peer,
                    &target.connection,
                    self.state.parked(),
                    Some(key),
                    context,
                    request,
                )
                .await?;
                map(result, &context.meta, surface, &target.name)
            })
            .await
            .map_err(|_| Relay::Timeout.error("upstream request timed out; call was not retried"))?
            .map_err(|error| classify(&error))
        })
        .await
    }
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    fn assert_future_send<F: Future + Send>(_: F) {}

    assert_send_sync::<Gateway>();
    let _ = |gateway: &Gateway| assert_future_send(gateway.close());
};
