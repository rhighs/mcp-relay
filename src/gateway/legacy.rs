use std::time::{Duration, Instant};

use anyhow::Result;
use rmcp::ServiceError;
use rmcp::model::{
    ClientRequest, ElicitRequest, ElicitRequestParams, InputRequest, InputRequests,
    InputRequiredResult, InputResponses, ProgressNotificationParam, ProgressToken,
    RequestMetaObject, ServerResult,
};
use rmcp::service::{
    Peer, PeerRequestOptions, RequestContext, RequestHandle, RoleClient, RoleServer,
};
use serde::Deserialize;
use tokio::sync::mpsc;

use super::failure::URL_ELICITATION_REQUIRED;
use super::forward::{Abandon, RelayMeta, forward_progress, forwarded_meta, send_direct};
use super::parked::{Call, Evict, Key, Parked, STATE_PREFIX, Step};
use super::surface::Surface;
use crate::upstream::{ActiveGuard, Ask, Connection, Subscription};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UrlElicitation {
    mode: String,
    url: String,
    message: String,
    elicitation_id: String,
}

struct ProgressForwarder {
    downstream: Peer<RoleServer>,
    token: ProgressToken,
    subscription: Subscription,
    last: Option<f64>,
}

struct Drive {
    _guard: ActiveGuard,
    _evict: Evict,
    abandon: Abandon,
    progress: Option<ProgressForwarder>,
    handle: RequestHandle<RoleClient>,
    asks: mpsc::Receiver<Ask>,
    steps: mpsc::Sender<Step>,
    timeout: Duration,
}

impl Drive {
    async fn run(mut self) {
        let response = self.handle.await_response();
        tokio::pin!(response);

        let loop_future = async {
            loop {
                tokio::select! {
                    biased;
                    Some(update) = next_progress(&mut self.progress) => {
                        if let Some(forwarder) = self.progress.as_mut() {
                            forward_progress(
                                &forwarder.downstream,
                                &forwarder.token,
                                &mut forwarder.last,
                                update,
                            )
                            .await;
                        }
                    }
                    Some(ask) = self.asks.recv() => {
                        self.progress = None;
                        if self.steps.send(Step::Ask(ask)).await.is_err() {
                            return;
                        }
                    }
                    result = &mut response => {
                        self.abandon.disarm();
                        let _ = self
                            .steps
                            .send(Step::Done(result.map_err(anyhow::Error::from)))
                            .await;
                        return;
                    }
                }
            }
        };

        tokio::select! {
            () = self.steps.closed() => {}
            result = tokio::time::timeout(self.timeout, loop_future) => {
                if let Err(elapsed) = result {
                    let _ = self.steps.try_send(Step::Done(Err(anyhow::Error::new(elapsed))));
                }
            }
        }
    }
}

async fn next_progress(
    progress: &mut Option<ProgressForwarder>,
) -> Option<ProgressNotificationParam> {
    match progress.as_mut() {
        Some(forwarder) => forwarder.subscription.receiver.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) fn relay_resume(request: &ClientRequest) -> Option<(String, Option<InputResponses>)> {
    let (state, responses) = match request {
        ClientRequest::CallToolRequest(r) => (&r.params.request_state, &r.params.input_responses),
        ClientRequest::GetPromptRequest(r) => (&r.params.request_state, &r.params.input_responses),
        ClientRequest::ReadResourceRequest(r) => {
            (&r.params.request_state, &r.params.input_responses)
        }
        _ => return None,
    };

    let state = state.as_deref()?;
    state
        .starts_with(STATE_PREFIX)
        .then(|| (state.to_owned(), responses.clone()))
}

fn strip_resume_fields(request: &mut ClientRequest) {
    let (responses, state) = match request {
        ClientRequest::CallToolRequest(r) => {
            (&mut r.params.input_responses, &mut r.params.request_state)
        }
        ClientRequest::GetPromptRequest(r) => {
            (&mut r.params.input_responses, &mut r.params.request_state)
        }
        ClientRequest::ReadResourceRequest(r) => {
            (&mut r.params.input_responses, &mut r.params.request_state)
        }
        _ => return,
    };

    *responses = None;
    *state = None;
}

pub(super) fn url_required(
    error: &anyhow::Error,
    meta: &RequestMetaObject,
    surface: Surface,
) -> Option<ServerResult> {
    if !surface.is_modern() {
        return None;
    }

    let ServiceError::McpError(error) = error.downcast_ref::<ServiceError>()? else {
        return None;
    };
    if error.code != URL_ELICITATION_REQUIRED {
        return None;
    }

    meta.client_capabilities()?.elicitation?.url?;

    let items = error.data.as_ref()?.get("elicitations")?.as_array()?;
    if items.is_empty() {
        return None;
    }

    let mut requests = InputRequests::new();
    for item in items {
        let entry = UrlElicitation::deserialize(item).ok()?;
        if entry.mode != "url" || entry.url.is_empty() || entry.elicitation_id.is_empty() {
            return None;
        }

        let key = format!("url-{}", entry.elicitation_id);
        let params = ElicitRequestParams::UrlElicitationParams {
            meta: None,
            message: entry.message,
            url: entry.url,
            elicitation_id: entry.elicitation_id,
        };
        if requests
            .insert(key, InputRequest::Elicitation(ElicitRequest::new(params)))
            .is_some()
        {
            return None;
        }
    }

    Some(ServerResult::InputRequiredResult(
        InputRequiredResult::from_input_requests(requests),
    ))
}

pub(super) async fn send_legacy(
    peer: &Peer<RoleClient>,
    connection: &Connection,
    parked: &Parked,
    key: Option<Key>,
    context: &RequestContext<RoleServer>,
    mut request: ClientRequest,
) -> Result<ServerResult> {
    strip_resume_fields(&mut request);

    let surface = Surface::of(context);
    let capability = key.as_ref().filter(|_| surface.is_modern()).and_then(|_| {
        context
            .meta
            .client_capabilities()
            .and_then(|capabilities| capabilities.elicitation)
    });

    let (guard, asks) = connection.inbox().enter(capability);
    let meta = forwarded_meta(&context.meta, RelayMeta::Strip);
    let (Some(key), Some(asks)) = (key, asks) else {
        let _guard = guard;
        return Ok(send_direct(peer, connection.progress(), context, meta, request).await?);
    };

    let handle = peer
        .send_request_with_option(request, PeerRequestOptions::no_options().with_meta(meta))
        .await?;
    let abandon = Abandon::new(peer.clone(), handle.id.clone());

    let progress = context
        .meta
        .get_progress_token()
        .map(|token| ProgressForwarder {
            downstream: context.peer.clone(),
            token,
            subscription: connection
                .progress()
                .subscribe(handle.progress_token.clone()),
            last: None,
        });

    let (steps_tx, steps_rx) = mpsc::channel(1);
    let done = connection.eviction_token();
    let created = Instant::now();

    tokio::spawn(
        Drive {
            _guard: guard,
            _evict: Evict::new(parked.clone(), done.clone()),
            abandon,
            progress,
            handle,
            asks,
            steps: steps_tx,
            timeout: parked.timeout(),
        }
        .run(),
    );

    let call = Call {
        key,
        connection: connection.clone(),
        steps: steps_rx,
        done,
        created,
    };

    parked.await_step(call, &context.meta, surface).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::ErrorData;
    use rmcp::model::ErrorCode;

    fn meta_with(capabilities: serde_json::Value) -> RequestMetaObject {
        serde_json::from_value(serde_json::json!({
            "io.modelcontextprotocol/clientCapabilities": capabilities
        }))
        .unwrap()
    }

    #[test]
    fn url_required_converts_valid_errors_and_keeps_malformed_ones() {
        let url_meta = meta_with(serde_json::json!({"elicitation": {"url": {}}}));
        let form_meta = meta_with(serde_json::json!({"elicitation": {}}));
        let make = |code: ErrorCode, data: Option<serde_json::Value>| {
            anyhow::Error::new(ServiceError::McpError(ErrorData::new(
                code,
                "auth required",
                data,
            )))
        };

        let valid = make(
            URL_ELICITATION_REQUIRED,
            Some(serde_json::json!({
                "elicitations": [
                    {"mode": "url", "url": "https://example.test/1", "message": "Sign in", "elicitationId": "one"},
                    {"mode": "url", "url": "https://example.test/2", "message": "Grant", "elicitationId": "two"}
                ]
            })),
        );
        let Some(ServerResult::InputRequiredResult(result)) =
            url_required(&valid, &url_meta, Surface::Modern)
        else {
            panic!("expected input_required");
        };
        assert!(result.request_state.is_none());

        let requests = result.input_requests.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.contains_key("url-one"));
        assert!(requests.contains_key("url-two"));

        assert!(url_required(&valid, &url_meta, Surface::Legacy).is_none());
        assert!(url_required(&valid, &form_meta, Surface::Modern).is_none());
        assert!(url_required(&valid, &RequestMetaObject::new(), Surface::Modern).is_none());
        assert!(
            url_required(
                &make(ErrorCode::INVALID_PARAMS, None),
                &url_meta,
                Surface::Modern
            )
            .is_none()
        );

        for bad in [
            None,
            Some(serde_json::json!({})),
            Some(serde_json::json!({"elicitations": []})),
            Some(
                serde_json::json!({"elicitations": [{"mode": "form", "url": "https://e.test", "message": "m", "elicitationId": "a"}]}),
            ),
            Some(
                serde_json::json!({"elicitations": [{"mode": "url", "url": "", "message": "m", "elicitationId": "a"}]}),
            ),
            Some(
                serde_json::json!({"elicitations": [{"mode": "url", "url": "https://e.test", "message": "m", "elicitationId": ""}]}),
            ),
            Some(
                serde_json::json!({"elicitations": [{"mode": "url", "url": "https://e.test", "message": "m"}]}),
            ),
            Some(serde_json::json!({"elicitations": [
                {"mode": "url", "url": "https://e.test/1", "message": "m", "elicitationId": "dup"},
                {"mode": "url", "url": "https://e.test/2", "message": "m", "elicitationId": "dup"}
            ]})),
        ] {
            assert!(
                url_required(
                    &make(URL_ELICITATION_REQUIRED, bad),
                    &url_meta,
                    Surface::Modern
                )
                .is_none(),
                "malformed -32042 must stay an error"
            );
        }
    }
}
