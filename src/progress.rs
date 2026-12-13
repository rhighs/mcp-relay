use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use rmcp::ClientHandler;
use rmcp::model::{ClientConfig, ProgressNotificationParam, ProgressToken};
use rmcp::service::{NotificationContext, RoleClient};
use tokio::sync::mpsc;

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

    fn senders(&self) -> std::sync::MutexGuard<'_, Senders> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let removed = self.progress.senders().remove(&self.token);
        drop(removed);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct UpstreamClient {
    pub(crate) info: ClientConfig,
    pub(crate) progress: Progress,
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
