use rmcp::model::ErrorCode;
use rmcp::{ErrorData, ServiceError};

use super::surface::Surface;
use crate::naming::resource_uri;

const MAX_MESSAGE: usize = 512;

pub(super) const URL_ELICITATION_REQUIRED: ErrorCode = ErrorCode(-32042);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    General,
    ReadResource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Relay {
    Busy,
    Timeout,
    Cancelled,
    Unavailable,
    Unsupported,
    UnknownUpstream,
    Expired,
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
            Relay::Expired => "expired",
        }
    }

    pub(super) fn error(self, message: &'static str) -> ErrorData {
        let data = Some(serde_json::json!({ "relay": self.tag() }));

        match self {
            Relay::UnknownUpstream | Relay::Expired => ErrorData::invalid_params(message, data),
            _ => ErrorData::internal_error(message, data),
        }
    }
}

pub(super) fn classify(
    error: &anyhow::Error,
    name: &str,
    surface: Surface,
    scope: Scope,
) -> ErrorData {
    if let Some(relay) = error.downcast_ref::<ErrorData>() {
        return relay.clone();
    }

    if let Some(ServiceError::McpError(upstream)) = error.downcast_ref::<ServiceError>() {
        return forwarded(upstream, name, surface, scope);
    }

    if error
        .downcast_ref::<tokio::time::error::Elapsed>()
        .is_some()
    {
        return Relay::Timeout.error("upstream request timed out; call was not retried");
    }

    tracing::warn!(
        upstream = name,
        "upstream request failed; run mcp-relay doctor"
    );
    Relay::Unavailable.error("upstream unavailable; run mcp-relay doctor")
}

fn forwarded(upstream: &ErrorData, name: &str, surface: Surface, scope: Scope) -> ErrorData {
    match upstream.code {
        ErrorCode::UNSUPPORTED_PROTOCOL_VERSION => {
            return Relay::Unsupported.error("upstream rejected the relay protocol version");
        }
        ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY => {
            return Relay::Unsupported
                .error("upstream needs a capability the relay cannot provide");
        }
        ErrorCode::HEADER_MISMATCH => {
            return Relay::Unavailable.error("upstream rejected the relay request headers");
        }
        _ => {}
    }

    let message: String = upstream
        .message
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_MESSAGE)
        .collect();

    let code = if surface.is_modern() && upstream.code == ErrorCode::RESOURCE_NOT_FOUND {
        ErrorCode::INVALID_PARAMS
    } else {
        upstream.code
    };

    ErrorData::new(code, message, normative(upstream, name, scope))
}

fn normative(upstream: &ErrorData, name: &str, scope: Scope) -> Option<serde_json::Value> {
    let data = upstream.data.as_ref()?;

    match upstream.code {
        URL_ELICITATION_REQUIRED => {
            let elicitations = data.get("elicitations")?.as_array()?;
            Some(serde_json::json!({ "elicitations": elicitations }))
        }
        ErrorCode::RESOURCE_NOT_FOUND => {
            let uri = data.get("uri")?.as_str()?;
            Some(serde_json::json!({ "uri": resource_uri(name, uri) }))
        }
        ErrorCode::INVALID_PARAMS if scope == Scope::ReadResource => {
            let uri = data.get("uri")?.as_str()?;
            Some(serde_json::json!({ "uri": resource_uri(name, uri) }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upstream(code: ErrorCode, data: serde_json::Value) -> ErrorData {
        let error = ErrorData::new(code, "upstream", Some(data));
        classify(
            &anyhow::Error::new(ServiceError::McpError(error)),
            "git",
            Surface::Modern,
            Scope::General,
        )
    }

    #[test]
    fn upstream_errors_keep_their_code_with_a_sanitised_capped_message() {
        let upstream = ErrorData::invalid_params(
            format!("bad\u{1b}[31m\nargument{}", "x".repeat(2 * MAX_MESSAGE)),
            Some(serde_json::json!({ "secret": "provider-data" })),
        );

        let error = classify(
            &anyhow::Error::new(ServiceError::McpError(upstream)),
            "git",
            Surface::Modern,
            Scope::General,
        );

        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        assert!(error.message.starts_with("bad[31margument"));
        assert_eq!(error.message.chars().count(), MAX_MESSAGE);
        assert!(!error.message.chars().any(char::is_control));
        assert!(error.data.is_none(), "upstream data is dropped");
    }

    #[test]
    fn hop_level_codes_become_relay_errors() {
        for (code, tag) in [
            (ErrorCode::UNSUPPORTED_PROTOCOL_VERSION, "unsupported"),
            (ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY, "unsupported"),
            (ErrorCode::HEADER_MISMATCH, "unavailable"),
        ] {
            let error = upstream(code, serde_json::json!({"supported": ["x"]}));
            assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
            assert_eq!(error.data.unwrap(), serde_json::json!({ "relay": tag }));
        }
    }

    #[test]
    fn normative_data_is_kept_and_sanitised() {
        let elicitations = serde_json::json!([{"mode": "url", "url": "https://example.test"}]);
        let error = upstream(
            URL_ELICITATION_REQUIRED,
            serde_json::json!({"elicitations": elicitations, "secret": "x"}),
        );
        assert_eq!(error.code, URL_ELICITATION_REQUIRED);
        assert_eq!(
            error.data.unwrap(),
            serde_json::json!({"elicitations": elicitations})
        );

        let error = upstream(
            ErrorCode::RESOURCE_NOT_FOUND,
            serde_json::json!({"uri": "file:///a", "secret": "x"}),
        );
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        let expected = serde_json::json!({"uri": resource_uri("git", "file:///a")});
        assert_eq!(error.data.unwrap(), expected);

        let legacy = classify(
            &anyhow::Error::new(ServiceError::McpError(ErrorData::new(
                ErrorCode::RESOURCE_NOT_FOUND,
                "missing",
                Some(serde_json::json!({"uri": "file:///a"})),
            ))),
            "git",
            Surface::Legacy,
            Scope::General,
        );
        assert_eq!(legacy.code, ErrorCode::RESOURCE_NOT_FOUND);
        assert_eq!(legacy.data.unwrap(), expected);

        let read_invalid = classify(
            &anyhow::Error::new(ServiceError::McpError(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                "missing",
                Some(serde_json::json!({"uri": "file:///a", "secret": "x"})),
            ))),
            "git",
            Surface::Modern,
            Scope::ReadResource,
        );
        assert_eq!(read_invalid.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(read_invalid.data.unwrap(), expected);

        let tool_invalid = upstream(
            ErrorCode::INVALID_PARAMS,
            serde_json::json!({"uri": "file:///a"}),
        );
        assert!(tool_invalid.data.is_none());

        let error = upstream(ErrorCode::RESOURCE_NOT_FOUND, serde_json::json!({"uri": 1}));
        assert!(error.data.is_none());
    }

    #[tokio::test]
    async fn relay_failures_are_tagged_by_kind() {
        let tag = |error: ErrorData| error.data.unwrap()["relay"].clone();

        assert_eq!(
            tag(classify(
                &anyhow::anyhow!("closed"),
                "git",
                Surface::Modern,
                Scope::General
            )),
            "unavailable"
        );

        let elapsed = tokio::time::timeout(std::time::Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        let elapsed = anyhow::Error::new(elapsed).context("connect upstream");
        assert_eq!(
            tag(classify(&elapsed, "git", Surface::Modern, Scope::General)),
            "timeout"
        );

        let unsupported = anyhow::Error::new(Relay::Unsupported.error("task results"));
        assert_eq!(
            tag(classify(
                &unsupported,
                "git",
                Surface::Modern,
                Scope::General
            )),
            "unsupported"
        );

        let unknown = Relay::UnknownUpstream.error("unknown upstream");
        assert_eq!(unknown.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(tag(unknown), "unknown_upstream");

        let expired = Relay::Expired.error("input request expired; call again");
        assert_eq!(expired.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(tag(expired), "expired");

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
