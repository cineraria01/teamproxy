//! `teamproxy` multicall binary entrypoint (`teamclaude`, `teamcodex`, `teamagy`, `teamgrok`, `teambuild`, `teamproxy`).

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    teamproxy_core::tls::ensure_crypto_provider();
    let argv: Vec<String> = std::env::args().collect();
    // An unset/empty RUST_LOG: `server` logs its operational `info!` lines, one-shot commands
    // only warnings (see `default_log_filter`).
    let default = teamproxy_cli::commands::default_log_filter(&argv);
    let filter = match std::env::var("RUST_LOG") {
        Ok(v) if !v.trim().is_empty() => {
            EnvFilter::try_new(v.trim()).unwrap_or_else(|_| EnvFilter::new(default))
        }
        _ => EnvFilter::new(default),
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();

    let code = teamproxy_cli::commands::dispatch(&argv).await;
    std::process::exit(code);
}
