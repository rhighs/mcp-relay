use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use rmcp::model::{
    ClientRequest, ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
    InputRequest, InputRequests, InputRequiredResult, InputResponses, ProgressNotificationParam,
    ProgressToken, RequestMetaObject, ServerResult,
};
use rmcp::service::{
    Peer, PeerRequestOptions, RequestContext, RequestHandle, RoleClient, RoleServer,
};
use rmcp::{ErrorData, ServiceError};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::Surface;
use super::failure::{Relay, URL_ELICITATION_REQUIRED};
use super::forward::{Abandon, advances, forwarded_meta, send_direct, unsupported};
use crate::progress::{ActiveGuard, Ask, Subscription, supports_elicitation};
use crate::upstream::Connection;

const STATE_PREFIX: &str = "mcp-relay:";

const ELICITATION_KEY: &str = "elicitation";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Key {
    Tool(String),
    Prompt(String),
    Resource(String),
}

#[derive(Debug)]
enum Step {
    Ask(Ask),
    Done(Result<ServerResult>),
}

#[derive(Debug)]
struct Call {
    key: Key,
    steps: mpsc::Receiver<Step>,
    done: CancellationToken,
    created: Instant,
}

#[derive(Debug)]
struct Entry {
    call: Call,
    reply: oneshot::Sender<ElicitResult>,
}

struct Evict {
    parked: Parked,
    done: CancellationToken,
}

impl Drop for Evict {
    fn drop(&mut self) {
        self.done.cancel();
        self.parked
            .lock()
            .retain(|_, entry| !entry.call.done.is_cancelled());
    }
}

#[derive(Debug, Clone)]
pub(super) struct Parked {
    entries: Arc<Mutex<HashMap<String, Entry>>>,
    capacity: usize,
    timeout: Duration,
}

impl Parked {
    pub(super) fn new(capacity: usize, timeout: Duration) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            capacity,
            timeout,
        }
    }

    pub(super) fn clear(&self) {
        self.lock().clear();
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sweep(&self, entries: &mut HashMap<String, Entry>) {
        entries.retain(|_, entry| {
            !entry.reply.is_closed()
                && !entry.call.done.is_cancelled()
                && entry.call.created.elapsed() < self.timeout
        });
    }

    fn insert(
        &self,
        call: Call,
        reply: oneshot::Sender<ElicitResult>,
    ) -> Result<String, ErrorData> {
        let mut entries = self.lock();
        self.sweep(&mut entries);
        if call.done.is_cancelled() {
            return Err(expired());
        }
        if entries.len() >= self.capacity {
            return Err(Relay::Busy.error("relay is busy; retry later"));
        }
        let state = random_state()?;
        entries.insert(state.clone(), Entry { call, reply });
        Ok(state)
    }

    fn claim(&self, state: &str, key: &Key) -> Result<Entry, ErrorData> {
        let mut entries = self.lock();
        self.sweep(&mut entries);
        if !entries
            .get(state)
            .is_some_and(|entry| &entry.call.key == key)
        {
            return Err(expired());
        }
        entries.remove(state).ok_or_else(expired)
    }

    pub(super) async fn resume(
        &self,
        state: &str,
        key: Key,
        responses: Option<InputResponses>,
        meta: &RequestMetaObject,
        surface: Surface,
    ) -> Result<ServerResult> {
        let entry = self.claim(state, &key).map_err(anyhow::Error::new)?;
        let answer = responses
            .as_ref()
            .and_then(|responses| responses.get(ELICITATION_KEY))
            .cloned()
            .and_then(|value| serde_json::from_value::<ElicitResult>(value).ok())
            .unwrap_or_else(|| ElicitResult::new(ElicitationAction::Cancel));
        if entry.reply.send(answer).is_err() {
            return Err(anyhow::Error::new(expired()));
        }
        self.await_step(entry.call, meta, surface).await
    }

    async fn await_step(
        &self,
        mut call: Call,
        meta: &RequestMetaObject,
        surface: Surface,
    ) -> Result<ServerResult> {
        let remaining = self.timeout.saturating_sub(call.created.elapsed());
        match tokio::time::timeout(remaining, call.steps.recv()).await? {
            Some(Step::Done(Ok(result))) => Ok(result),
            Some(Step::Done(Err(error))) => match url_required(&error, meta, surface) {
                Some(required) => Ok(required),
                None => Err(error),
            },
            Some(Step::Ask(ask)) => {
                let supported = surface.is_modern()
                    && meta
                        .client_capabilities()
                        .and_then(|capabilities| capabilities.elicitation)
                        .is_some_and(|capability| supports_elicitation(&capability, &ask.params));
                if !supported {
                    return Err(unsupported());
                }
                let state = self.insert(call, ask.reply).map_err(anyhow::Error::new)?;
                Ok(elicit_result(ask.params, state))
            }
            None => Err(anyhow::anyhow!("upstream call ended")),
        }
    }
}

fn expired() -> ErrorData {
    Relay::Expired.error("input request expired; call again")
}

fn random_state() -> Result<String, ErrorData> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| ErrorData::internal_error("secure random source unavailable", None))?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{STATE_PREFIX}{hex}"))
}

fn elicit_result(params: ElicitRequestParams, state: String) -> ServerResult {
    let mut requests = InputRequests::new();
    requests.insert(
        ELICITATION_KEY.to_owned(),
        InputRequest::Elicitation(ElicitRequest::new(params)),
    );
    ServerResult::InputRequiredResult(InputRequiredResult::new(Some(requests), Some(state)))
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

pub(super) fn strip_mrtr(request: &mut ClientRequest) {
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

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UrlElicitation {
    mode: String,
    url: String,
    message: String,
    elicitation_id: String,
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
        let entry: UrlElicitation = serde_json::from_value(item.clone()).ok()?;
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

type ProgressForwarder = (Peer<RoleServer>, ProgressToken, Subscription, Option<f64>);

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
                        if let Some((downstream, token, _, last)) = self.progress.as_mut()
                            && advances(last, update.progress)
                        {
                            let mut params =
                                ProgressNotificationParam::new(token.clone(), update.progress);
                            params.total = update.total;
                            params.message = update.message;
                            let _ = downstream.notify_progress(params).await;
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
        Some((_, _, subscription, _)) => subscription.receiver.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) async fn send_legacy(
    peer: &Peer<RoleClient>,
    connection: &Connection,
    parked: &Parked,
    key: Option<Key>,
    context: &RequestContext<RoleServer>,
    mut request: ClientRequest,
) -> Result<ServerResult> {
    strip_mrtr(&mut request);
    let surface = Surface::of(context);
    let capability = key.as_ref().filter(|_| surface.is_modern()).and_then(|_| {
        context
            .meta
            .client_capabilities()
            .and_then(|capabilities| capabilities.elicitation)
    });
    let (guard, asks) = connection.inbox().enter(capability);
    let meta = forwarded_meta(&context.meta);
    let (Some(key), Some(asks)) = (key, asks) else {
        let _guard = guard;
        return send_direct(peer, connection.progress(), context, meta, request).await;
    };
    let handle = peer
        .send_request_with_option(request, PeerRequestOptions::no_options().with_meta(meta))
        .await?;
    let abandon = Abandon::new(peer.clone(), handle.id.clone());
    let progress = context.meta.get_progress_token().map(|token| {
        (
            context.peer.clone(),
            token,
            connection
                .progress()
                .subscribe(handle.progress_token.clone()),
            None,
        )
    });
    let (steps_tx, steps_rx) = mpsc::channel(1);
    let done = CancellationToken::new();
    let created = Instant::now();
    tokio::spawn(
        Drive {
            _guard: guard,
            _evict: Evict {
                parked: parked.clone(),
                done: done.clone(),
            },
            abandon,
            progress,
            handle,
            asks,
            steps: steps_tx,
            timeout: parked.timeout,
        }
        .run(),
    );
    let call = Call {
        key,
        steps: steps_rx,
        done,
        created,
    };
    parked.await_step(call, &context.meta, surface).await
}

#[cfg(test)]
#[path = "legacy_tests.rs"]
mod tests;
