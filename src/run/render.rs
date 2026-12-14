use rmcp::model::{
    CallToolResult, ContentBlock, GetPromptResult, Prompt, ReadResourceResult, Resource,
    ResourceContents, ResourceTemplate, Role, Tool,
};

use super::exit::{Failure, Format};
use super::schema::{prompt_schema, signature};
use crate::naming::parse_resource;

const MAX_SUMMARY: usize = 100;

fn field(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn summary(description: Option<&str>) -> String {
    let description = description.unwrap_or_default().trim();
    let end = description
        .char_indices()
        .find(|(index, character)| {
            *character == '\n'
                || (*character == '.'
                    && description[index + 1..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace))
        })
        .map_or(description.len(), |(index, character)| {
            index + usize::from(character == '.')
        });

    description[..end]
        .chars()
        .take(MAX_SUMMARY)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

pub(super) fn tools(tools: &[Tool]) -> String {
    tools
        .iter()
        .map(|tool| {
            format!(
                "{}\t{}\t{}",
                field(&tool.name),
                field(&signature(&tool.input_schema)),
                summary(tool.description.as_deref())
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn prompts(prompts: &[Prompt]) -> String {
    prompts
        .iter()
        .map(|prompt| {
            let schema = prompt_schema(prompt.arguments.as_deref().unwrap_or_default());
            format!(
                "{}\t{}\t{}",
                field(&prompt.name),
                field(&signature(&schema)),
                summary(prompt.description.as_deref())
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn resources(resources: &[Resource]) -> String {
    resources
        .iter()
        .map(|resource| {
            format!(
                "{}\t{}\t{}",
                field(&resource.uri),
                field(&resource.name),
                field(resource.mime_type.as_deref().unwrap_or_default())
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn templates(templates: &[ResourceTemplate]) -> String {
    templates
        .iter()
        .map(|template| {
            format!(
                "{}\t{}\t{}",
                field(&template.uri_template),
                field(&template.name),
                field(template.mime_type.as_deref().unwrap_or_default())
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn native(uri: &str) -> String {
    parse_resource(uri).map_or_else(|_| uri.to_owned(), |(_, original)| original)
}

fn contents_placeholder(contents: &ResourceContents) -> String {
    match contents {
        ResourceContents::TextResourceContents { uri, mime_type, .. }
        | ResourceContents::BlobResourceContents { uri, mime_type, .. } => format!(
            "[resource {} {}]",
            native(uri),
            mime_type.as_deref().unwrap_or("unknown")
        ),
        _ => "[unsupported resource]".to_owned(),
    }
}

fn block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(image) => {
            format!("[image {} {} bytes]", image.mime_type, image.data.len())
        }
        ContentBlock::Audio(audio) => {
            format!("[audio {} {} bytes]", audio.mime_type, audio.data.len())
        }
        ContentBlock::Resource(embedded) => contents_placeholder(&embedded.resource),
        ContentBlock::ResourceLink(link) => format!(
            "[resource {} {}]",
            native(&link.uri),
            link.mime_type.as_deref().unwrap_or("unknown")
        ),
        _ => "[unsupported content]".to_owned(),
    }
}

pub(super) fn call(result: &CallToolResult) -> String {
    let mut lines: Vec<String> = result.content.iter().map(block).collect();
    let has_text = result
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(_)));

    if !has_text && let Some(structured) = &result.structured_content {
        lines.insert(0, structured.to_string());
    }

    lines.join("\n")
}

pub(super) fn prompt(result: &GetPromptResult) -> String {
    result
        .messages
        .iter()
        .map(|message| {
            let role = match message.role {
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            format!("{role}: {}", block(&message.content))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn read(result: &ReadResourceResult) -> String {
    result
        .contents
        .iter()
        .map(|contents| match contents {
            ResourceContents::TextResourceContents { text, .. } => text.clone(),
            ResourceContents::BlobResourceContents {
                mime_type, blob, ..
            } => format!(
                "[blob {} {} bytes; use --json]",
                mime_type.as_deref().unwrap_or("unknown"),
                blob.len()
            ),
            _ => "[unsupported resource]".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn failure(failure: &Failure, format: Format) -> String {
    let kind = failure.exit.kind();

    if format == Format::Json {
        return serde_json::json!({"error": {
            "exit": failure.exit.code(),
            "kind": kind,
            "code": failure.code,
            "message": failure.message,
        }})
        .to_string();
    }

    match failure.code {
        Some(code) => format!("error: {kind} ({code}): {}", failure.message),
        None => format!("error: {kind}: {}", failure.message),
    }
}

#[cfg(test)]
mod tests {
    use super::super::exit::{Exit, usage};
    use super::*;

    #[test]
    fn summaries_keep_the_first_sentence_on_one_capped_line() {
        assert_eq!(summary(Some("Echo text. Then more.")), "Echo text.");
        assert_eq!(
            summary(Some("Version 1.2 ships\nsecond")),
            "Version 1.2 ships"
        );
        assert_eq!(summary(Some(&"x".repeat(300))).len(), MAX_SUMMARY);
        assert_eq!(summary(Some("tab\there")), "tab here");
        assert_eq!(summary(None), "");
    }

    #[test]
    fn non_text_blocks_become_placeholders_with_native_uris() {
        let result: CallToolResult = serde_json::from_value(serde_json::json!({
            "content": [
                {"type": "image", "data": "AAAA", "mimeType": "image/png"},
                {"type": "resource_link", "uri": crate::naming::resource_uri("fx", "file:///a"), "name": "a"}
            ],
            "structuredContent": {"ok": true}
        }))
        .unwrap();

        assert_eq!(
            call(&result),
            "{\"ok\":true}\n[image image/png 4 bytes]\n[resource file:///a unknown]"
        );
    }

    #[test]
    fn blobs_are_described_not_decoded() {
        let result: ReadResourceResult = serde_json::from_value(serde_json::json!({
            "contents": [{"uri": "x://b", "mimeType": "image/png", "blob": "AAAA"}]
        }))
        .unwrap();

        assert_eq!(read(&result), "[blob image/png 4 bytes; use --json]");
    }

    #[test]
    fn failures_render_as_one_text_or_json_line() {
        let rejected = Failure::new(Exit::Rejected, Some(-32602), "bad");
        assert_eq!(
            failure(&rejected, Format::Text),
            "error: rejected (-32602): bad"
        );

        let json: serde_json::Value =
            serde_json::from_str(&failure(&rejected, Format::Json)).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"error": {"exit": 4, "kind": "rejected", "code": -32602, "message": "bad"}})
        );
        assert_eq!(failure(&usage("x"), Format::Text), "error: usage: x");
    }
}
