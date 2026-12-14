#[path = "../tests/support/fixture.rs"]
mod fixture;

use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(log) = std::env::var_os("MCP_RELAY_TEST_LOG") {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?;
        std::io::Write::write_all(&mut file, format!("{}\n", args[1..].join(" ")).as_bytes())?;
        return Ok(());
    }
    if let Some(version) = args
        .windows(2)
        .find(|pair| pair[0] == "--max-protocol")
        .map(|pair| pair[1].as_str())
    {
        let parsed = match version {
            "2024-11-05" => rmcp::model::ProtocolVersion::V_2024_11_05,
            "2025-03-26" => rmcp::model::ProtocolVersion::V_2025_03_26,
            "2025-06-18" => rmcp::model::ProtocolVersion::V_2025_06_18,
            "2025-11-25" => rmcp::model::ProtocolVersion::V_2025_11_25,
            "2026-07-28" => rmcp::model::ProtocolVersion::V_2026_07_28,
            other => anyhow::bail!("unknown protocol version {other}"),
        };
        let _ = fixture::MAX_PROTOCOL.set(parsed);
    }
    if let Some(delay) = args
        .windows(2)
        .find(|pair| pair[0] == "--start-delay-ms")
        .map(|pair| pair[1].parse::<u64>())
    {
        tokio::time::sleep(std::time::Duration::from_millis(delay?)).await;
    }
    if args
        .iter()
        .any(|arg| arg == "--strict-initialize" || arg == "--strict-initialize-error")
    {
        let reply_error = args.iter().any(|arg| arg == "--strict-initialize-error");
        let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
        let mut first = String::new();
        if tokio::io::AsyncBufReadExt::read_line(&mut stdin, &mut first).await? == 0 {
            return Ok(());
        }
        let parsed: serde_json::Value = serde_json::from_str(&first)?;
        if parsed.get("method").and_then(serde_json::Value::as_str) != Some("initialize") {
            if reply_error {
                let id = parsed.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let message = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32600, "message": "initialize must be the first request"}
                });
                let mut out = std::io::stdout().lock();
                std::io::Write::write_all(&mut out, format!("{message}\n").as_bytes())?;
                std::io::Write::flush(&mut out)?;
            }
            std::process::exit(1);
        }
        let _ = fixture::MAX_PROTOCOL.set(rmcp::model::ProtocolVersion::V_2025_11_25);
        let rest = tokio::io::AsyncReadExt::chain(std::io::Cursor::new(first.into_bytes()), stdin);
        fixture::Fixture
            .serve((rest, tokio::io::stdout()))
            .await?
            .waiting()
            .await?;
        return Ok(());
    }
    fixture::Fixture
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
