mod alpaca;
mod config;
mod strategy;
use anyhow::Result;
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mode = match args.as_slice() {
        [m] if matches!(m.as_str(), "--check" | "--once" | "--daemon") => m.as_str(),
        _ => anyhow::bail!("usage: alpaca-bot --check|--once|--daemon"),
    };
    let cfg = config::Config::load()?;
    let delay = std::time::Duration::from_secs(cfg.interval);
    tracing::info!(mode, dry_run = cfg.dry);
    let api = alpaca::Alpaca::new(cfg)?;
    if mode != "--daemon" {
        return strategy::cycle(&api, mode == "--check").await;
    }
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        let cycle = strategy::cycle(&api, false);
        tokio::pin!(cycle);
        let result = tokio::select! {
            r = &mut stop => { r?; cycle.await?; break },
            result = &mut cycle => result,
        };
        if let Err(err) = result {
            tracing::error!(%err);
        }
        tokio::select! {r=&mut stop=>{r?;break},_=tokio::time::sleep(delay)=>{}}
    }
    Ok(())
}
