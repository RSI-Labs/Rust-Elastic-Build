use std::path::PathBuf;

use clap::Parser;
use elastic_server::Config;

#[derive(Debug, Parser)]
#[command(
    name = "elastic-server",
    about = "Global build coordinator and reference-aware artifact cache"
)]
struct Arguments {
    /// Path to a TOML configuration file.
    #[arg(short, long, env = "ELASTIC_CONFIG")]
    config: Option<PathBuf>,
    #[arg(long)]
    bind: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    db_path: Option<PathBuf>,
    #[arg(long)]
    store_path: Option<PathBuf>,
    #[arg(long)]
    log_path: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let arguments = Arguments::parse();
    let mut config = match &arguments.config {
        Some(path) => Config::load(path)?,
        None => Config::default(),
    };
    if let Some(bind) = arguments.bind {
        config.bind = bind;
    }
    if let Some(port) = arguments.port {
        config.port = port;
    }
    if let Some(data_dir) = arguments.data_dir {
        config.data_dir = data_dir;
    }
    if let Some(db_path) = arguments.db_path {
        config.db_path = Some(db_path);
    }
    if let Some(store_path) = arguments.store_path {
        config.store_path = Some(store_path);
    }
    if let Some(log_path) = arguments.log_path {
        config.log_path = Some(log_path);
    }

    let server = elastic_server::start(config).await?;
    println!("elastic-server listening on {}", server.url());
    println!("dashboard: {}/", server.url());
    tokio::signal::ctrl_c().await?;
    println!("shutting down");
    server.shutdown().await;
    Ok(())
}
