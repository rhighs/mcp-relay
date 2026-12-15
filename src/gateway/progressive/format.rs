use rmcp::ErrorData;
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock, JsonObject, ResultType, Tool};
use serde_json::{Value, json};

const MAX_SUMMARY: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Detail {
    Compact,
    Full,
}

pub(super) fn json_response(value: &Value) -> Result<CallToolResponse, ErrorData> {
    let text = serde_json::to_string(value)
        .map_err(|_| ErrorData::internal_error("failed to encode relay response", None))?;
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.result_type = Some(ResultType::COMPLETE);
    Ok(CallToolResponse::Complete(result))
}

pub(super) fn match_rank(server: &str, tool: &Tool, terms: &[String]) -> Option<usize> {
    if terms.is_empty() {
        return Some(0);
    }

    let server_lc = server.to_ascii_lowercase();
    let name_lc = tool.name.to_ascii_lowercase();
    let title_lc = tool
        .title
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let desc_lc = tool
        .description
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let mut worst_rank = 0_usize;
    for term in terms {
        let rank = if name_lc == *term {
            0
        } else if name_lc.starts_with(term.as_str()) {
            1
        } else if name_lc.contains(term.as_str()) {
            2
        } else if server_lc.contains(term.as_str())
            || title_lc.contains(term.as_str())
            || desc_lc.contains(term.as_str())
        {
            3
        } else {
            return None;
        };
        worst_rank = worst_rank.max(rank);
    }

    Some(worst_rank)
}

pub(super) fn render_tool(server: &str, tool: &Tool, detail: Detail) -> Value {
    let mut entry = json!({
        "server": server,
        "name": tool.name,
        "signature": signature(&tool.input_schema),
        "summary": summary(tool.description.as_deref()),
    });

    if let Some(object) = entry.as_object_mut() {
        if let Some(annotations) = &tool.annotations {
            let hints: Vec<&str> = [
                (annotations.read_only_hint, "read-only"),
                (annotations.destructive_hint, "destructive"),
                (annotations.idempotent_hint, "idempotent"),
            ]
            .into_iter()
            .filter(|(flag, _)| *flag == Some(true))
            .map(|(_, label)| label)
            .collect();
            if !hints.is_empty() {
                object.insert("hints".to_owned(), json!(hints));
            }
        }
        if detail == Detail::Full {
            if let Some(title) = &tool.title {
                object.insert("title".to_owned(), json!(title));
            }
            if let Some(description) = &tool.description {
                object.insert("description".to_owned(), json!(description));
            }
            object.insert(
                "inputSchema".to_owned(),
                Value::Object((*tool.input_schema).clone()),
            );
            if let Some(output) = &tool.output_schema {
                object.insert("outputSchema".to_owned(), Value::Object((**output).clone()));
            }
        }
    }

    entry
}

pub(super) fn close_names<'a>(needle: &str, available: &[&'a Tool]) -> Vec<&'a str> {
    let needle = needle.to_ascii_lowercase();
    let mut matches: Vec<&'a str> = available
        .iter()
        .filter(|tool| {
            let candidate = tool.name.to_ascii_lowercase();
            candidate.contains(&needle) || needle.contains(&candidate)
        })
        .map(|tool| tool.name.as_ref())
        .collect();
    matches.sort_unstable();
    matches.truncate(3);
    matches
}

fn signature(schema: &JsonObject) -> String {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let optional: Vec<String> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            properties
                .keys()
                .filter(|name| !required.contains(&name.as_str()))
                .map(|name| format!("[{name}]"))
                .collect()
        })
        .unwrap_or_default();

    let mut parts: Vec<String> = required.into_iter().map(str::to_owned).collect();
    parts.extend(optional);
    parts.join(" ")
}

fn summary(description: Option<&str>) -> String {
    let description = description.unwrap_or_default().trim();
    let end = description
        .char_indices()
        .find(|(index, ch)| {
            *ch == '\n'
                || (*ch == '.'
                    && description[index + 1..]
                        .chars()
                        .next()
                        .is_none_or(char::is_whitespace))
        })
        .map_or(description.len(), |(index, ch)| {
            index + usize::from(ch == '.')
        });

    description[..end]
        .chars()
        .take(MAX_SUMMARY)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str, description: &str) -> Tool {
        serde_json::from_value(json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": {"id": {"type": "string"}, "limit": {"type": "integer"}}
            }
        }))
        .unwrap()
    }

    #[test]
    fn ranking_and_compact_vs_full_rendering_work() {
        let exact = sample("ticket", "Exact match. Extra details.");
        let prefix = sample("ticket_get", "Fetch ticket.");
        let desc = sample("list", "Search ticket backlog.");
        let terms = vec!["ticket".to_owned()];

        assert_eq!(match_rank("endurance", &exact, &terms), Some(0));
        assert_eq!(match_rank("endurance", &prefix, &terms), Some(1));
        assert_eq!(match_rank("endurance", &desc, &terms), Some(3));
        assert_eq!(match_rank("other", &desc, &["missing".to_owned()]), None);

        let compact = render_tool("endurance", &exact, Detail::Compact);
        assert_eq!(compact["signature"], "id [limit]");
        assert_eq!(compact["summary"], "Exact match.");
        assert!(compact.get("inputSchema").is_none());

        let full = render_tool("endurance", &exact, Detail::Full);
        assert_eq!(full["inputSchema"]["required"], json!(["id"]));
    }
}
