mod format;
mod meta;
mod ops;

use std::collections::BTreeSet;

use rmcp::ErrorData;
use rmcp::model::{CallToolRequestParams, CallToolResponse, Tool};

use super::aggregate::{self, Item, Target, Targets};
use super::failure::Relay;
use super::profile::Filter;
use super::state::Snapshot;
use super::surface::Surface;
use crate::config::{DESCRIBE_TOOL, Disclosure, LIST_SERVERS_TOOL, ProgressiveConfig};
use crate::naming::split_name;
use crate::upstream::Connections;
use crate::vault::Vault;
use meta::meta_tools;

const MAX_DESCRIBE_TOOLS: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetaTool {
    Search,
    Execute,
    ListServers,
    Describe,
}

pub(super) fn is_active(disclosure: Disclosure, connections: &Connections) -> bool {
    disclosure == Disclosure::Progressive
        || connections
            .values()
            .any(|c| c.config().effective_disclosure(disclosure) == Disclosure::Progressive)
}

pub(super) fn check_direct_call(
    snapshot: &Snapshot,
    connection: &crate::upstream::Connection,
    meta: &rmcp::model::RequestMetaObject,
    qualified_name: &str,
) -> Result<(), ErrorData> {
    let config = &snapshot.progressive;
    if config.allow_direct_calls
        || meta.contains_key(crate::naming::UPSTREAM_SCOPE)
        || connection
            .config()
            .effective_disclosure(snapshot.disclosure)
            == Disclosure::Flat
        || config
            .pinned_tools
            .iter()
            .any(|pinned| pinned == qualified_name)
    {
        return Ok(());
    }

    Err(ErrorData::invalid_params(
        format!(
            "direct calls are disabled in progressive mode; use {}",
            config.execute_tool
        ),
        None,
    ))
}

pub(super) fn prepare_execute(
    request: CallToolRequestParams,
) -> Result<(String, CallToolRequestParams), ErrorData> {
    let call = ops::parse_call(request.arguments.as_ref())?;
    let mut forwarded = CallToolRequestParams::new(call.tool).with_arguments(call.arguments);
    forwarded.input_responses = request.input_responses;
    forwarded.request_state = request.request_state;
    Ok((call.server, forwarded))
}

pub(super) fn resolve_meta_tool(config: &ProgressiveConfig, name: &str) -> Option<MetaTool> {
    if name == config.search_tool {
        return Some(MetaTool::Search);
    }
    if name == config.execute_tool {
        return Some(MetaTool::Execute);
    }
    if config.expose_list_servers && name == LIST_SERVERS_TOOL {
        return Some(MetaTool::ListServers);
    }
    if config.expose_describe_tool && name == DESCRIBE_TOOL {
        return Some(MetaTool::Describe);
    }

    None
}

pub(super) fn instructions(config: &ProgressiveConfig) -> String {
    let mut extras = Vec::new();
    if config.expose_list_servers {
        extras.push(LIST_SERVERS_TOOL);
    }
    if config.expose_describe_tool {
        extras.push(DESCRIBE_TOOL);
    }
    let extra_note = if extras.is_empty() {
        String::new()
    } else {
        format!(" Helper tools enabled: {}.", extras.join(", "))
    };
    let direct_note = if config.allow_direct_calls {
        " Direct upstream__name calls also work."
    } else {
        " Direct upstream__name calls are disabled except for flat or pinned tools."
    };

    format!(
        "Progressive disclosure mode is active. Use {} to discover servers, search tools with compact parameter signatures, or inspect full schemas via tool/tools/include_schema. Use {} to invoke a tool.{}{} Scoped list requests with _meta \"dev.mcp-relay/upstream\" also work. Upstream input requests reach clients only as input_required results; tasks and subscriptions are not exposed by this relay.",
        config.search_tool, config.execute_tool, extra_note, direct_note
    )
}

#[derive(Debug)]
pub(super) struct Discovery {
    kind: DiscoveryKind,
    filter: Filter,
}

#[derive(Debug)]
enum DiscoveryKind {
    ListServers(CallToolResponse),
    Search {
        args: ops::SearchArgs,
        targets: Targets,
        connections: Connections,
    },
    Describe {
        server: String,
        tools: Vec<String>,
        target: Targets,
    },
}

pub(super) fn list_targets(snapshot: &Snapshot, connections: &Connections) -> Vec<Target> {
    let pinned_servers: BTreeSet<&str> = snapshot
        .progressive
        .pinned_tools
        .iter()
        .filter_map(|entry| split_name(entry).ok().map(|(server, _)| server))
        .collect();

    connections
        .iter()
        .filter(|(name, connection)| {
            connection
                .config()
                .effective_disclosure(snapshot.disclosure)
                == Disclosure::Flat
                || pinned_servers.contains(name.as_str())
        })
        .map(|(name, connection)| Target::tracked(name, connection))
        .collect()
}

pub(super) async fn list_tools(
    snapshot: &Snapshot,
    entries: Vec<Target>,
    filter: &Filter,
    vault: &Vault,
    surface: Surface,
) -> Result<Vec<Tool>, ErrorData> {
    let mut tools = meta_tools(&snapshot.progressive);
    if entries.is_empty() {
        return Ok(tools);
    }

    let pinned: BTreeSet<&str> = snapshot
        .progressive
        .pinned_tools
        .iter()
        .map(String::as_str)
        .collect();
    let collected = aggregate::collect::<Tool>(
        Targets::All(entries),
        filter,
        vault,
        snapshot.timeout,
        surface,
    )
    .await?;
    for (server, batch) in collected.batches {
        let is_flat = snapshot.connections.get(&server).is_some_and(|c| {
            c.config().effective_disclosure(snapshot.disclosure) == Disclosure::Flat
        });
        for mut tool in batch {
            if !tool.qualify(&server) {
                continue;
            }
            if is_flat || pinned.contains(tool.name.as_ref()) {
                tools.push(tool);
            }
        }
    }

    Ok(tools)
}

pub(super) fn prepare_discovery(
    meta: MetaTool,
    request: &CallToolRequestParams,
    connections: Connections,
    filter: Filter,
) -> Result<Discovery, ErrorData> {
    let args = request.arguments.as_ref();
    let kind = match meta {
        MetaTool::ListServers => DiscoveryKind::ListServers(ops::list_servers(args, &connections)?),
        MetaTool::Search => {
            let (args, targets) = ops::parse_search(args, &connections)?;
            DiscoveryKind::Search {
                args,
                targets,
                connections,
            }
        }
        MetaTool::Describe => {
            let describe = ops::parse_describe(args)?;
            let (name, connection) = connections
                .get_key_value(&describe.server)
                .ok_or_else(|| Relay::UnknownUpstream.error("unknown upstream"))?;
            DiscoveryKind::Describe {
                server: name.clone(),
                tools: describe.tools,
                target: Targets::One(Target::tracked(name, connection)),
            }
        }
        MetaTool::Execute => {
            return Err(ErrorData::internal_error(
                "execute meta-tool must be routed through forward_interactive",
                None,
            ));
        }
    };
    Ok(Discovery { kind, filter })
}

pub(super) async fn dispatch_discovery(
    discovery: Discovery,
    snapshot: &Snapshot,
    vault: &Vault,
    surface: Surface,
) -> Result<CallToolResponse, ErrorData> {
    let Discovery { kind, filter } = discovery;
    match kind {
        DiscoveryKind::ListServers(response) => Ok(response),
        DiscoveryKind::Search {
            args,
            targets,
            connections,
        } => {
            let collected =
                aggregate::collect(targets, &filter, vault, snapshot.timeout, surface).await?;
            ops::format_search(collected, &args, &snapshot.progressive, &connections)
        }
        DiscoveryKind::Describe {
            server,
            tools,
            target,
        } => {
            let mut collected =
                aggregate::collect(target, &filter, vault, snapshot.timeout, surface).await?;
            let available = collected.batches.remove(&server).unwrap_or_default();
            ops::format_describe(&server, available, &tools)
        }
    }
}
