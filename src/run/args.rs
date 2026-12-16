use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Args, ColorChoice, Command, FromArgMatches, Subcommand};

use super::execute::report;
use super::exit::{Format, clap_message, usage};

const MAX_TIMEOUT_SECONDS: u64 = 86_400;

pub(super) const AFTER_HELP: &str = "Quick start:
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
Secrets go only in the stdin body. --json, --timeout and --profile go before SERVER;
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
    pub(super) json: bool,
    #[arg(
        long,
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..=MAX_TIMEOUT_SECONDS),
        help = "Client deadline, 1-86400; defaults to the relay timeout plus 5 seconds"
    )]
    pub(super) timeout: Option<u64>,
    #[arg(
        long,
        value_name = "SEL",
        help = "Profile selection, such as sre or sre+analytics; hides servers outside it"
    )]
    pub(super) profile: Option<String>,
    #[arg(help = "Configured server; omit to list servers")]
    pub(super) server: Option<String>,
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "OP",
        help = "Op and its arguments; see Ops"
    )]
    pub(super) rest: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub(super) enum Op {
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

fn json_requested(args: &[String]) -> Option<Format> {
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

        let mut format = Format::Text;
        while let Some(token) = tokens.next() {
            match token.as_str() {
                "--" => break,
                "--json" => format = Format::Json,
                "--timeout" | "--profile" | "--home" | "--vault-key-file" => {
                    tokens.next();
                }
                flag if flag.starts_with('-') => {}
                _ => break,
            }
        }

        return Some(format);
    }

    None
}

pub(crate) fn argv_failure(err: clap::Error) -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let format = match json_requested(&args) {
        Some(format) if err.use_stderr() => format,
        _ => err.exit(),
    };

    report(Err(usage(clap_message(&err))), format)
}

pub(super) fn parse_op(server: &str, rest: Vec<String>) -> Result<Option<Op>, clap::Error> {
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

pub(super) fn is_help(err: &clap::Error) -> bool {
    err.kind() == ErrorKind::DisplayHelp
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

        let args = line(&[
            "--profile",
            "sre+analytics",
            "fx",
            "call",
            "x",
            "--profile",
            "y",
        ])
        .unwrap();
        assert_eq!(args.profile.as_deref(), Some("sre+analytics"));
        assert_eq!(args.rest, ["call", "x", "--profile", "y"]);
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
        let cases: [(&[&str], Option<Format>); 9] = [
            (
                &["bin", "run", "--profile", "sre", "--json", "--timeout", "0"],
                Some(Format::Json),
            ),
            (
                &["bin", "run", "--json", "--timeout", "0"],
                Some(Format::Json),
            ),
            (
                &["bin", "--home", "/h", "run", "--timeout", "0", "--json"],
                Some(Format::Json),
            ),
            (
                &["bin", "run", "--home", "/h", "--json", "--timeout", "0"],
                Some(Format::Json),
            ),
            (&["bin", "run", "--", "--json"], Some(Format::Text)),
            (
                &["bin", "--home=/h", "run", "fx", "--json"],
                Some(Format::Text),
            ),
            (&["bin", "run", "--timeout", "--json"], Some(Format::Text)),
            (&["bin", "add", "run", "--json"], None),
            (&["bin", "--vault-key-file", "run", "status"], None),
        ];

        for (args, expected) in cases {
            assert_eq!(json_requested(&strings(args)), expected, "{args:?}");
        }
    }
}
