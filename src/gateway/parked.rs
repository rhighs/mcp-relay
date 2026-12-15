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
use crate::upstream::{Ask, Connection, supports_elicitation};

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
    pub(super) connection: Connection,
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
        connection: &Connection,
        responses: Option<InputResponses>,
        meta: &RequestMetaObject,
        surface: Surface,
    ) -> Result<ServerResult> {
        let entry = self
            .claim(state, &key, connection)
            .map_err(anyhow::Error::new)?;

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

    fn claim(&self, token: &str, key: &Key, connection: &Connection) -> Result<Entry, ErrorData> {
        let mut state = self.lock();
        sweep(&mut state);

        if !state.entries.get(token).is_some_and(|entry| {
            &entry.call.key == key && entry.call.connection.same_instance(connection)
        }) {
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

    fn sample_connection() -> Connection {
        Connection::new(crate::config::Upstream::Stdio {
            command: "fixture".into(),
            args: Vec::new(),
            enabled: true,
            disclosure: crate::config::UpstreamDisclosure::Inherit,
        })
    }

    fn call_for(
        key: Key,
        connection: &Connection,
        done: CancellationToken,
    ) -> (Call, mpsc::Sender<Step>) {
        let (tx, steps) = mpsc::channel(1);
        (
            Call {
                key,
                connection: connection.clone(),
                steps,
                done,
                created: Instant::now(),
            },
            tx,
        )
    }

    #[test]
    fn parked_entries_are_single_use_key_and_connection_bound_capped_and_swept() {
        let conn = sample_connection();
        let other = sample_connection();
        let parked = Parked::new(2, Duration::from_secs(60));
        let (reply_a, _rx_a) = oneshot::channel();
        let (call_a, _tx_a) = call_for(Key::Tool("s__a".into()), &conn, conn.eviction_token());
        let state_a = parked.insert(call_a, reply_a).unwrap();
        assert!(state_a.starts_with(STATE_PREFIX));
        assert_eq!(state_a.len(), STATE_PREFIX.len() + STATE_TOKEN_BYTES * 2);

        let (reply_b, rx_b) = oneshot::channel();
        let (call_b, _tx_b) = call_for(Key::Tool("s__b".into()), &conn, conn.eviction_token());
        let state_b = parked.insert(call_b, reply_b).unwrap();

        let (reply_c, _rx_c) = oneshot::channel();
        let (call_c, _tx_c) = call_for(Key::Tool("s__c".into()), &conn, conn.eviction_token());
        let busy = parked.insert(call_c, reply_c).unwrap_err();
        assert_eq!(busy.data.unwrap()["relay"], "busy");

        let wrong_key = parked
            .claim(&state_a, &Key::Prompt("s__a".into()), &conn)
            .unwrap_err();
        assert_eq!(wrong_key.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(wrong_key.data.unwrap()["relay"], "expired");

        let wrong_conn = parked
            .claim(&state_a, &Key::Tool("s__a".into()), &other)
            .unwrap_err();
        assert_eq!(wrong_conn.data.unwrap()["relay"], "expired");

        assert!(
            parked
                .claim(&state_a, &Key::Tool("s__a".into()), &conn)
                .is_ok()
        );
        let replay = parked
            .claim(&state_a, &Key::Tool("s__a".into()), &conn)
            .unwrap_err();
        assert_eq!(replay.data.unwrap()["relay"], "expired");

        drop(rx_b);
        let closed = parked
            .claim(&state_b, &Key::Tool("s__b".into()), &conn)
            .unwrap_err();
        assert_eq!(closed.data.unwrap()["relay"], "expired");

        let expired = Parked::new(1, Duration::ZERO);
        let (reply_d, _rx_d) = oneshot::channel();
        let (call_d, _tx_d) = call_for(Key::Resource("r".into()), &conn, conn.eviction_token());
        let state_d = expired.insert(call_d, reply_d).unwrap();
        let stale = expired
            .claim(&state_d, &Key::Resource("r".into()), &conn)
            .unwrap_err();
        assert_eq!(stale.data.unwrap()["relay"], "expired");

        let (reply_e, _rx_e) = oneshot::channel();
        let (call_e, _tx_e) = call_for(Key::Resource("r".into()), &conn, conn.eviction_token());
        assert!(expired.insert(call_e, reply_e).is_ok());
    }

    #[test]
    fn evict_guard_drops_parked_reply_immediately_and_rejects_late_inserts() {
        let conn = sample_connection();
        let parked = Parked::new(2, Duration::from_secs(60));
        let done = conn.eviction_token();
        let evict = Evict::new(parked.clone(), done.clone());

        let (reply, mut rx) = oneshot::channel();
        let (call, _tx) = call_for(Key::Tool("s__a".into()), &conn, done.clone());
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
        assert!(
            parked
                .claim(&state, &Key::Tool("s__a".into()), &conn)
                .is_err()
        );

        let (late_reply, _late_rx) = oneshot::channel();
        let (late_call, _late_tx) = call_for(Key::Tool("s__a".into()), &conn, done);
        let late = parked.insert(late_call, late_reply).unwrap_err();
        assert_eq!(late.data.unwrap()["relay"], "expired");
    }

    #[test]
    fn connection_eviction_sweeps_only_old_instance_and_rejects_late_parks() {
        let old_conn = sample_connection();
        let new_conn = sample_connection();
        let parked = Parked::new(1, Duration::from_secs(60));
        let key = Key::Tool("alpha__a".into());

        let (reply_old, mut rx_old) = oneshot::channel();
        let (call_old, _tx_old) = call_for(key.clone(), &old_conn, old_conn.eviction_token());
        let state_old = parked.insert(call_old, reply_old).unwrap();

        parked.reconfigure(2, Duration::from_secs(30));
        assert_eq!(parked.timeout(), Duration::from_secs(30));

        let (reply_new, mut rx_new) = oneshot::channel();
        let (call_new, _tx_new) = call_for(key.clone(), &new_conn, new_conn.eviction_token());
        let state_new = parked.insert(call_new, reply_new).unwrap();

        old_conn.evict();
        assert!(parked.claim(&state_old, &key, &old_conn).is_err());
        assert!(parked.claim(&state_old, &key, &new_conn).is_err());

        let (late_reply, _late_rx) = oneshot::channel();
        let (late_call, _late_tx) = call_for(key.clone(), &old_conn, old_conn.eviction_token());
        let late = parked.insert(late_call, late_reply).unwrap_err();
        assert_eq!(late.data.unwrap()["relay"], "expired");

        parked.reconfigure(2, Duration::from_secs(30));
        assert!(matches!(
            rx_old.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert!(matches!(
            rx_new.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(parked.claim(&state_new, &key, &new_conn).is_ok());
    }
}
