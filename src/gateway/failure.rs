use rmcp::{ErrorData, ServiceError};

const MAX_MESSAGE: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Relay {
    Busy,
    Timeout,
    Cancelled,
    Unavailable,
    Unsupported,
    UnknownUpstream,
}

impl Relay {
    fn tag(self) -> &'static str {
        match self {
            Relay::Busy => "busy",
            Relay::Timeout => "timeout",
            Relay::Cancelled => "cancelled",
            Relay::Unavailable => "unavailable",
            Relay::Unsupported => "unsupported",
            Relay::UnknownUpstream => "unknown_upstream",
        }
    }

    pub(crate) fn error(self, message: &'static str) -> ErrorData {
        let data = Some(serde_json::json!({ "relay": self.tag() }));
        match self {
            Relay::UnknownUpstream => ErrorData::invalid_params(message, data),
            _ => ErrorData::internal_error(message, data),
        }
    }
}

pub(crate) fn classify(error: &anyhow::Error) -> ErrorData {
    if let Some(relay) = error.downcast_ref::<ErrorData>() {
        return relay.clone();
    }
    if let Some(ServiceError::McpError(upstream)) = error.downcast_ref::<ServiceError>() {
        return forwarded(upstream);
    }
    if error
        .downcast_ref::<tokio::time::error::Elapsed>()
        .is_some()
    {
        return Relay::Timeout.error("upstream request timed out; call was not retried");
    }
    tracing::warn!("upstream request failed; run mcp-relay doctor");
    Relay::Unavailable.error("upstream unavailable; run mcp-relay doctor")
}

fn forwarded(upstream: &ErrorData) -> ErrorData {
    let message: String = upstream
        .message
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_MESSAGE)
        .collect();
    ErrorData::new(upstream.code, message, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ErrorCode;

    #[test]
    fn upstream_errors_keep_their_code_with_a_sanitised_capped_message() {
        let upstream = ErrorData::invalid_params(
            format!("bad\u{1b}[31m\nargument{}", "x".repeat(2 * MAX_MESSAGE)),
            Some(serde_json::json!({ "secret": "provider-data" })),
        );
        let error = classify(&anyhow::Error::new(ServiceError::McpError(upstream)));
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert!(error.message.starts_with("bad[31margument"));
        assert_eq!(error.message.chars().count(), MAX_MESSAGE);
        assert!(!error.message.chars().any(char::is_control));
        assert!(error.data.is_none(), "upstream data is dropped");
    }

    #[tokio::test]
    async fn relay_failures_are_tagged_by_kind() {
        let tag = |error: ErrorData| error.data.unwrap()["relay"].clone();
        assert_eq!(tag(classify(&anyhow::anyhow!("closed"))), "unavailable");
        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        let elapsed = anyhow::Error::new(elapsed).context("connect upstream");
        assert_eq!(tag(classify(&elapsed)), "timeout");
        let unsupported = anyhow::Error::new(Relay::Unsupported.error("task results"));
        assert_eq!(tag(classify(&unsupported)), "unsupported");
        let unknown = Relay::UnknownUpstream.error("unknown upstream");
        assert_eq!(unknown.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(tag(unknown), "unknown_upstream");
        for (relay, expected) in [
            (Relay::Busy, "busy"),
            (Relay::Cancelled, "cancelled"),
            (Relay::Timeout, "timeout"),
        ] {
            let error = relay.error("relay");
            assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
            assert_eq!(tag(error), expected);
        }
    }
}
