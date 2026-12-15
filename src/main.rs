mod catalogue;
mod cli;
mod config;
mod console;
mod credentials;
mod distribution;
mod gateway;
mod login;
mod naming;
mod relay;
mod reload;
mod run;
mod server;
mod service;
mod stdio;
mod storage;
mod update;
mod upstream;
mod vault;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match cli::run().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
