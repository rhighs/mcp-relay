#[path = "../tests/support/fixture/mod.rs"]
mod fixture;

use std::ffi::OsStr;
use std::io::Cursor;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use rmcp::ServiceExt;
use rmcp::model::ProtocolVersion;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

enum StrictMode {
    Exit,
    ReplyError,
}

async fn record_invocation(log: &OsStr, args: &[String]) -> Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .await?;

    let line = format!("{}\n", args.get(1..).unwrap_or_default().join(" "));
    file.write_all(line.as_bytes()).await?;
    file.flush().await?;

    Ok(())
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Result<Option<&'a str>> {
    let tail = args.get(1..).unwrap_or_default();

    for (index, arg) in tail.iter().enumerate() {
        if arg == flag {
            let value = tail
                .get(index + 1)
                .ok_or_else(|| anyhow!("missing value for {flag}"))?;
            return Ok(Some(value.as_str()));
        }
    }

    Ok(None)
}

fn parse_protocol_version(version: &str) -> Result<ProtocolVersion> {
    match version {
        "2024-11-05" => Ok(ProtocolVersion::V_2024_11_05),
        "2025-03-26" => Ok(ProtocolVersion::V_2025_03_26),
        "2025-06-18" => Ok(ProtocolVersion::V_2025_06_18),
        "2025-11-25" => Ok(ProtocolVersion::V_2025_11_25),
        "2026-07-28" => Ok(ProtocolVersion::V_2026_07_28),
        other => bail!("unknown protocol version {other}"),
    }
}

async fn serve_strict_initialize(mode: StrictMode) -> Result<()> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut first = String::new();

    if stdin.read_line(&mut first).await? == 0 {
        return Ok(());
    }

    let parsed: serde_json::Value = serde_json::from_str(&first)?;

    if parsed.get("method").and_then(serde_json::Value::as_str) != Some("initialize") {
        if matches!(mode, StrictMode::ReplyError) {
            let id = parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
            let message = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32600,
                    "message": "initialize must be the first request"
                }
            });

            let mut out = tokio::io::stdout();
            out.write_all(format!("{message}\n").as_bytes()).await?;
            out.flush().await?;
        }

        bail!("initialize must be the first request");
    }

    fixture::tools::MAX_PROTOCOL
        .set(ProtocolVersion::V_2025_11_25)
        .map_err(|_| anyhow!("max protocol version is already configured"))?;

    let rest = Cursor::new(first.into_bytes()).chain(stdin);
    fixture::Fixture
        .serve((rest, tokio::io::stdout()))
        .await?
        .waiting()
        .await?;

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    if let Some(log) = std::env::var_os("MCP_RELAY_TEST_LOG") {
        return record_invocation(&log, &args).await;
    }

    if let Some(version) = flag_value(&args, "--max-protocol")? {
        let parsed = parse_protocol_version(version)?;
        fixture::tools::MAX_PROTOCOL
            .set(parsed)
            .map_err(|_| anyhow!("max protocol version is already configured"))?;
    }

    if let Some(delay) = flag_value(&args, "--start-delay-ms")? {
        let millis: u64 = delay
            .parse()
            .with_context(|| format!("invalid --start-delay-ms value {delay}"))?;
        tokio::time::sleep(Duration::from_millis(millis)).await;
    }

    if args.iter().any(|arg| arg == "--strict-initialize-error") {
        return serve_strict_initialize(StrictMode::ReplyError).await;
    }

    if args.iter().any(|arg| arg == "--strict-initialize") {
        return serve_strict_initialize(StrictMode::Exit).await;
    }

    fixture::Fixture
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;

    Ok(())
}
