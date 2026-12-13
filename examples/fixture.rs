#[path = "../tests/support/fixture.rs"]
mod fixture;

use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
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
