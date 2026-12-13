mod client;
mod exit;
mod ops;
mod render;
mod schema;
mod suggest;

use std::future::Future;
use std::io::Read;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, Subcommand};
use tokio::time::Instant;

use crate::config::{Config, Upstream};
use crate::vault::Vault;

pub(crate) use exit::{Exit, Failure, Format, usage};

const DEADLINE_MARGIN_SECONDS: u64 = 5;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

const AFTER_HELP: &str = "Quick start:
  mcp-relay run
  mcp-relay run github tools
  mcp-relay run github call search_issues --query bug

Ops (MCP method):
  tools [<tool>]                                  tools/list
  call <tool> [<body>] [--<prop> <value>]...      tools/call
  prompts                                         prompts/list
  prompt <name> [<body>] [--<arg> <value>]...     prompts/get
  resources                                       resources/list
  templates                                       resources/templates/list
  read <uri>                                      resources/read
  complete <prompt|template> <argument> [<prefix>]  completion/complete

Body: '{\"key\":\"value\"} or - to read stdin; flags override body keys.
Secrets go only in the stdin body. --json and --timeout go before the op target.

Exit codes:
  0  success
  1  internal or local failure
  2  usage error
  3  the tool returned isError
  4  rejected by the relay or upstream; not retryable as is
  5  transient failure; the call may have taken effect
  6  relay unreachable or unauthorised
  7  unsupported by the relay
130  interrupted";

#[derive(Debug, Args)]
#[command(after_help = AFTER_HELP, disable_help_subcommand = true)]
pub(crate) struct RunArgs {
    #[arg(long, global = true, help = "Print one compact JSON line")]
    json: bool,
    #[arg(
        long,
        global = true,
        value_name = "SECS",
        help = "Client deadline; defaults to the relay timeout plus 5 seconds"
    )]
    timeout: Option<u64>,
    #[arg(help = "Configured server; omit to list servers")]
    server: Option<String>,
    #[command(subcommand)]
    op: Option<Op>,
}

#[derive(Debug, Subcommand)]
enum Op {
    #[command(
        visible_alias = "tools/list",
        about = "List tools, or print one tool as JSON"
    )]
    Tools { tool: Option<String> },
    #[command(
        visible_alias = "tools/call",
        disable_help_flag = true,
        about = "Call a tool; <tool> --help shows its flags"
    )]
    Call {
        tool: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    #[command(visible_alias = "prompts/list", about = "List prompts")]
    Prompts,
    #[command(
        visible_alias = "prompts/get",
        disable_help_flag = true,
        about = "Get a prompt; <name> --help shows its arguments"
    )]
    Prompt {
        name: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        rest: Vec<String>,
    },
    #[command(visible_alias = "resources/list", about = "List resources")]
    Resources,
    #[command(
        visible_alias = "resources/templates/list",
        about = "List resource templates"
    )]
    Templates,
    #[command(
        visible_alias = "resources/read",
        about = "Read a resource by native or mcp-relay URI"
    )]
    Read { uri: String },
    #[command(
        visible_alias = "completion/complete",
        about = "Complete a prompt or resource template argument"
    )]
    Complete {
        reference: String,
        argument: String,
        prefix: Option<String>,
    },
}

pub(crate) async fn run(home: &Path, key_file: Option<&Path>, args: RunArgs) -> Result<ExitCode> {
    let config = Config::load(home).await?;
    let format = if args.json {
        Format::Json
    } else {
        Format::Text
    };
    let outcome = match args.server {
        None if args.op.is_some() => Err(usage("name a server before the op")),
        None => {
            servers(&config, format);
            Ok(Exit::Success)
        }
        Some(server) => {
            invoke(
                home,
                key_file,
                &config,
                &server,
                args.op,
                format,
                args.timeout,
            )
            .await?
        }
    };
    let exit = outcome.unwrap_or_else(|failure| {
        eprintln!("{}", render::failure(&failure, format));
        failure.exit
    });
    Ok(ExitCode::from(exit.code()))
}

fn servers(config: &Config, format: Format) {
    let servers: Vec<(&str, &str)> = config
        .upstreams
        .iter()
        .map(|(name, upstream)| {
            let kind = match upstream {
                Upstream::Http { .. } => "http",
                Upstream::Stdio { .. } => "stdio",
            };
            (name.as_str(), kind)
        })
        .collect();
    if format == Format::Json {
        let servers: Vec<_> = servers
            .iter()
            .map(|(name, kind)| serde_json::json!({"name": name, "kind": kind}))
            .collect();
        println!("{}", serde_json::Value::Array(servers));
        return;
    }
    for (name, kind) in servers {
        println!("{name}\t{kind}");
    }
}

async fn invoke(
    home: &Path,
    key_file: Option<&Path>,
    config: &Config,
    server: &str,
    op: Option<Op>,
    format: Format,
    timeout: Option<u64>,
) -> Result<Result<Exit, Failure>> {
    if !config.upstreams.contains_key(server) {
        let names = config.upstreams.keys().map(String::as_str);
        return Ok(Err(ops::unknown("server", server, names)));
    }

    let vault = Vault::open(home, key_file).await?;
    let Some(token) = vault.read("relay-access", "local-access").await? else {
        let message = "relay access token missing; run mcp-relay init";
        return Ok(Err(Failure::new(Exit::Unreachable, None, message)));
    };
    let token = std::str::from_utf8(&token)?;

    let seconds = timeout.unwrap_or(
        config
            .timeout_seconds
            .saturating_add(DEADLINE_MARGIN_SECONDS),
    );
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);

    let endpoint = crate::cli::endpoint(config);
    let client = match race(
        interrupt.as_mut(),
        deadline,
        client::connect(endpoint, token),
    )
    .await
    {
        Ok(client) => client,
        Err(failure) => return Ok(Err(failure)),
    };

    let session = ops::Session {
        client: &client,
        server,
        format,
    };
    let outcome = race(interrupt.as_mut(), deadline, ops::dispatch(&session, op)).await;
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, client.cancel()).await;

    Ok(outcome)
}

async fn race<T>(
    interrupt: Pin<&mut impl Future<Output = std::io::Result<()>>>,
    deadline: Instant,
    work: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    tokio::select! {
        result = work => result,
        () = tokio::time::sleep_until(deadline) => Err(Failure::new(
            Exit::Transient,
            None,
            "client deadline expired; the call may have taken effect",
        )),
        _ = interrupt => Err(Failure::new(Exit::Interrupted, None, "interrupted")),
    }
}

pub(crate) async fn stdin() -> Result<String, Failure> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = std::io::stdin()
            .lock()
            .take(schema::MAX_BODY + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes);
        let _ = sender.send(read);
    });
    let bytes = receiver
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| usage("stdin body unreadable"))?;
    if schema::oversized(bytes.len()) {
        return Err(usage(schema::OVERSIZED));
    }
    String::from_utf8(bytes).map_err(|_| usage("body is not UTF-8"))
}
