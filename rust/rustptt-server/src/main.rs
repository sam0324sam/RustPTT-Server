use rustptt_server::{net, sdnotify, spot, watchdog};
use tracing_subscriber::EnvFilter;

// tract allocates on every DPDFNet hop. musl's malloc halves denoise throughput in the
// static VPS binary; mimalloc restores it there and is ~8% faster than glibc malloc too.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "\
usage: rustptt-server                     run the server (settings come from the environment)
       rustptt-server request-log <name>  queue a log request for <name> and exit
       rustptt-server --version | -V      print the version and exit
       rustptt-server --help | -h         print this help and exit";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Informational flags and typos are answered before anything else: they must never start a
    // server or create state in the data directory.
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("request-log") => {}
        Some("--version" | "-V") => {
            println!("rustptt-server {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(other) => {
            eprintln!("unknown argument: {other}\n{USAGE}");
            std::process::exit(2);
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_env("RUSTPTT_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    let cfg = rustptt_server::Config::from_env()?;

    // `rustptt-server request-log <name>` queues a log request and exits; it never starts the server.
    if args.first().map(String::as_str) == Some("request-log") {
        return request_log(&cfg, &args[1..]);
    }
    let spot_target = cfg.spot_notice_url.as_deref().and_then(spot::Target::parse);
    let mut running = rustptt_server::start(cfg).await?;

    // Under systemd (Type=notify): ready now, and a watchdog fed only while the server is healthy.
    notify("READY=1");
    if let Some(every) = sdnotify::watchdog_interval() {
        tracing::info!(every_ms = every.as_millis() as u64, "systemd watchdog on");
        // Takes the server's own shutdown token: once that fires it pings unconditionally until
        // this process exits, so a clean stop is never mistaken for a hang.
        tokio::spawn(watchdog::run(running.server.clone(), every, running.shutdown.clone()));
    }

    // A spot reclaim notice drops every client shortly before the machine goes (see spot.rs).
    let reclaimed = async {
        match spot_target {
            Some(t) => tokio::spawn(spot::watch(t, running.shutdown.clone(), spot::Timing::default(), spot::now_ms))
                .await
                .ok()
                .flatten(),
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = shutdown_signal() => {}
        Some(at) = reclaimed => {
            notify("STATUS=spot reclaim due: clients dropped, waiting for the machine to go");
            if tokio::time::timeout(net::SHUTDOWN_WAIT, &mut running.join).await.is_err() {
                tracing::warn!("state flush did not finish within {} s", net::SHUTDOWN_WAIT.as_secs());
            }
            // Stay up (no listener, so radios keep retrying elsewhere) until the machine is taken.
            // Still here well past the reclaim time: it was not reclaimed, so let systemd restart us.
            let left = (at - spot::now_ms()).max(0) as u64;
            let wait = std::time::Duration::from_millis(left) + spot::RESTART_AFTER;
            tokio::select! {
                _ = shutdown_signal() => {}
                _ = tokio::time::sleep(wait) => {
                    tracing::error!("not reclaimed {} s after the notice time; exiting so the server starts again",
                        spot::RESTART_AFTER.as_secs());
                    std::process::exit(1);
                }
            }
            notify("STOPPING=1");
            return Ok(());
        }
    }
    tracing::info!("shutting down");
    notify("STOPPING=1");
    running.shutdown.cancel();
    // The server task flushes latest.json, then queued state writes, before it ends; SHUTDOWN_WAIT
    // covers both.
    if tokio::time::timeout(net::SHUTDOWN_WAIT, running.join).await.is_err() {
        tracing::warn!("shutdown did not finish within {} s; exiting anyway", net::SHUTDOWN_WAIT.as_secs());
    }
    Ok(())
}

/// Tells systemd `state`; failures are logged, never fatal.
fn notify(state: &str) {
    if let Err(e) = sdnotify::notify(state) {
        tracing::warn!("sd_notify {state} failed: {e}");
    }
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

fn request_log(cfg: &rustptt_server::Config, args: &[String]) -> anyhow::Result<()> {
    use rustptt_server::logs;
    let name = match args {
        [name] if !name.trim().is_empty() => name.trim(),
        _ => {
            eprintln!("usage: rustptt-server request-log <name>");
            std::process::exit(2);
        }
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    match logs::write_request(&cfg.data_dir, name, now) {
        Ok((id, _)) => {
            println!(
                "queued log request {id} for {name}; it is sent when they are online (24 h); logs go to {}/logs/{}/",
                cfg.data_dir.display(),
                logs::dir_name(name)
            );
            Ok(())
        }
        Err(e) => Err(e.context("request-log failed")),
    }
}
