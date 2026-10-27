//! A local stdio MCP server used by the acceptance suite.

#[path = "../tests/support/fixture.rs"]
mod fixture;

use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fixture::Fixture
        .serve(rmcp::transport::stdio())
        .await?
        .waiting()
        .await?;
    Ok(())
}
