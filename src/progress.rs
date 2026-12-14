use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rmcp::model::{
    ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability,
    ProgressNotificationParam, ProgressToken,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient};
use rmcp::{ClientHandler, ErrorData};
use tokio::sync::{mpsc, oneshot};

const BUFFER: usize = 16;

type Senders = HashMap<ProgressToken, mpsc::Sender<ProgressNotificationParam>>;

#[derive(Debug, Clone, Default)]
pub(crate) struct Progress(Arc<Mutex<Senders>>);

#[derive(Debug)]
pub(crate) struct Subscription {
    progress: Progress,
    token: ProgressToken,
    pub(crate) receiver: mpsc::Receiver<ProgressNotificationParam>,
}

impl Progress {
    pub(crate) fn subscribe(&self, token: ProgressToken) -> Subscription {
        let (sender, receiver) = mpsc::channel(BUFFER);
        self.senders().insert(token.clone(), sender);
        Subscription {
            progress: self.clone(),
            token,
            receiver,
        }
    }

    fn dispatch(&self, params: ProgressNotificationParam) {
        let sender = self.senders().get(&params.progress_token).cloned();
        if let Some(sender) = sender {
            let _ = sender.try_send(params);
        }
    }

    fn senders(&self) -> MutexGuard<'_, Senders> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let removed = self.progress.senders().remove(&self.token);
        drop(removed);
    }
}

#[derive(Debug)]
pub(crate) struct Ask {
    pub(crate) params: ElicitRequestParams,
    pub(crate) reply: oneshot::Sender<ElicitResult>,
}

#[derive(Debug, Default)]
struct InboxState {
    next: u64,
    active: usize,
    slots: Vec<(u64, ElicitationCapability, mpsc::Sender<Ask>)>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Inbox(Arc<Mutex<InboxState>>);

#[derive(Debug)]
pub(crate) struct ActiveGuard {
    inbox: Inbox,
    id: Option<u64>,
}

impl Inbox {
    pub(crate) fn enter(
        &self,
        capability: Option<ElicitationCapability>,
    ) -> (ActiveGuard, Option<mpsc::Receiver<Ask>>) {
        let mut state = self.state();
        state.active += 1;
        let (id, receiver) = match capability {
            None => (None, None),
            Some(capability) => {
                let id = state.next;
                state.next = state.next.wrapping_add(1);
                let (sender, receiver) = mpsc::channel(1);
                state.slots.push((id, capability, sender));
                (Some(id), Some(receiver))
            }
        };
        let guard = ActiveGuard {
            inbox: self.clone(),
            id,
        };
        (guard, receiver)
    }

    pub(crate) fn route(
        &self,
        params: ElicitRequestParams,
    ) -> Option<oneshot::Receiver<ElicitResult>> {
        let state = self.state();
        if state.active != 1 || state.slots.len() != 1 {
            return None;
        }
        let (_, capability, sender) = state.slots.first()?;
        if !supports_elicitation(capability, &params) {
            return None;
        }
        let (reply, receiver) = oneshot::channel();
        sender.try_send(Ask { params, reply }).ok()?;
        Some(receiver)
    }

    fn state(&self) -> MutexGuard<'_, InboxState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let mut state = self.inbox.state();
        state.active = state.active.saturating_sub(1);
        if let Some(id) = self.id {
            state.slots.retain(|(slot_id, _, _)| *slot_id != id);
        }
    }
}

pub(crate) fn supports_elicitation(
    capability: &ElicitationCapability,
    params: &ElicitRequestParams,
) -> bool {
    match params {
        ElicitRequestParams::FormElicitationParams { .. } => {
            capability.form.is_some() || capability.url.is_none()
        }
        ElicitRequestParams::UrlElicitationParams { .. } => capability.url.is_some(),
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UpstreamClient {
    pub(crate) info: ClientConfig,
    pub(crate) progress: Progress,
    pub(crate) inbox: Inbox,
}

impl ClientHandler for UpstreamClient {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.dispatch(params);
    }

    async fn create_elicitation(
        &self,
        params: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let Some(reply) = self.inbox.route(params) else {
            return Ok(ElicitResult::new(ElicitationAction::Cancel));
        };
        let result = tokio::select! {
            result = reply => result.unwrap_or_else(|_| ElicitResult::new(ElicitationAction::Cancel)),
            () = context.ct.cancelled() => ElicitResult::new(ElicitationAction::Cancel),
        };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::NumberOrString;

    #[test]
    fn notifications_reach_only_live_subscribers_and_never_block() {
        let progress = Progress::default();
        let token = ProgressToken(NumberOrString::Number(7));
        let mut subscription = progress.subscribe(token.clone());
        for step in 0..BUFFER + 4 {
            progress.dispatch(ProgressNotificationParam::new(
                token.clone(),
                f64::from(u32::try_from(step).unwrap()),
            ));
        }
        progress.dispatch(ProgressNotificationParam::new(
            ProgressToken(NumberOrString::Number(8)),
            1.0,
        ));
        let mut received = 0;
        while subscription.receiver.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, BUFFER, "the buffer is bounded and drops overflow");
        drop(subscription);
        assert!(progress.senders().is_empty(), "dropping unsubscribes");
    }
}
