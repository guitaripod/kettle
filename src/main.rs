mod backend;
mod bench;
mod cli;
mod depot;
mod launch;
mod library;
mod local;
mod net;
mod paths;
mod settings;
mod ui;
mod vdf;

use anyhow::Result;

/// When the process started, for the `KETTLE_TRACE` start-up timings.
pub static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn main() -> Result<()> {
    STARTED.get_or_init(std::time::Instant::now);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("warn,winit=error,kettle=info,rustls=off")
            }),
        )
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        ui::run()
    } else {
        cli::run(&args)
    }
}
