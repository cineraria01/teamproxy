//! `teamproxy` multicall binary entrypoint (`teamclaude`, `teamcodex`, `teamagy`, `teamgrok`, `teambuild`, `teamproxy`).

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    teamproxy_core::tls::ensure_crypto_provider();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let argv: Vec<String> = std::env::args().collect();
    let code = teamproxy_cli::commands::dispatch(&argv).await;
    std::process::exit(code);
}
