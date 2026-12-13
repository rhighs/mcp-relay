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
