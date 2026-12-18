use tracing_subscriber::EnvFilter;

// tract allocates on every DPDFNet hop. musl's malloc halves denoise throughput in the
// static VPS binary; mimalloc restores it there and is ~8% faster than glibc malloc too.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_env("RUSTPTT_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    let cfg = rustptt_server::Config::from_env()?;
    let running = rustptt_server::start(cfg).await?;

    shutdown_signal().await;
    tracing::info!("shutting down");
    running.shutdown.cancel();
    // The server task flushes latest.json (waiting up to 3 s) before it ends.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), running.join).await;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
