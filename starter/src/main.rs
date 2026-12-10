//! `cargo run -p starter`, then open http://localhost:3000.

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), starter::BoxError> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,sqlx=warn,sea_orm=warn")),
        )
        .init();
    let config = starter::Config::from_env()?;
    let running = starter::start(config).await?;
    let port = running.addr.port();
    let host = if running.addr.ip().is_loopback() {
        "localhost".to_owned()
    } else {
        running.addr.ip().to_string()
    };
    println!(
        "\n  mild-notify starter: http://{host}:{port}\n  outbox folder: {}\n  Ctrl-C to stop\n",
        running.outbox_dir.display()
    );
    tokio::signal::ctrl_c().await?;
    println!("stopping");
    running.shutdown().await;
    Ok(())
}
