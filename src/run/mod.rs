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
use clap::error::ErrorKind;
use clap::{Args, ColorChoice, Command, FromArgMatches, Subcommand};
use tokio::time::Instant;

use crate::config::{Config, Upstream};
use crate::vault::Vault;

pub(crate) use exit::{Exit, Failure, Format, clap_message, usage};

const DEADLINE_MARGIN_SECONDS: u64 = 5;

const MAX_TIMEOUT_SECONDS: u64 = 86_400;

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

Body: '{\"key\":\"value\"}' or - to read stdin; flags override body keys.
Secrets go only in the stdin body. --json and --timeout go before SERVER;
everything after SERVER reaches the op. A server named like an op still works.

Exit codes:
  0  success
  1  internal or local failure
  2  usage error
  3  the tool returned isError
  4  rejected by the relay or upstream; not retryable as is
  5  transient failure; the call may have taken effect
  6  relay unreachable or unauthorized
  7  unsupported by the relay
130  interrupted";

#[derive(Debug, Args)]
#[command(after_help = AFTER_HELP)]
pub(crate) struct RunArgs {
    #[arg(long, help = "Print one compact JSON line")]
    json: bool,
    #[arg(
        long,
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..=MAX_TIMEOUT_SECONDS),
        help = "Client deadline, 1-86400; defaults to the relay timeout plus 5 seconds"
    )]
    timeout: Option<u64>,
    #[arg(help = "Configured server; omit to list servers")]
    server: Option<String>,
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "OP",
        help = "Op and its arguments; see Ops"
    )]
    rest: Vec<String>,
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
    let format = if args.json {
        Format::Json
    } else {
        Format::Text
    };
    let outcome = execute(home, key_file, args, format).await;
    Ok(report(outcome, format))
}

fn report(outcome: Result<Exit, Failure>, format: Format) -> ExitCode {
    let exit = outcome.unwrap_or_else(|failure| {
        eprintln!("{}", render::failure(&failure, format));
        failure.exit
    });
    ExitCode::from(exit.code())
}

fn internal(err: anyhow::Error) -> Failure {
    Failure::new(Exit::Internal, None, format!("{err:#}"))
}

fn json_requested(args: &[String]) -> Option<bool> {
    let mut tokens = args.iter().skip(1);
    while let Some(token) = tokens.next() {
        if token == "--home" || token == "--vault-key-file" {
            tokens.next();
            continue;
        }
        if token.starts_with("--home=") || token.starts_with("--vault-key-file=") {
            continue;
        }
        if token != "run" {
            return None;
        }
        let mut json = false;
        while let Some(token) = tokens.next() {
            match token.as_str() {
                "--json" => json = true,
                "--timeout" => {
                    tokens.next();
                }
                flag if flag.starts_with('-') => {}
                _ => break,
            }
        }
        return Some(json);
    }
    None
}

pub(crate) fn argv_failure(err: clap::Error) -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let json = match json_requested(&args) {
        Some(json) if err.use_stderr() => json,
        _ => err.exit(),
    };
    let format = if json { Format::Json } else { Format::Text };
    report(Err(usage(clap_message(&err))), format)
}

fn parse_op(server: &str, rest: Vec<String>) -> Result<Option<Op>, clap::Error> {
    if rest.is_empty() {
        return Ok(None);
    }
    let bin = format!("mcp-relay run {server}");
    let command = Command::new(bin.clone())
        .bin_name(bin.clone())
        .subcommand_required(true)
        .disable_help_subcommand(true)
        .color(ColorChoice::Never);
    let matches =
        Op::augment_subcommands(command).try_get_matches_from(std::iter::once(bin).chain(rest))?;
    Op::from_arg_matches(&matches).map(Some)
}

async fn execute(
    home: &Path,
    key_file: Option<&Path>,
    args: RunArgs,
    format: Format,
) -> Result<Exit, Failure> {
    let config = Config::load(home).await.map_err(internal)?;
    let Some(server) = args.server else {
        servers(&config, format);
        return Ok(Exit::Success);
    };
    if !config.upstreams.contains_key(&server) {
        if Op::has_subcommand(&server) {
            return Err(usage(format!(
                "unknown server {server}; name a server before the op"
            )));
        }
        let names = config.upstreams.keys().map(String::as_str);
        return Err(ops::unknown("server", &server, names));
    }
    let op = match parse_op(&server, args.rest) {
        Ok(op) => op,
        Err(err) if err.kind() == ErrorKind::DisplayHelp => {
            print!("{}", err.render());
            return Ok(Exit::Success);
        }
        Err(err) => return Err(usage(clap_message(&err))),
    };
    invoke(home, key_file, &config, &server, op, format, args.timeout).await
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
) -> Result<Exit, Failure> {
    let vault = Vault::open(home, key_file).await.map_err(internal)?;
    let Some(token) = vault
        .read("relay-access", "local-access")
        .await
        .map_err(internal)?
    else {
        let message = "relay access token missing; run mcp-relay init";
        return Err(Failure::new(Exit::Unreachable, None, message));
    };
    let token = std::str::from_utf8(&token)
        .map_err(|_| Failure::new(Exit::Internal, None, "relay access token is not UTF-8"))?;

    let seconds = timeout.unwrap_or(
        config
            .timeout_seconds
            .saturating_add(DEADLINE_MARGIN_SECONDS),
    );
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);

    let endpoint = crate::cli::endpoint(config);
    let client = race(
        interrupt.as_mut(),
        deadline,
        client::connect(endpoint, token),
    )
    .await?;

    let session = ops::Session {
        client: &client,
        server,
        format,
    };
    let outcome = race(interrupt.as_mut(), deadline, ops::dispatch(&session, op)).await;
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, client.cancel()).await;

    outcome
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Line {
        #[command(flatten)]
        args: RunArgs,
    }

    fn line(tokens: &[&str]) -> Result<RunArgs, clap::Error> {
        Line::try_parse_from(std::iter::once("run").chain(tokens.iter().copied())).map(|l| l.args)
    }

    fn strings(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|token| (*token).to_owned()).collect()
    }

    #[test]
    fn flags_after_the_server_reach_the_op() {
        let args = line(&["fx", "call", "fetch", "--timeout", "30", "--json"]).unwrap();
        assert!(!args.json);
        assert_eq!(args.timeout, None);
        assert_eq!(args.rest, ["call", "fetch", "--timeout", "30", "--json"]);
        let Some(Op::Call { tool, rest }) = parse_op("fx", args.rest).unwrap() else {
            panic!("call");
        };
        assert_eq!(
            (tool.as_str(), rest),
            ("fetch", strings(&["--timeout", "30", "--json"]))
        );
        let args = line(&["--json", "--timeout", "9", "fx", "tools"]).unwrap();
        assert!(args.json);
        assert_eq!(args.timeout, Some(9));
    }

    #[test]
    fn servers_named_like_ops_are_servers() {
        let args = line(&["call", "tools"]).unwrap();
        assert_eq!(args.server.as_deref(), Some("call"));
        assert!(matches!(
            parse_op("call", args.rest).unwrap(),
            Some(Op::Tools { tool: None })
        ));
        assert!(parse_op("call", Vec::new()).unwrap().is_none());
    }

    #[test]
    fn timeouts_are_bounded() {
        for value in ["0", "86401", "18446744073709551615", "-1"] {
            let err = line(&["--timeout", value, "fx"]).unwrap_err();
            assert!(!clap_message(&err).contains(value), "{value}");
        }
        assert_eq!(
            line(&["--timeout", "86400", "fx"]).unwrap().timeout,
            Some(86_400)
        );
    }

    #[test]
    fn json_is_detected_only_for_run_before_the_server() {
        let cases: [(&[&str], Option<bool>); 6] = [
            (&["bin", "run", "--json", "--timeout", "0"], Some(true)),
            (
                &["bin", "--home", "/h", "run", "--timeout", "0", "--json"],
                Some(true),
            ),
            (&["bin", "--home=/h", "run", "fx", "--json"], Some(false)),
            (&["bin", "run", "--timeout", "--json"], Some(false)),
            (&["bin", "add", "run", "--json"], None),
            (&["bin", "--vault-key-file", "run", "status"], None),
        ];
        for (args, expected) in cases {
            assert_eq!(json_requested(&strings(args)), expected, "{args:?}");
        }
    }
}
