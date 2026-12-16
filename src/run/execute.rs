use std::future::Future;
use std::io::Read;
use std::path::Path;
use std::pin::Pin;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use tokio::time::Instant;

use super::args::{Op, RunArgs, is_help, parse_op};
use super::client;
use super::exit::{Exit, Failure, Format, clap_message, usage};
use super::ops::{self, Session};
use super::render;
use super::schema;
use crate::config::Config;
use crate::gateway::{Filter, Selection};
use crate::vault::Vault;

const DEADLINE_MARGIN_SECONDS: u64 = 5;

const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) async fn run(home: &Path, key_file: Option<&Path>, args: RunArgs) -> Result<ExitCode> {
    let format = if args.json {
        Format::Json
    } else {
        Format::Text
    };

    let outcome = execute(home, key_file, args, format).await;
    Ok(report(outcome, format))
}

pub(super) fn report(outcome: Result<Exit, Failure>, format: Format) -> ExitCode {
    let exit = outcome.unwrap_or_else(|failure| {
        eprintln!("{}", render::failure(&failure, format));
        failure.exit
    });

    ExitCode::from(exit.code())
}

fn internal(err: anyhow::Error) -> Failure {
    Failure::new(Exit::Internal, None, format!("{err:#}"))
}

async fn execute(
    home: &Path,
    key_file: Option<&Path>,
    args: RunArgs,
    format: Format,
) -> Result<Exit, Failure> {
    let config = Config::load(home).await.map_err(internal)?;
    let (selection, filter) = crate::relay::select(&config, args.profile.as_deref())
        .map_err(|err| usage(format!("{err:#}")))?;

    let Some(server) = args.server else {
        servers(&config, &filter, format);
        return Ok(Exit::Success);
    };

    let visible = config
        .upstreams
        .get(&server)
        .filter(|_| filter.allows_server(&server));
    let Some(upstream) = visible else {
        if Op::has_subcommand(&server) {
            return Err(usage(format!(
                "unknown server {server}; name a server before the op"
            )));
        }

        let names = config
            .upstreams
            .keys()
            .filter(|name| filter.allows_server(name))
            .map(String::as_str);
        return Err(ops::unknown("server", &server, names));
    };
    if !upstream.is_enabled() {
        return Err(usage(format!(
            "server {server} is disabled; enable it with mcp-relay config set upstreams.{server}.enabled true"
        )));
    }

    let op = match parse_op(&server, args.rest) {
        Ok(op) => op,
        Err(err) if is_help(&err) => {
            print!("{}", err.render());
            return Ok(Exit::Success);
        }
        Err(err) => return Err(usage(clap_message(&err))),
    };

    let timeout = args.timeout.map(Duration::from_secs);
    let vault = Vault::open(home, config.credentials, key_file)
        .await
        .map_err(internal)?;
    invoke(&vault, &config, &selection, &server, op, format, timeout).await
}

fn servers(config: &Config, filter: &Filter, format: Format) {
    let servers: Vec<(&str, &str)> = config
        .upstreams
        .iter()
        .filter(|(name, upstream)| upstream.is_enabled() && filter.allows_server(name))
        .map(|(name, upstream)| (name.as_str(), upstream.kind()))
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
    vault: &Vault,
    config: &Config,
    selection: &Selection,
    server: &str,
    op: Option<Op>,
    format: Format,
    timeout: Option<Duration>,
) -> Result<Exit, Failure> {
    let Some(token) = crate::relay::read_access_token(vault)
        .await
        .map_err(internal)?
    else {
        let message = "relay access token missing; run mcp-relay init";
        return Err(Failure::new(Exit::Unreachable, None, message));
    };
    let token = std::str::from_utf8(&token)
        .map_err(|_| Failure::new(Exit::Internal, None, "relay access token is not UTF-8"))?;

    let span = timeout.unwrap_or_else(|| {
        Duration::from_secs(
            config
                .timeout_seconds
                .saturating_add(DEADLINE_MARGIN_SECONDS),
        )
    });
    let deadline = Instant::now() + span;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);

    let endpoint = crate::relay::endpoint(config, selection);
    let client = race(
        interrupt.as_mut(),
        deadline,
        client::connect(endpoint, token),
    )
    .await?;

    let session = Session {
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

pub(super) async fn stdin() -> Result<String, Failure> {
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
