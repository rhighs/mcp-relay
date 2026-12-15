use rmcp::ErrorData;
use rmcp::model::{
    ClientCapabilities, ClientRequest, ContentBlock, MetaObject, PaginatedRequestParams,
    ProtocolVersion, Reference, RequestMetaObject, ResourceContents, ServerResult,
};
use rmcp::service::{RequestContext, RoleServer};

use crate::naming::{SCHEME, UPSTREAM_SCOPE, parse_resource, prefixed, resource_uri, template_uri};

const LIFECYCLE_PREFIX: &str = "io.modelcontextprotocol/";

const RELAY_PREFIX: &str = "dev.mcp-relay/";

const PROGRESS_TOKEN: &str = "progressToken";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Mode {
    Aggregated,
    Server(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Surface {
    Modern,
    Legacy,
}

impl Surface {
    pub(super) fn of(context: &RequestContext<RoleServer>) -> Self {
        if context
            .protocol_version()
            .is_some_and(|version| version.as_str() >= ProtocolVersion::V_2026_07_28.as_str())
        {
            Self::Modern
        } else {
            Self::Legacy
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Scoped,
    Direct,
}

pub(super) fn request_meta(
    meta: &RequestMetaObject,
    mode: &Mode,
    surface: Surface,
    target: Target,
) -> RequestMetaObject {
    let strip_relay = matches!(mode, Mode::Server(_));
    let kept = meta
        .iter()
        .filter(|(key, _)| {
            !key.starts_with(LIFECYCLE_PREFIX)
                && key.as_str() != PROGRESS_TOKEN
                && !(strip_relay && key.starts_with(RELAY_PREFIX))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    let mut forwarded = RequestMetaObject(MetaObject(kept));
    let capabilities = match surface {
        Surface::Modern => mirrored(meta).unwrap_or_default(),
        Surface::Legacy => ClientCapabilities::default(),
    };
    forwarded.set_client_capabilities(capabilities);

    if let (Mode::Server(server), Target::Scoped) = (mode, target) {
        forwarded.insert(UPSTREAM_SCOPE.to_owned(), server.as_str().into());
    }

    forwarded
}

fn mirrored(meta: &RequestMetaObject) -> Option<ClientCapabilities> {
    let declared = meta.client_capabilities()?;
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation = declared.elicitation;
    capabilities.sampling = declared.sampling;
    capabilities.roots = declared.roots;

    let any = capabilities.elicitation.is_some()
        || capabilities.sampling.is_some()
        || capabilities.roots.is_some();
    any.then_some(capabilities)
}

impl Mode {
    fn server(&self) -> Option<&str> {
        match self {
            Self::Aggregated => None,
            Self::Server(name) => Some(name.as_str()),
        }
    }

    pub(super) fn wrap_request(
        &self,
        mut request: ClientRequest,
    ) -> Result<ClientRequest, ErrorData> {
        match &mut request {
            ClientRequest::ListToolsRequest(req) => clear_paginated(&mut req.params),
            ClientRequest::ListPromptsRequest(req) => clear_paginated(&mut req.params),
            ClientRequest::ListResourcesRequest(req) => clear_paginated(&mut req.params),
            ClientRequest::ListResourceTemplatesRequest(req) => clear_paginated(&mut req.params),
            ClientRequest::CallToolRequest(req) => {
                req.params.meta = None;
                if let Some(server) = self.server() {
                    req.params.name = prefixed(server, &req.params.name).into();
                }
            }
            ClientRequest::GetPromptRequest(req) => {
                req.params.meta = None;
                if let Some(server) = self.server() {
                    req.params.name = prefixed(server, &req.params.name);
                }
            }
            ClientRequest::ReadResourceRequest(req) => {
                req.params.meta = None;
                if let Some(server) = self.server() {
                    req.params.uri = wrap_uri(server, &req.params.uri, resource_uri)?;
                }
            }
            ClientRequest::CompleteRequest(req) => {
                req.params.meta = None;
                if let Some(server) = self.server() {
                    match &mut req.params.r#ref {
                        Reference::Prompt(p) => p.name = prefixed(server, &p.name),
                        Reference::Resource(t) => t.uri = wrap_uri(server, &t.uri, template_uri)?,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        Ok(request)
    }

    pub(super) fn unwrap_result(&self, mut result: ServerResult) -> ServerResult {
        let Some(server) = self.server() else {
            return result;
        };

        match &mut result {
            ServerResult::ListToolsResult(r) => r.tools.retain_mut(|t| {
                strip_prefix(server, &t.name).is_some_and(|local| {
                    t.name = local.into();
                    true
                })
            }),
            ServerResult::ListPromptsResult(r) => r.prompts.retain_mut(|p| {
                strip_prefix(server, &p.name).is_some_and(|local| {
                    p.name = local;
                    true
                })
            }),
            ServerResult::ListResourcesResult(r) => {
                r.resources
                    .retain_mut(|res| replace_uri(server, &mut res.uri));
            }
            ServerResult::ListResourceTemplatesResult(r) => {
                r.resource_templates
                    .retain_mut(|t| replace_uri(server, &mut t.uri_template));
            }
            ServerResult::CallToolResult(r) => {
                r.content.iter_mut().for_each(|b| unwrap_block(b, server));
            }
            ServerResult::GetPromptResult(r) => {
                r.messages
                    .iter_mut()
                    .for_each(|m| unwrap_block(&mut m.content, server));
            }
            ServerResult::ReadResourceResult(r) => {
                r.contents
                    .iter_mut()
                    .for_each(|c| unwrap_contents(c, server));
            }
            _ => {}
        }
        result
    }

    pub(super) fn unwrap_error(&self, mut error: ErrorData) -> ErrorData {
        if let Some(server) = self.server()
            && let Some(serde_json::Value::Object(map)) = error.data.as_mut()
            && let Some(serde_json::Value::String(uri)) = map.get_mut("uri")
        {
            replace_uri(server, uri);
        }
        error
    }
}

fn clear_paginated(params: &mut Option<PaginatedRequestParams>) {
    if let Some(params) = params {
        params.meta = None;
    }
}

fn strip_prefix(server: &str, name: &str) -> Option<String> {
    name.strip_prefix(&format!("{server}__"))
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
}

fn wrap_uri(server: &str, uri: &str, wrap: fn(&str, &str) -> String) -> Result<String, ErrorData> {
    let is_relay = uri
        .get(..SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SCHEME));
    if !is_relay {
        return Ok(wrap(server, uri));
    }

    let (upstream, original) = parse_resource(uri)?;
    if upstream != server {
        return Err(ErrorData::invalid_params(
            format!("resource URI belongs to server {upstream}, not {server}"),
            None,
        ));
    }

    Ok(wrap(server, &original))
}

fn replace_uri(server: &str, uri: &mut String) -> bool {
    match parse_resource(uri) {
        Ok((upstream, original)) if upstream == server => {
            *uri = original;
            true
        }
        _ => false,
    }
}

fn unwrap_block(block: &mut ContentBlock, server: &str) {
    match block {
        ContentBlock::ResourceLink(link) => {
            replace_uri(server, &mut link.uri);
        }
        ContentBlock::Resource(embedded) => unwrap_contents(&mut embedded.resource, server),
        _ => {}
    }
}

fn unwrap_contents(contents: &mut ResourceContents, server: &str) {
    if let ResourceContents::TextResourceContents { uri, .. }
    | ResourceContents::BlobResourceContents { uri, .. } = contents
    {
        replace_uri(server, uri);
    }
}

#[cfg(test)]
mod tests {
    use rmcp::model::{
        ArgumentInfo, CallToolRequest, CallToolRequestParams, CallToolResult, CompleteRequest,
        CompleteRequestParams, ErrorCode, GetPromptRequest, GetPromptRequestParams,
        GetPromptResult, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
        ListToolsResult, ReadResourceRequest, ReadResourceRequestParams, ReadResourceResult,
    };
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::*;

    fn decode<T: DeserializeOwned>(value: Value) -> T {
        serde_json::from_value(value).unwrap()
    }

    fn unwrap_json(mode: &Mode, result: ServerResult) -> Value {
        serde_json::to_value(mode.unwrap_result(result)).unwrap()
    }

    fn wrap_json(mode: &Mode, request: ClientRequest) -> Value {
        serde_json::to_value(mode.wrap_request(request).unwrap()).unwrap()
    }

    fn read_req(uri: &str) -> ClientRequest {
        ReadResourceRequest::new(ReadResourceRequestParams::new(uri)).into()
    }

    fn comp_req(r: Reference) -> ClientRequest {
        CompleteRequest::new(CompleteRequestParams::new(r, ArgumentInfo::new("id", "a"))).into()
    }

    fn field_list(value: &Value, key: &str, field: &str) -> Vec<String> {
        let rows = value[key].as_array().unwrap();
        rows.iter()
            .map(|r| r[field].as_str().unwrap().into())
            .collect()
    }

    #[test]
    fn request_meta_shapes_aggregated_and_scoped_modes() {
        let incoming: RequestMetaObject = decode(json!({
            "progressToken": 7,
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {
                "elicitation": {}, "extensions": {"io.modelcontextprotocol/tasks": {}}
            },
            "io.modelcontextprotocol/logLevel": "debug",
            "dev.mcp-relay/upstream": "other",
            "dev.mcp-relay/extra": true,
            "traceparent": "00-trace"
        }));

        let all = Mode::Aggregated;
        let agg = request_meta(&incoming, &all, Surface::Modern, Target::Scoped);
        assert_eq!(agg.get("traceparent"), Some(&json!("00-trace")));
        assert_eq!(agg.get(UPSTREAM_SCOPE), Some(&json!("other")));
        assert!(agg.get("progressToken").is_none());
        assert!(agg.get("io.modelcontextprotocol/logLevel").is_none());
        let caps = agg.client_capabilities().unwrap();
        assert!(caps.elicitation.is_some() && caps.extensions.is_none());

        let legacy = request_meta(&incoming, &all, Surface::Legacy, Target::Direct);
        let empty = Some(ClientCapabilities::default());
        assert_eq!(legacy.client_capabilities(), empty);

        let git = Mode::Server("git".into());
        let scoped = request_meta(&incoming, &git, Surface::Modern, Target::Scoped);
        assert_eq!(scoped.get(UPSTREAM_SCOPE), Some(&json!("git")));
        assert!(scoped.get("dev.mcp-relay/extra").is_none());

        let blank = RequestMetaObject::new();
        let injected = request_meta(&blank, &git, Surface::Legacy, Target::Scoped);
        assert_eq!(injected.get(UPSTREAM_SCOPE), Some(&json!("git")));
        assert_eq!(injected.client_capabilities(), empty);

        let direct = request_meta(&incoming, &git, Surface::Modern, Target::Direct);
        assert!(direct.get(UPSTREAM_SCOPE).is_none());
        assert!(direct.get("dev.mcp-relay/extra").is_none());
    }

    #[test]
    fn prefixes_round_trip_for_tools_prompts_and_completions() {
        let git = Mode::Server("git".into());
        let tools: ListToolsResult = decode(json!({"tools": [
            {"name": "git__echo", "inputSchema": {"type": "object"}},
            {"name": "git__get__issue", "inputSchema": {"type": "object"}},
            {"name": "other__echo", "inputSchema": {"type": "object"}},
            {"name": "git__", "inputSchema": {"type": "object"}}
        ]}));
        let listed = unwrap_json(&git, tools.clone().into());
        assert_eq!(field_list(&listed, "tools", "name"), ["echo", "get__issue"]);
        let agg = unwrap_json(&Mode::Aggregated, tools.into());
        assert_eq!(field_list(&agg, "tools", "name").len(), 4);

        let prompts: ListPromptsResult =
            decode(json!({"prompts": [{"name": "git__greet"}, {"name": "other__greet"}]}));
        let lp = unwrap_json(&git, prompts.into());
        assert_eq!(field_list(&lp, "prompts", "name"), ["greet"]);

        let mut call = CallToolRequestParams::new("get__issue");
        call.meta = Some(RequestMetaObject::new());
        let wrapped = wrap_json(&git, CallToolRequest::new(call).into());
        assert_eq!(wrapped["params"]["name"], "git__get__issue");
        assert!(wrapped["params"].get("_meta").is_none());

        let agg_req = CallToolRequest::new(CallToolRequestParams::new("git__echo")).into();
        let agg_wrapped = wrap_json(&Mode::Aggregated, agg_req);
        assert_eq!(agg_wrapped["params"]["name"], "git__echo");
        let p_req = GetPromptRequest::new(GetPromptRequestParams::new("greet")).into();
        assert_eq!(wrap_json(&git, p_req)["params"]["name"], "git__greet");
        let c_req = comp_req(Reference::for_prompt("greet"));
        assert_eq!(
            wrap_json(&git, c_req)["params"]["ref"]["name"],
            "git__greet"
        );
    }

    #[test]
    fn resource_and_template_uris_wrap_unwrap_and_block_cross_server_uris() {
        let git = Mode::Server("git".into());
        let doc = "fixture://doc?x=1";
        let (wrapped, other) = (resource_uri("git", doc), resource_uri("other", doc));
        let tmpl = "fixture://items/{id}";

        let res: ListResourcesResult = decode(
            json!({"resources": [{"uri": wrapped, "name": "d"}, {"uri": other, "name": "o"}]}),
        );
        let res = unwrap_json(&git, res.into());
        assert_eq!(field_list(&res, "resources", "uri"), [doc]);

        let list_t: ListResourceTemplatesResult = decode(json!({"resourceTemplates": [
            {"uriTemplate": template_uri("git", tmpl), "name": "i"},
            {"uriTemplate": template_uri("other", tmpl), "name": "o"}
        ]}));
        let t_out = unwrap_json(&git, list_t.into());
        assert_eq!(
            field_list(&t_out, "resourceTemplates", "uriTemplate"),
            [tmpl]
        );

        let tool_res = CallToolResult::success(decode(json!([
            {"type": "resource_link", "uri": wrapped, "name": "l"},
            {"type": "resource", "resource": {"uri": wrapped, "text": "b"}},
            {"type": "resource", "resource": {"uri": wrapped, "blob": "AA=="}},
            {"type": "text", "text": wrapped}
        ])));
        let tc = &unwrap_json(&git, tool_res.into())["content"];
        assert_eq!(tc[0]["uri"], doc);
        assert_eq!(tc[1]["resource"]["uri"], doc);
        assert_eq!(tc[2]["resource"]["uri"], doc);
        assert_eq!(tc[3]["text"], wrapped);

        let prompt_res: GetPromptResult = decode(json!({"messages": [
            {"role": "user", "content": {"type": "resource_link", "uri": wrapped, "name": "d"}}
        ]}));
        let pm = unwrap_json(&git, prompt_res.into());
        assert_eq!(pm["messages"][0]["content"]["uri"], doc);

        let read_res: ReadResourceResult = decode(
            json!({"contents": [{"uri": wrapped, "text": "b"}, {"uri": wrapped, "blob": "AA=="}]}),
        );
        let rc = unwrap_json(&git, read_res.into());
        assert_eq!(field_list(&rc, "contents", "uri"), [doc, doc]);

        let err = ErrorData::invalid_params("m", Some(json!({"uri": wrapped})));
        assert_eq!(git.unwrap_error(err.clone()).data.unwrap()["uri"], doc);
        let agg_err = Mode::Aggregated.unwrap_error(err);
        assert_eq!(agg_err.data.unwrap()["uri"], wrapped);

        for uri in [doc, wrapped.as_str()] {
            assert_eq!(wrap_json(&git, read_req(uri))["params"]["uri"], wrapped);
        }
        let rcomp = wrap_json(&git, comp_req(Reference::for_resource(tmpl)));
        assert_eq!(rcomp["params"]["ref"]["uri"], template_uri("git", tmpl));

        let blocked = [
            other,
            template_uri("other", "fixture://items/1"),
            "MCP-RELAY://other/?uri=fixture%3A%2F%2Fa".into(),
            "mcp-relay://invalid/path".into(),
        ];
        for cross in blocked {
            assert_eq!(
                git.wrap_request(read_req(&cross)).unwrap_err().code,
                ErrorCode::INVALID_PARAMS
            );
            let comp = comp_req(Reference::for_resource(&cross));
            assert_eq!(
                git.wrap_request(comp).unwrap_err().code,
                ErrorCode::INVALID_PARAMS
            );
        }
    }
}
