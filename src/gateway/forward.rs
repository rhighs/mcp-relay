use std::future::Future;

use anyhow::Result;
use rmcp::ServiceError;
use rmcp::model::{
    CallToolResponse, CallToolResult, CancelledNotificationParam, ClientCapabilities,
    ClientRequest, ContentBlock, GetPromptResponse, InputRequest, InputRequiredResult, MetaObject,
    ProgressNotificationParam, ProgressToken, ProtocolVersion, ReadResourceResponse, RequestId,
    RequestMetaObject, ResourceContents, ResultType, ServerResult,
};
use rmcp::service::{Peer, PeerRequestOptions, RequestContext, RoleClient, RoleServer};

use super::Surface;
use super::failure::Relay;
use super::legacy::{Key, Parked, send_legacy};
use crate::naming::resource_uri;
use crate::progress::{Progress, Subscription, supports_elicitation};
use crate::upstream::Connection;

const LIFECYCLE_PREFIX: &str = "io.modelcontextprotocol/";

const RELAY_PREFIX: &str = "dev.mcp-relay/";

const PROGRESS_TOKEN: &str = "progressToken";

pub(crate) async fn send(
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
    let mut meta = forwarded_meta(&context.meta);
    let capabilities = if Surface::of(context).is_modern() {
        mirrored(&context.meta).unwrap_or_default()
    } else {
        ClientCapabilities::default()
    };
    meta.set_client_capabilities(capabilities);
    send_direct(peer, connection.progress(), context, meta, request).await
}

pub(super) async fn send_direct(
    peer: &Peer<RoleClient>,
    progress: &Progress,
    context: &RequestContext<RoleServer>,
    meta: RequestMetaObject,
    request: ClientRequest,
) -> Result<ServerResult> {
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
    Ok(result?)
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
                if !advances(&mut last, update.progress) {
                    continue;
                }
                let mut params = ProgressNotificationParam::new(token.clone(), update.progress);
                params.total = update.total;
                params.message = update.message;
                let _ = context.peer.notify_progress(params).await;
            }
            result = &mut response => return result,
        }
    }
}

pub(super) fn advances(last: &mut Option<f64>, progress: f64) -> bool {
    if last.is_some_and(|last| progress <= last) {
        return false;
    }
    *last = Some(progress);
    true
}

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

pub(super) fn forwarded_meta(meta: &RequestMetaObject) -> RequestMetaObject {
    let kept = meta
        .iter()
        .filter(|(key, _)| {
            !key.starts_with(LIFECYCLE_PREFIX)
                && !key.starts_with(RELAY_PREFIX)
                && key.as_str() != PROGRESS_TOKEN
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    RequestMetaObject(MetaObject(kept))
}

fn mirrored(meta: &RequestMetaObject) -> Option<ClientCapabilities> {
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

fn input_required(
    result: InputRequiredResult,
    meta: &RequestMetaObject,
    surface: Surface,
) -> Result<InputRequiredResult> {
    if !surface.is_modern() {
        return Err(unsupported());
    }
    let Some(capabilities) = mirrored(meta) else {
        return Err(unsupported());
    };
    let answerable = result
        .input_requests
        .iter()
        .flatten()
        .all(|(_, request)| match request {
            InputRequest::CreateMessage(_) => capabilities.sampling.is_some(),
            InputRequest::Elicitation(elicit) => capabilities
                .elicitation
                .as_ref()
                .is_some_and(|capability| supports_elicitation(capability, &elicit.params)),
            InputRequest::ListRoots(_) => capabilities.roots.is_some(),
            _ => false,
        });
    if !answerable {
        return Err(unsupported());
    }
    Ok(result)
}

pub(super) fn unsupported() -> anyhow::Error {
    anyhow::Error::new(
        Relay::Unsupported.error("upstream needs input or a task this client did not declare"),
    )
}

pub(crate) fn tool(
    result: ServerResult,
    meta: &RequestMetaObject,
    surface: Surface,
    upstream: &str,
) -> Result<CallToolResponse> {
    match result {
        ServerResult::CallToolResult(mut result) => {
            result.result_type.get_or_insert(ResultType::COMPLETE);
            result
                .content
                .iter_mut()
                .for_each(|block| rewrite_block(block, upstream));
            Ok(CallToolResponse::Complete(result))
        }
        ServerResult::EmptyResult(_) => Ok(CallToolResponse::Complete(CallToolResult::success(
            Vec::new(),
        ))),
        ServerResult::InputRequiredResult(result) => Ok(CallToolResponse::InputRequired(
            input_required(result, meta, surface)?,
        )),
        ServerResult::CreateTaskResult(_) => Err(unsupported()),
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

pub(crate) fn prompt(
    result: ServerResult,
    meta: &RequestMetaObject,
    surface: Surface,
    upstream: &str,
) -> Result<GetPromptResponse> {
    match result {
        ServerResult::GetPromptResult(mut result) => {
            result.result_type.get_or_insert(ResultType::COMPLETE);
            for message in &mut result.messages {
                rewrite_block(&mut message.content, upstream);
            }
            Ok(GetPromptResponse::Complete(result))
        }
        ServerResult::InputRequiredResult(result) => Ok(GetPromptResponse::InputRequired(
            input_required(result, meta, surface)?,
        )),
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

pub(crate) fn resource(
    result: ServerResult,
    meta: &RequestMetaObject,
    surface: Surface,
    upstream: &str,
) -> Result<ReadResourceResponse> {
    match result {
        ServerResult::ReadResourceResult(mut result) => {
            result.result_type.get_or_insert(ResultType::COMPLETE);
            for contents in &mut result.contents {
                rewrite_contents(contents, upstream);
            }
            Ok(ReadResourceResponse::Complete(result))
        }
        ServerResult::InputRequiredResult(result) => Ok(ReadResourceResponse::InputRequired(
            input_required(result, meta, surface)?,
        )),
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

fn rewrite_block(block: &mut ContentBlock, upstream: &str) {
    match block {
        ContentBlock::ResourceLink(link) => link.uri = resource_uri(upstream, &link.uri),
        ContentBlock::Resource(embedded) => rewrite_contents(&mut embedded.resource, upstream),
        _ => {}
    }
}

fn rewrite_contents(contents: &mut ResourceContents, upstream: &str) {
    match contents {
        ResourceContents::TextResourceContents { uri, .. }
        | ResourceContents::BlobResourceContents { uri, .. } => *uri = resource_uri(upstream, uri),
        _ => {}
    }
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

    fn input_required_result(method: &str) -> InputRequiredResult {
        serde_json::from_value(serde_json::json!({
            "resultType": "input_required",
            "inputRequests": {"one": {"method": method, "params": {
                "mode": "form", "message": "m", "requestedSchema": {"type": "object", "properties": {}},
                "messages": [], "maxTokens": 1
            }}},
            "requestState": "opaque"
        }))
        .unwrap()
    }

    fn relay_tag(error: &anyhow::Error) -> serde_json::Value {
        error
            .downcast_ref::<rmcp::ErrorData>()
            .unwrap()
            .data
            .clone()
            .unwrap()["relay"]
            .clone()
    }

    #[test]
    fn only_increasing_progress_is_forwarded() {
        let mut last = None;
        let kept: Vec<f64> = [0.5, 0.7, 0.5, 0.7, 0.9]
            .into_iter()
            .filter(|progress| advances(&mut last, *progress))
            .collect();
        assert_eq!(kept, [0.5, 0.7, 0.9]);
    }

    #[test]
    fn lifecycle_progress_and_relay_keys_are_stripped_before_forwarding() {
        let forwarded = forwarded_meta(&downstream_meta(serde_json::json!({})));
        let keys: Vec<_> = forwarded.keys().cloned().collect();
        assert_eq!(keys, ["traceparent"]);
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

    #[test]
    fn input_required_passes_only_when_the_downstream_declared_the_capability() {
        let elicit = downstream_meta(serde_json::json!({"elicitation": {}}));
        let result = ServerResult::InputRequiredResult(input_required_result("elicitation/create"));
        assert!(matches!(
            tool(result.clone(), &elicit, Surface::Modern, "git").unwrap(),
            CallToolResponse::InputRequired(_)
        ));
        assert_eq!(
            relay_tag(&tool(result.clone(), &elicit, Surface::Legacy, "git").unwrap_err()),
            "unsupported"
        );
        let sampling = downstream_meta(serde_json::json!({"sampling": {}}));
        assert_eq!(
            relay_tag(&tool(result.clone(), &sampling, Surface::Modern, "git").unwrap_err()),
            "unsupported"
        );
        let none = downstream_meta(serde_json::json!({}));
        assert_eq!(
            relay_tag(&prompt(result, &none, Surface::Modern, "git").unwrap_err()),
            "unsupported"
        );
        let sample =
            ServerResult::InputRequiredResult(input_required_result("sampling/createMessage"));
        assert!(resource(sample, &sampling, Surface::Modern, "git").is_ok());
    }

    #[test]
    fn task_results_are_unsupported() {
        let task: rmcp::model::CreateTaskResult = serde_json::from_value(serde_json::json!({
            "resultType": "task", "taskId": "t", "status": "working",
            "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z", "ttl": null
        }))
        .unwrap();
        let error = tool(
            ServerResult::CreateTaskResult(task),
            &RequestMetaObject::new(),
            Surface::Modern,
            "git",
        )
        .unwrap_err();
        assert_eq!(relay_tag(&error), "unsupported");
    }

    #[test]
    fn resource_uris_in_tool_results_are_wrapped_for_the_relay() {
        let content: Vec<ContentBlock> = serde_json::from_value(serde_json::json!([
            {"type": "resource_link", "uri": "file:///a", "name": "a"},
            {"type": "resource", "resource": {"uri": "file:///b", "blob": "AA=="}},
            {"type": "text", "text": "file:///c"}
        ]))
        .unwrap();
        let result = ServerResult::CallToolResult(CallToolResult::success(content));
        let CallToolResponse::Complete(result) =
            tool(result, &RequestMetaObject::new(), Surface::Modern, "git").unwrap()
        else {
            panic!("expected a complete result");
        };
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains(&resource_uri("git", "file:///a")));
        assert!(text.contains(&resource_uri("git", "file:///b")));
        assert!(text.contains("\"file:///c\""));
    }
}
