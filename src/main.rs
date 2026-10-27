//! A local, authenticated MCP gateway for agents and SDKs.

mod catalogue;
mod cli;
mod config;
mod credentials;
mod distribution;
mod gateway;
mod login;
mod server;
mod service;
mod storage;
mod update;
mod upstream;
mod vault;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "mcp_relay=info".into()),
        )
        .init();
    match cli::run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
