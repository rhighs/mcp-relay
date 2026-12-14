use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rmcp::model::{
    ClientConfig, ElicitRequestParams, ElicitResult, ElicitationAction, ElicitationCapability,
    ProgressNotificationParam,
};
use rmcp::service::{NotificationContext, RequestContext, RoleClient};
use rmcp::{ClientHandler, ErrorData};
use tokio::sync::{mpsc, oneshot};

use super::progress::Progress;

#[derive(Debug)]
pub(crate) struct Ask {
    pub(crate) params: ElicitRequestParams,
    pub(crate) reply: oneshot::Sender<ElicitResult>,
}

#[derive(Debug)]
struct Slot {
    id: u64,
    capability: ElicitationCapability,
    sender: mpsc::Sender<Ask>,
}

#[derive(Debug, Default)]
struct InboxState {
    next: u64,
    active: usize,
    slots: Vec<Slot>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Inbox(Arc<Mutex<InboxState>>);

#[must_use]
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
                state.slots.push(Slot {
                    id,
                    capability,
                    sender,
                });
                (Some(id), Some(receiver))
            }
        };

        let guard = ActiveGuard {
            inbox: self.clone(),
            id,
        };

        (guard, receiver)
    }

    fn route(&self, params: ElicitRequestParams) -> Option<oneshot::Receiver<ElicitResult>> {
        let state = self.state();
        if state.active != 1 || state.slots.len() != 1 {
            return None;
        }

        let slot = state.slots.first()?;
        if !supports_elicitation(&slot.capability, &params) {
            return None;
        }

        let (reply, receiver) = oneshot::channel();
        slot.sender.try_send(Ask { params, reply }).ok()?;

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
            state.slots.retain(|slot| slot.id != id);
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
pub(super) struct UpstreamClient {
    pub(super) info: ClientConfig,
    pub(super) progress: Progress,
    pub(super) inbox: Inbox,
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

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<Inbox>();
    assert_send_sync::<UpstreamClient>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{FormElicitationCapability, UrlElicitationCapability};

    fn form_params() -> ElicitRequestParams {
        serde_json::from_value(serde_json::json!({
            "mode": "form",
            "message": "Confirm?",
            "requestedSchema": {"type": "object", "properties": {"ok": {"type": "boolean"}}}
        }))
        .unwrap()
    }

    fn url_params() -> ElicitRequestParams {
        ElicitRequestParams::UrlElicitationParams {
            meta: None,
            message: "Open URL".into(),
            url: "https://example.test/auth".into(),
            elicitation_id: "id-1".into(),
        }
    }

    #[test]
    fn inbox_routes_only_when_a_single_call_is_active() {
        let inbox = Inbox::default();
        assert!(inbox.route(form_params()).is_none());

        let (plain, none) = inbox.enter(None);
        assert!(none.is_none());
        assert!(inbox.route(form_params()).is_none());
        drop(plain);

        let (first, asks) = inbox.enter(Some(ElicitationCapability::new()));
        let mut asks = asks.unwrap();
        assert!(inbox.route(url_params()).is_none());

        let receiver = inbox.route(form_params()).unwrap();
        let ask = asks.try_recv().unwrap();
        ask.reply
            .send(ElicitResult::new(ElicitationAction::Accept))
            .unwrap();
        assert_eq!(
            receiver.blocking_recv().unwrap().action,
            ElicitationAction::Accept
        );

        let (second, _other) = inbox.enter(Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        ));
        assert!(inbox.route(form_params()).is_none());
        drop(second);

        let receiver = inbox.route(form_params()).unwrap();
        let ask = asks.try_recv().unwrap();
        drop(ask);
        assert!(receiver.blocking_recv().is_err());

        drop(first);
        assert!(inbox.route(form_params()).is_none());
    }
}
