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

    pub(super) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(super) fn clear(&self) {
        self.lock().clear();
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
}

fn expired() -> ErrorData {
    Relay::Expired.error("input request expired; call again")
}

fn random_state() -> Result<String, ErrorData> {
    let mut bytes = [0_u8; STATE_TOKEN_BYTES];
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
}
