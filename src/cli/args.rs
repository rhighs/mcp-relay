use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::credentials::AuthCommand;
use crate::run::RunArgs;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "A local MCP server aggregator for all your agents",
    after_help = "Quick start:\n  mcp-relay init\n  mcp-relay add vercel --url https://mcp.vercel.com --auth oauth\n  mcp-relay auth login vercel\n  mcp-relay service install\n  mcp-relay doctor"
)]
pub(super) struct Cli {
    #[arg(long, env = "MCP_RELAY_HOME", global = true)]
    pub(super) home: Option<PathBuf>,
    #[arg(long, env = "MCP_RELAY_VAULT_KEY_FILE", global = true)]
    pub(super) vault_key_file: Option<PathBuf>,
    #[command(subcommand)]
    pub(super) command: Command,
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    #[command(
        about = "Download and verify a release, replace this binary, and restart its service"
    )]
    Update {
        #[arg(long)]
        check: bool,
        #[arg(long)]
        version: Option<String>,
    },
    #[command(
        about = "Create configuration and credential storage without replacing existing state"
    )]
    Init {
        #[arg(long)]
        listen: Option<SocketAddr>,
        #[arg(long, env = "MCP_RELAY_VAULT")]
        vault: bool,
        #[arg(long, value_enum)]
        disclosure: Option<DisclosureMode>,
    },
    #[command(about = "Run the daemon in the foreground, container, or OS service")]
    Serve {
        #[arg(long, hide = true)]
        background: bool,
        #[arg(long, value_enum)]
        disclosure: Option<DisclosureMode>,
    },
    #[command(about = "Register a server; running relays reload configuration automatically")]
    Add {
        name: String,
        #[arg(long, conflicts_with = "command", required_unless_present = "command")]
        url: Option<String>,
        #[arg(long, conflicts_with = "url", required_unless_present = "url")]
        command: Option<String>,
        #[arg(long, value_enum, default_value = "none")]
        auth: AuthMode,
        #[arg(last = true)]
        args: Vec<String>,
    },
    #[command(about = "Remove a server and its locally stored credentials")]
    Remove { name: String },
    #[command(about = "List configured servers without displaying secrets")]
    List,
    #[command(about = "Check the daemon and upstreams with read-only protocol requests")]
    Doctor,
    #[command(about = "Check the running daemon")]
    Status,
    #[command(about = "Manage stored upstream credentials")]
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },
    #[command(
        about = "Generate a 32-byte vault key file for Linux or containers; store it separately from the vault"
    )]
    Keygen {
        #[arg(long)]
        out: PathBuf,
    },
    #[command(about = "Install or control the native background service")]
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    #[command(about = "Manage profiles that narrow the servers and tools an agent sees")]
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    #[command(about = "Inspect or toggle relay configuration settings")]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    #[command(about = "Print a client configuration snippet without embedded credentials")]
    ClientConfig {
        #[arg(long, value_enum, default_value = "codex")]
        client: ClientFormat,
        #[arg(
            long,
            value_name = "SEL",
            help = "Profile selection, such as sre or sre+analytics"
        )]
        profile: Option<String>,
    },
    #[command(hide = true)]
    CredentialHeader,
    #[command(
        about = "Invoke MCP tools, prompts and resources through the running relay; does not start a server"
    )]
    Run(RunArgs),
    #[command(
        about = "Bridge MCP over stdio to the running local relay without embedded credentials"
    )]
    Stdio {
        #[arg(long)]
        server: Option<String>,
        #[arg(
            long,
            value_name = "SEL",
            help = "Profile selection, such as sre or sre+analytics"
        )]
        profile: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum AuthMode {
    None,
    Bearer,
    Oauth,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum DisclosureMode {
    Flat,
    Progressive,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum ClientFormat {
    Codex,
    Claude,
    ClaudeDesktop,
    Agy,
    Opencode,
}

#[derive(Debug, Subcommand)]
pub(super) enum ConfigCommand {
    #[command(about = "Print current config.toml without secrets")]
    Show,
    #[command(about = "Update a configuration key and save config.toml")]
    Set { key: String, value: String },
}

#[derive(Debug, Subcommand)]
pub(super) enum ProfileCommand {
    #[command(about = "Create a profile from servers and server:glob tool entries")]
    Add {
        name: String,
        #[arg(required = true, value_name = "ENTRY")]
        entries: Vec<String>,
    },
    #[command(about = "Delete a profile")]
    Rm { name: String },
    #[command(about = "List profiles and their entries")]
    List,
}

#[derive(Debug, Subcommand)]
pub(super) enum ServiceCommand {
    Install {
        #[arg(long, env = "MCP_RELAY_VAULT")]
        vault: bool,
    },
    Restart,
    Uninstall,
}
