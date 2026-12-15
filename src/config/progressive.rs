use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::Upstream;

pub(crate) const DEFAULT_SEARCH_TOOL: &str = "search_tools";

pub(crate) const DEFAULT_EXECUTE_TOOL: &str = "execute_tool";

pub(crate) const LIST_SERVERS_TOOL: &str = "list_servers";

pub(crate) const DESCRIBE_TOOL: &str = "describe_tool";

pub(crate) const DEFAULT_SEARCH_LIMIT: usize = 25;

pub(crate) const MAX_SEARCH_LIMIT: usize = 100;

const MAX_META_TOOL_NAME_LEN: usize = 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Disclosure {
    #[default]
    Flat,
    Progressive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum UpstreamDisclosure {
    #[default]
    Inherit,
    Flat,
    Progressive,
}

impl UpstreamDisclosure {
    pub(crate) fn is_inherit(&self) -> bool {
        *self == Self::Inherit
    }

    pub(crate) fn resolve(self, global: Disclosure) -> Disclosure {
        match self {
            Self::Inherit => global,
            Self::Flat => Disclosure::Flat,
            Self::Progressive => Disclosure::Progressive,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProgressiveConfig {
    #[serde(default = "default_search_tool")]
    pub(crate) search_tool: String,
    #[serde(default = "default_execute_tool")]
    pub(crate) execute_tool: String,
    #[serde(default)]
    pub(crate) expose_list_servers: bool,
    #[serde(default)]
    pub(crate) expose_describe_tool: bool,
    #[serde(default = "default_true")]
    pub(crate) allow_direct_calls: bool,
    #[serde(default = "default_limit")]
    pub(crate) default_limit: usize,
    #[serde(default)]
    pub(crate) pinned_tools: Vec<String>,
}

impl Default for ProgressiveConfig {
    fn default() -> Self {
        Self {
            search_tool: default_search_tool(),
            execute_tool: default_execute_tool(),
            expose_list_servers: false,
            expose_describe_tool: false,
            allow_direct_calls: true,
            default_limit: DEFAULT_SEARCH_LIMIT,
            pinned_tools: Vec::new(),
        }
    }
}

impl ProgressiveConfig {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn validate(&self, upstreams: &BTreeMap<String, Upstream>) -> Result<()> {
        valid_meta_tool_name(&self.search_tool, "progressive.search_tool")?;
        valid_meta_tool_name(&self.execute_tool, "progressive.execute_tool")?;

        let mut names = BTreeSet::new();
        if !names.insert(self.search_tool.as_str()) {
            bail!("duplicate progressive tool name");
        }
        if !names.insert(self.execute_tool.as_str()) {
            bail!("progressive.search_tool and progressive.execute_tool must differ");
        }
        if self.expose_list_servers && !names.insert(LIST_SERVERS_TOOL) {
            bail!("progressive tool names conflict with {LIST_SERVERS_TOOL}");
        }
        if self.expose_describe_tool && !names.insert(DESCRIBE_TOOL) {
            bail!("progressive tool names conflict with {DESCRIBE_TOOL}");
        }

        if !(1..=MAX_SEARCH_LIMIT).contains(&self.default_limit) {
            bail!("progressive.default_limit must be 1-{MAX_SEARCH_LIMIT}");
        }

        for entry in &self.pinned_tools {
            let (upstream, _) = crate::naming::split_name(entry).map_err(|_| {
                anyhow::anyhow!("progressive.pinned_tools entries must use upstream__tool format")
            })?;
            if !upstreams.contains_key(upstream) {
                bail!("progressive.pinned_tools references unknown server {upstream}");
            }
        }

        Ok(())
    }
}

pub(crate) fn default_true() -> bool {
    true
}

pub(crate) fn is_true(value: &bool) -> bool {
    *value
}

fn default_search_tool() -> String {
    DEFAULT_SEARCH_TOOL.to_owned()
}

fn default_execute_tool() -> String {
    DEFAULT_EXECUTE_TOOL.to_owned()
}

fn default_limit() -> usize {
    DEFAULT_SEARCH_LIMIT
}

fn valid_meta_tool_name(name: &str, field: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_META_TOOL_NAME_LEN
        || name.contains("__")
        || !name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
    {
        bail!(
            "{field} must contain 1-{MAX_META_TOOL_NAME_LEN} lowercase letters, digits, hyphens, or single underscores"
        );
    }

    Ok(())
}
