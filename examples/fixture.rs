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
    fixture::Fixture
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
