use std::future::Future;

use anyhow::Result;
use rmcp::ServiceError;
use rmcp::model::{
    CancelledNotificationParam, ClientCapabilities, ClientRequest, MetaObject,
    ProgressNotificationParam, ProgressToken, ProtocolVersion, RequestId, RequestMetaObject,
    ServerResult,
};
use rmcp::service::{Peer, PeerRequestOptions, RequestContext, RoleClient, RoleServer};

use super::failure::Relay;
use super::legacy::send_legacy;
use super::parked::{Key, Parked};
use super::surface::Surface;
use crate::upstream::{Connection, Progress, Subscription};

const LIFECYCLE_PREFIX: &str = "io.modelcontextprotocol/";

const RELAY_PREFIX: &str = "dev.mcp-relay/";

const PROGRESS_TOKEN: &str = "progressToken";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelayMeta {
    Keep,
    Strip,
}

pub(super) async fn send(
    peer: &Peer<RoleClient>,
    connection: &Connection,
    parked: &Parked,
    key: Option<Key>,
    context: &RequestContext<RoleServer>,
    request: ClientRequest,
) -> Result<ServerResult> {
    if !modern(peer) {
        return send_legacy(peer, connection, parked, key, context, request).await;
    }

    let mut meta = forwarded_meta(&context.meta, RelayMeta::Strip);
    let capabilities = if Surface::of(context).is_modern() {
        mirrored(&context.meta).unwrap_or_default()
    } else {
        ClientCapabilities::default()
    };
    meta.set_client_capabilities(capabilities);

    Ok(send_direct(peer, connection.progress(), context, meta, request).await?)
}

pub(crate) async fn send_direct(
    peer: &Peer<RoleClient>,
    progress: &Progress,
    context: &RequestContext<RoleServer>,
    meta: RequestMetaObject,
    request: ClientRequest,
) -> Result<ServerResult, ServiceError> {
    let handle = peer
        .send_request_with_option(request, PeerRequestOptions::no_options().with_meta(meta))
        .await?;
    let mut abandon = Abandon::new(peer.clone(), handle.id.clone());

    let subscription = context
        .meta
        .get_progress_token()
        .map(|token| (token, progress.subscribe(handle.progress_token.clone())));

    let response = handle.await_response();
    let result = match subscription {
        None => response.await,
        Some((token, mut subscription)) => pump(context, token, &mut subscription, response).await,
    };

    abandon.disarm();
    result
}

async fn pump(
    context: &RequestContext<RoleServer>,
    token: ProgressToken,
    subscription: &mut Subscription,
    response: impl Future<Output = Result<ServerResult, ServiceError>>,
) -> Result<ServerResult, ServiceError> {
    tokio::pin!(response);
    let mut last = None;

    loop {
        tokio::select! {
            biased;
            Some(update) = subscription.receiver.recv() => {
                forward_progress(&context.peer, &token, &mut last, update).await;
            }
            result = &mut response => return result,
        }
    }
}

pub(super) async fn forward_progress(
    downstream: &Peer<RoleServer>,
    token: &ProgressToken,
    last: &mut Option<f64>,
    update: ProgressNotificationParam,
) {
    if !advances(last, update.progress) {
        return;
    }

    let mut params = ProgressNotificationParam::new(token.clone(), update.progress);
    params.total = update.total;
    params.message = update.message;
    let _ = downstream.notify_progress(params).await;
}

fn advances(last: &mut Option<f64>, progress: f64) -> bool {
    if !progress.is_finite() || last.is_some_and(|last| progress <= last) {
        return false;
    }

    *last = Some(progress);
    true
}

#[must_use]
#[derive(Debug)]
pub(super) struct Abandon {
    peer: Peer<RoleClient>,
    id: Option<RequestId>,
}

impl Abandon {
    pub(super) fn new(peer: Peer<RoleClient>, id: RequestId) -> Self {
        Self { peer, id: Some(id) }
    }

    pub(super) fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for Abandon {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let peer = self.peer.clone();
        runtime.spawn(async move {
            let reason = Some("request abandoned by the relay".to_owned());
            let _ = peer
                .notify_cancelled(CancelledNotificationParam::new(Some(id), reason))
                .await;
        });
    }
}

pub(super) fn modern(peer: &Peer<RoleClient>) -> bool {
    peer.peer_info().is_some_and(|info| {
        info.protocol_version.as_str() >= ProtocolVersion::V_2026_07_28.as_str()
    })
}

pub(crate) fn forwarded_meta(meta: &RequestMetaObject, relay_meta: RelayMeta) -> RequestMetaObject {
    let kept = meta
        .iter()
        .filter(|(key, _)| {
            !key.starts_with(LIFECYCLE_PREFIX)
                && key.as_str() != PROGRESS_TOKEN
                && !(relay_meta == RelayMeta::Strip && key.starts_with(RELAY_PREFIX))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    RequestMetaObject(MetaObject(kept))
}

pub(crate) fn mirrored(meta: &RequestMetaObject) -> Option<ClientCapabilities> {
    let declared = meta.client_capabilities()?;

    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation = declared.elicitation;
    capabilities.sampling = declared.sampling;
    capabilities.roots = declared.roots;

    let any = capabilities.elicitation.is_some()
        || capabilities.sampling.is_some()
        || capabilities.roots.is_some();

    any.then_some(capabilities)
}

pub(super) fn unsupported() -> anyhow::Error {
    anyhow::Error::new(
        Relay::Unsupported.error("upstream needs input or a task this client did not declare"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn downstream_meta(capabilities: serde_json::Value) -> RequestMetaObject {
        serde_json::from_value(serde_json::json!({
            "progressToken": 3,
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "downstream", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": capabilities,
            "io.modelcontextprotocol/logLevel": "debug",
            "dev.mcp-relay/upstream": "git",
            "traceparent": "00-trace",
        }))
        .unwrap()
    }

    #[test]
    fn only_increasing_progress_is_forwarded() {
        let mut last = None;
        let kept: Vec<f64> = [0.5, f64::NAN, 0.7, f64::INFINITY, 0.5, 0.7, 0.9]
            .into_iter()
            .filter(|progress| advances(&mut last, *progress))
            .collect();

        assert_eq!(kept, [0.5, 0.7, 0.9]);
    }

    #[test]
    fn lifecycle_progress_and_relay_keys_are_stripped_before_forwarding() {
        let meta = downstream_meta(serde_json::json!({}));
        let stripped = forwarded_meta(&meta, RelayMeta::Strip);
        let stripped_keys: Vec<_> = stripped.keys().cloned().collect();
        assert_eq!(stripped_keys, ["traceparent"]);

        let kept = forwarded_meta(&meta, RelayMeta::Keep);
        let kept_keys: Vec<_> = kept.keys().cloned().collect();
        assert_eq!(kept_keys, ["dev.mcp-relay/upstream", "traceparent"]);
    }

    #[test]
    fn only_input_capabilities_are_mirrored_upstream() {
        let meta = downstream_meta(serde_json::json!({
            "elicitation": {}, "extensions": {"io.modelcontextprotocol/tasks": {}}
        }));

        let capabilities = mirrored(&meta).unwrap();
        assert!(capabilities.elicitation.is_some());
        assert!(capabilities.sampling.is_none() && capabilities.extensions.is_none());
        assert!(mirrored(&downstream_meta(serde_json::json!({"extensions": {}}))).is_none());
    }
}
