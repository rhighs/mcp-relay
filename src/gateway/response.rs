use anyhow::Result;
use rmcp::ServiceError;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, GetPromptResponse, InputRequest,
    InputRequiredResult, ReadResourceResponse, RequestMetaObject, ResourceContents, ResultType,
    ServerResult,
};

use super::forward::{mirrored, unsupported};
use super::surface::Surface;
use crate::naming::resource_uri;
use crate::upstream::supports_elicitation;

pub(super) fn tool(
    result: ServerResult,
    meta: &RequestMetaObject,
    surface: Surface,
    upstream: &str,
) -> Result<CallToolResponse> {
    match result {
        ServerResult::CallToolResult(mut result) => {
            result.result_type.get_or_insert(ResultType::COMPLETE);
            result
                .content
                .iter_mut()
                .for_each(|block| rewrite_block(block, upstream));
            Ok(CallToolResponse::Complete(result))
        }
        ServerResult::EmptyResult(_) => Ok(CallToolResponse::Complete(CallToolResult::success(
            Vec::new(),
        ))),
        ServerResult::InputRequiredResult(result) => Ok(CallToolResponse::InputRequired(
            input_required(result, meta, surface)?,
        )),
        ServerResult::CreateTaskResult(_) => Err(unsupported()),
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

pub(super) fn prompt(
    result: ServerResult,
    meta: &RequestMetaObject,
    surface: Surface,
    upstream: &str,
) -> Result<GetPromptResponse> {
    match result {
        ServerResult::GetPromptResult(mut result) => {
            result.result_type.get_or_insert(ResultType::COMPLETE);
            for message in &mut result.messages {
                rewrite_block(&mut message.content, upstream);
            }
            Ok(GetPromptResponse::Complete(result))
        }
        ServerResult::InputRequiredResult(result) => Ok(GetPromptResponse::InputRequired(
            input_required(result, meta, surface)?,
        )),
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

pub(super) fn resource(
    result: ServerResult,
    meta: &RequestMetaObject,
    surface: Surface,
    upstream: &str,
) -> Result<ReadResourceResponse> {
    match result {
        ServerResult::ReadResourceResult(mut result) => {
            result.result_type.get_or_insert(ResultType::COMPLETE);
            for contents in &mut result.contents {
                rewrite_contents(contents, upstream);
            }
            Ok(ReadResourceResponse::Complete(result))
        }
        ServerResult::InputRequiredResult(result) => Ok(ReadResourceResponse::InputRequired(
            input_required(result, meta, surface)?,
        )),
        _ => Err(ServiceError::UnexpectedResponse.into()),
    }
}

fn input_required(
    result: InputRequiredResult,
    meta: &RequestMetaObject,
    surface: Surface,
) -> Result<InputRequiredResult> {
    if !surface.is_modern() {
        return Err(unsupported());
    }

    let Some(capabilities) = mirrored(meta) else {
        return Err(unsupported());
    };

    let answerable = result
        .input_requests
        .iter()
        .flatten()
        .all(|(_, request)| match request {
            InputRequest::CreateMessage(_) => capabilities.sampling.is_some(),
            InputRequest::Elicitation(elicit) => capabilities
                .elicitation
                .as_ref()
                .is_some_and(|capability| supports_elicitation(capability, &elicit.params)),
            InputRequest::ListRoots(_) => capabilities.roots.is_some(),
            _ => false,
        });
    if !answerable {
        return Err(unsupported());
    }

    Ok(result)
}

fn rewrite_block(block: &mut ContentBlock, upstream: &str) {
    match block {
        ContentBlock::ResourceLink(link) => link.uri = resource_uri(upstream, &link.uri),
        ContentBlock::Resource(embedded) => rewrite_contents(&mut embedded.resource, upstream),
        _ => {}
    }
}

fn rewrite_contents(contents: &mut ResourceContents, upstream: &str) {
    match contents {
        ResourceContents::TextResourceContents { uri, .. }
        | ResourceContents::BlobResourceContents { uri, .. } => *uri = resource_uri(upstream, uri),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn downstream_meta(capabilities: serde_json::Value) -> RequestMetaObject {
        serde_json::from_value(serde_json::json!({
            "io.modelcontextprotocol/clientCapabilities": capabilities,
        }))
        .unwrap()
    }

    fn input_required_result(method: &str) -> InputRequiredResult {
        serde_json::from_value(serde_json::json!({
            "resultType": "input_required",
            "inputRequests": {"one": {"method": method, "params": {
                "mode": "form", "message": "m", "requestedSchema": {"type": "object", "properties": {}},
                "messages": [], "maxTokens": 1
            }}},
            "requestState": "opaque"
        }))
        .unwrap()
    }

    fn relay_tag(error: &anyhow::Error) -> serde_json::Value {
        error
            .downcast_ref::<rmcp::ErrorData>()
            .unwrap()
            .data
            .clone()
            .unwrap()["relay"]
            .clone()
    }

    #[test]
    fn input_required_passes_only_when_the_downstream_declared_the_capability() {
        let elicit = downstream_meta(serde_json::json!({"elicitation": {}}));
        let result = ServerResult::InputRequiredResult(input_required_result("elicitation/create"));

        assert!(matches!(
            tool(result.clone(), &elicit, Surface::Modern, "git").unwrap(),
            CallToolResponse::InputRequired(_)
        ));
        assert_eq!(
            relay_tag(&tool(result.clone(), &elicit, Surface::Legacy, "git").unwrap_err()),
            "unsupported"
        );

        let sampling = downstream_meta(serde_json::json!({"sampling": {}}));
        assert_eq!(
            relay_tag(&tool(result.clone(), &sampling, Surface::Modern, "git").unwrap_err()),
            "unsupported"
        );

        let none = downstream_meta(serde_json::json!({}));
        assert_eq!(
            relay_tag(&prompt(result, &none, Surface::Modern, "git").unwrap_err()),
            "unsupported"
        );

        let sample =
            ServerResult::InputRequiredResult(input_required_result("sampling/createMessage"));
        assert!(resource(sample, &sampling, Surface::Modern, "git").is_ok());
    }

    #[test]
    fn task_results_are_unsupported() {
        let task: rmcp::model::CreateTaskResult = serde_json::from_value(serde_json::json!({
            "resultType": "task", "taskId": "t", "status": "working",
            "createdAt": "2026-01-01T00:00:00Z", "lastUpdatedAt": "2026-01-01T00:00:00Z", "ttl": null
        }))
        .unwrap();

        let error = tool(
            ServerResult::CreateTaskResult(task),
            &RequestMetaObject::new(),
            Surface::Modern,
            "git",
        )
        .unwrap_err();
        assert_eq!(relay_tag(&error), "unsupported");
    }

    #[test]
    fn resource_uris_in_tool_results_are_wrapped_for_the_relay() {
        let content: Vec<ContentBlock> = serde_json::from_value(serde_json::json!([
            {"type": "resource_link", "uri": "file:///a", "name": "a"},
            {"type": "resource", "resource": {"uri": "file:///b", "blob": "AA=="}},
            {"type": "text", "text": "file:///c"}
        ]))
        .unwrap();

        let result = ServerResult::CallToolResult(CallToolResult::success(content));
        let CallToolResponse::Complete(result) =
            tool(result, &RequestMetaObject::new(), Surface::Modern, "git").unwrap()
        else {
            panic!("expected a complete result");
        };

        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains(&resource_uri("git", "file:///a")));
        assert!(text.contains(&resource_uri("git", "file:///b")));
        assert!(text.contains("\"file:///c\""));
    }
}
