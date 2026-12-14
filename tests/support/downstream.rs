use rmcp::ClientHandler;
use rmcp::model::{
    ClientCapabilities, ClientConfig, Implementation, ProgressNotificationParam, ProtocolVersion,
};
use rmcp::service::{NotificationContext, RoleClient};
use tokio::sync::mpsc;

#[derive(Clone)]
pub(crate) struct Downstream {
    capabilities: ClientCapabilities,
    progress: mpsc::UnboundedSender<ProgressNotificationParam>,
}

impl Downstream {
    pub(crate) fn eliciting() -> Self {
        downstream(ClientCapabilities::builder().enable_elicitation().build()).0
    }
}

impl ClientHandler for Downstream {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            self.capabilities.clone(),
            Implementation::new("acceptance-downstream", "1"),
        )
        .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }

    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let _ = self.progress.send(params);
    }
}

pub(crate) fn downstream(
    capabilities: ClientCapabilities,
) -> (
    Downstream,
    mpsc::UnboundedReceiver<ProgressNotificationParam>,
) {
    let (progress, received) = mpsc::unbounded_channel();
    (
        Downstream {
            capabilities,
            progress,
        },
        received,
    )
}
