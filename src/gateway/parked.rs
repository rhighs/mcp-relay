use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use rmcp::ErrorData;
use rmcp::model::{
    ElicitRequest, ElicitRequestParams, ElicitResult, ElicitationAction, InputRequest,
    InputRequests, InputRequiredResult, InputResponses, RequestMetaObject, ServerResult,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::failure::Relay;
use super::forward::unsupported;
use super::legacy::url_required;
use super::surface::Surface;
use crate::upstream::{Ask, supports_elicitation};

pub(super) const STATE_PREFIX: &str = "mcp-relay:";

const ELICITATION_KEY: &str = "elicitation";

const STATE_TOKEN_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Key {
    Tool(String),
    Prompt(String),
    Resource(String),
}

impl Key {
    pub(super) fn belongs_to(&self, upstream: &str) -> bool {
        match self {
            Self::Tool(name) | Self::Prompt(name) => {
                crate::naming::split_name(name).is_ok_and(|(owner, _)| owner == upstream)
            }
            Self::Resource(uri) => {
                crate::naming::parse_resource(uri).is_ok_and(|(owner, _)| owner == upstream)
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum Step {
    Ask(Ask),
    Done(Result<ServerResult>),
}

#[derive(Debug)]
pub(super) struct Call {
    pub(super) key: Key,
    pub(super) steps: mpsc::Receiver<Step>,
    pub(super) done: CancellationToken,
    pub(super) created: Instant,
}

#[derive(Debug)]
struct Entry {
    call: Call,
    reply: oneshot::Sender<ElicitResult>,
}

#[derive(Debug)]
struct ParkedState {
    entries: HashMap<String, Entry>,
    capacity: usize,
    timeout: Duration,
}

#[must_use]
#[derive(Debug)]
pub(super) struct Evict {
    parked: Parked,
    done: CancellationToken,
}

impl Evict {
    pub(super) fn new(parked: Parked, done: CancellationToken) -> Self {
        Self { parked, done }
    }
}

impl Drop for Evict {
    fn drop(&mut self) {
        self.done.cancel();
        self.parked
            .lock()
            .entries
            .retain(|_, entry| !entry.call.done.is_cancelled());
    }
}

#[derive(Debug, Clone)]
pub(super) struct Parked {
    state: Arc<Mutex<ParkedState>>,
}

impl Parked {
    pub(super) fn new(capacity: usize, timeout: Duration) -> Self {
        Self {
            state: Arc::new(Mutex::new(ParkedState {
                entries: HashMap::new(),
                capacity,
                timeout,
            })),
        }
    }

    pub(super) fn timeout(&self) -> Duration {
        self.lock().timeout
    }

    pub(super) fn reconfigure(&self, capacity: usize, timeout: Duration) {
        let mut state = self.lock();
        state.capacity = capacity;
        state.timeout = timeout;
        sweep(&mut state);
    }

    pub(super) fn evict_upstream(&self, upstream: &str) {
        let mut state = self.lock();
        state.entries.retain(|_, entry| {
            if entry.call.key.belongs_to(upstream) {
                entry.call.done.cancel();
                false
            } else {
                true
            }
        });
    }

    pub(super) fn clear(&self) {
        let mut state = self.lock();
        for entry in state.entries.values() {
            entry.call.done.cancel();
        }
        state.entries.clear();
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
            .and_then(|mut map| map.remove(ELICITATION_KEY))
            .and_then(|value| serde_json::from_value::<ElicitResult>(value).ok())
            .unwrap_or_else(|| ElicitResult::new(ElicitationAction::Cancel));

        if entry.reply.send(answer).is_err() {
            return Err(anyhow::Error::new(expired()));
        }

        self.await_step(entry.call, meta, surface).await
    }

    pub(super) async fn await_step(
        &self,
        mut call: Call,
        meta: &RequestMetaObject,
        surface: Surface,
    ) -> Result<ServerResult> {
        let remaining = self.timeout().saturating_sub(call.created.elapsed());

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

    fn lock(&self) -> MutexGuard<'_, ParkedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn insert(
        &self,
        call: Call,
        reply: oneshot::Sender<ElicitResult>,
    ) -> Result<String, ErrorData> {
        let mut state = self.lock();
        sweep(&mut state);

        if call.done.is_cancelled() {
            return Err(expired());
        }
        if state.entries.len() >= state.capacity {
            return Err(Relay::Busy.error("relay is busy; retry later"));
        }

        let token = random_state()?;
        state.entries.insert(token.clone(), Entry { call, reply });

        Ok(token)
    }

    fn claim(&self, token: &str, key: &Key) -> Result<Entry, ErrorData> {
        let mut state = self.lock();
        sweep(&mut state);

        if !state
            .entries
            .get(token)
            .is_some_and(|entry| &entry.call.key == key)
        {
            return Err(expired());
        }

        state.entries.remove(token).ok_or_else(expired)
    }
}

fn sweep(state: &mut ParkedState) {
    let timeout = state.timeout;
    state.entries.retain(|_, entry| {
        !entry.reply.is_closed()
            && !entry.call.done.is_cancelled()
            && entry.call.created.elapsed() < timeout
    });
}

fn expired() -> ErrorData {
    Relay::Expired.error("input request expired; call again")
}

fn random_state() -> Result<String, ErrorData> {
    let hex = crate::storage::random_hex_bytes(STATE_TOKEN_BYTES)
        .map_err(|_| ErrorData::internal_error("secure random source unavailable", None))?;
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

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<Parked>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ErrorCode;

    fn call_for(key: Key, done: CancellationToken) -> (Call, mpsc::Sender<Step>) {
        let (tx, steps) = mpsc::channel(1);
        (
            Call {
                key,
                steps,
                done,
                created: Instant::now(),
            },
            tx,
        )
    }

    #[test]
    fn parked_entries_are_single_use_key_bound_capped_and_swept() {
        let parked = Parked::new(2, Duration::from_secs(60));
        let (reply_a, _rx_a) = oneshot::channel();
        let (call_a, _tx_a) = call_for(Key::Tool("s__a".into()), CancellationToken::new());
        let state_a = parked.insert(call_a, reply_a).unwrap();
        assert!(state_a.starts_with(STATE_PREFIX));
        assert_eq!(state_a.len(), STATE_PREFIX.len() + STATE_TOKEN_BYTES * 2);

        let (reply_b, rx_b) = oneshot::channel();
        let (call_b, _tx_b) = call_for(Key::Tool("s__b".into()), CancellationToken::new());
        let state_b = parked.insert(call_b, reply_b).unwrap();

        let (reply_c, _rx_c) = oneshot::channel();
        let (call_c, _tx_c) = call_for(Key::Tool("s__c".into()), CancellationToken::new());
        let busy = parked.insert(call_c, reply_c).unwrap_err();
        assert_eq!(busy.data.unwrap()["relay"], "busy");

        let wrong_key = parked
            .claim(&state_a, &Key::Prompt("s__a".into()))
            .unwrap_err();
        assert_eq!(wrong_key.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(wrong_key.data.unwrap()["relay"], "expired");

        assert!(parked.claim(&state_a, &Key::Tool("s__a".into())).is_ok());
        let replay = parked
            .claim(&state_a, &Key::Tool("s__a".into()))
            .unwrap_err();
        assert_eq!(replay.data.unwrap()["relay"], "expired");

        drop(rx_b);
        let closed = parked
            .claim(&state_b, &Key::Tool("s__b".into()))
            .unwrap_err();
        assert_eq!(closed.data.unwrap()["relay"], "expired");

        let expired = Parked::new(1, Duration::ZERO);
        let (reply_d, _rx_d) = oneshot::channel();
        let (call_d, _tx_d) = call_for(Key::Resource("r".into()), CancellationToken::new());
        let state_d = expired.insert(call_d, reply_d).unwrap();
        let stale = expired
            .claim(&state_d, &Key::Resource("r".into()))
            .unwrap_err();
        assert_eq!(stale.data.unwrap()["relay"], "expired");

        let (reply_e, _rx_e) = oneshot::channel();
        let (call_e, _tx_e) = call_for(Key::Resource("r".into()), CancellationToken::new());
        assert!(expired.insert(call_e, reply_e).is_ok());
    }

    #[test]
    fn evict_guard_drops_parked_reply_immediately_and_rejects_late_inserts() {
        let parked = Parked::new(2, Duration::from_secs(60));
        let done = CancellationToken::new();
        let evict = Evict::new(parked.clone(), done.clone());

        let (reply, mut rx) = oneshot::channel();
        let (call, _tx) = call_for(Key::Tool("s__a".into()), done.clone());
        let state = parked.insert(call, reply).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        drop(evict);
        assert!(matches!(
            rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(parked.claim(&state, &Key::Tool("s__a".into())).is_err());

        let (late_reply, _late_rx) = oneshot::channel();
        let (late_call, _late_tx) = call_for(Key::Tool("s__a".into()), done);
        let late = parked.insert(late_call, late_reply).unwrap_err();
        assert_eq!(late.data.unwrap()["relay"], "expired");
    }

    #[test]
    fn reconfigure_and_evict_upstream_update_limits_and_scope_evictions() {
        assert!(Key::Tool("alpha__echo".into()).belongs_to("alpha"));
        assert!(!Key::Tool("alpha__echo".into()).belongs_to("alp"));
        assert!(Key::Prompt("alpha__greet".into()).belongs_to("alpha"));
        assert!(
            Key::Resource(crate::naming::resource_uri("alpha", "file:///doc")).belongs_to("alpha")
        );
        assert!(
            !Key::Resource(crate::naming::resource_uri("beta", "file:///doc")).belongs_to("alpha")
        );

        let parked = Parked::new(1, Duration::from_secs(60));
        let (reply_a, mut rx_a) = oneshot::channel();
        let (call_a, _tx_a) = call_for(Key::Tool("alpha__a".into()), CancellationToken::new());
        let state_a = parked.insert(call_a, reply_a).unwrap();

        parked.reconfigure(2, Duration::from_secs(30));
        assert_eq!(parked.timeout(), Duration::from_secs(30));

        let (reply_b, mut rx_b) = oneshot::channel();
        let (call_b, _tx_b) = call_for(Key::Tool("beta__b".into()), CancellationToken::new());
        let state_b = parked.insert(call_b, reply_b).unwrap();

        parked.evict_upstream("alpha");
        assert!(matches!(
            rx_a.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            rx_b.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            parked
                .claim(&state_a, &Key::Tool("alpha__a".into()))
                .is_err()
        );
        assert!(parked.claim(&state_b, &Key::Tool("beta__b".into())).is_ok());
    }
}
