mod alpaca;
mod config;
mod lark;
mod strategy;

use anyhow::Result;
use std::time::{Duration, Instant};

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            r = tokio::signal::ctrl_c() => { r?; }
            _ = sigterm.recv() => {}
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await?;
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mode = match args.as_slice() {
        [m] if matches!(
            m.as_str(),
            "--check" | "--once" | "--daemon" | "--notify-lark"
        ) =>
        {
            m.as_str()
        }
        _ => anyhow::bail!("usage: alpaca-bot --check|--once|--daemon|--notify-lark"),
    };
    let cfg = config::Config::load()?;
    let delay = Duration::from_secs(cfg.interval);
    let report_interval = Duration::from_secs(cfg.lark_report_interval_secs);
    let lark = lark::LarkClient::new(cfg.lark_webhook_url.clone())?;
    let eq_desc: Vec<String> = cfg
        .equity_targets
        .iter()
        .map(|t| format!("{}:{:.0}", t.symbol, t.weight_pct))
        .collect();
    let cr_desc: Vec<String> = cfg
        .crypto_targets
        .iter()
        .map(|t| format!("{}:{:.0}", t.symbol, t.weight_pct))
        .collect();
    tracing::info!(
        mode,
        dry_run = cfg.dry,
        max_order_usd = cfg.max,
        max_daily_loss_usd = cfg.loss,
        poll_interval_secs = cfg.interval,
        rebalance_threshold_pct = cfg.rebalance_threshold_pct,
        buying_power_buffer_pct = cfg.buying_power_buffer_pct,
        equity_targets = %eq_desc.join(","),
        enable_crypto = cfg.enable_crypto,
        crypto_targets = %cr_desc.join(","),
        crypto_base_allocation_pct = cfg.crypto_base_allocation_pct,
        lark_enabled = lark.is_enabled(),
        lark_report_interval_secs = cfg.lark_report_interval_secs
    );
    let api = alpaca::Alpaca::new(cfg)?;
    if mode == "--notify-lark" {
        return strategy::notify_lark_snapshot(&api, &lark).await;
    }
    if mode != "--daemon" {
        return strategy::cycle(&api, mode == "--check").await.map(|_| ());
    }
    let stop = shutdown_signal();
    tokio::pin!(stop);
    let mut last_report_at: Option<Instant> = None;
    let mut in_error_state = false;
    loop {
        let cycle = strategy::cycle(&api, false);
        tokio::pin!(cycle);
        let result = tokio::select! {
            r = &mut stop => { r?; cycle.await?; break },
            result = &mut cycle => result,
        };
        match result {
            Ok(outcome) => {
                if lark.is_enabled() {
                    if !outcome.accepted_orders.is_empty() {
                        let note = outcome
                            .accepted_orders
                            .iter()
                            .map(|o| {
                                format!(
                                    "{} {} ${:.2}",
                                    o.side.as_str().to_ascii_uppercase(),
                                    o.symbol,
                                    o.amount_usd
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        if let Err(err) = strategy::send_daemon_lark_report(
                            &api,
                            &lark,
                            "Alpaca Paper 订单成交通知",
                            lark::CardLevel::OrderAccepted,
                            Some(&outcome),
                            Some(&note),
                        )
                        .await
                        {
                            tracing::warn!(%err, "failed to send Lark order notification");
                        }
                        in_error_state = false;
                        last_report_at = Some(Instant::now());
                    } else if in_error_state {
                        if let Err(err) = strategy::send_daemon_lark_report(
                            &api,
                            &lark,
                            "Alpaca Paper 恢复运行报告",
                            lark::CardLevel::Summary,
                            Some(&outcome),
                            Some("策略周期已恢复正常"),
                        )
                        .await
                        {
                            tracing::warn!(%err, "failed to send Lark recovery notification");
                        }
                        in_error_state = false;
                        last_report_at = Some(Instant::now());
                    } else if last_report_at.is_none_or(|t| t.elapsed() >= report_interval) {
                        if let Err(err) = strategy::send_daemon_lark_report(
                            &api,
                            &lark,
                            "Alpaca Paper 定时运行报告",
                            lark::CardLevel::Summary,
                            Some(&outcome),
                            None,
                        )
                        .await
                        {
                            tracing::warn!(%err, "failed to send Lark periodic report");
                        }
                        last_report_at = Some(Instant::now());
                    }
                }
            }
            Err(err) => {
                tracing::error!(%err);
                if lark.is_enabled()
                    && (!in_error_state
                        || last_report_at.is_none_or(|t| t.elapsed() >= report_interval))
                {
                    let msg: String = format!("{err:#}").chars().take(400).collect();
                    if let Err(lark_err) = strategy::send_daemon_lark_report(
                        &api,
                        &lark,
                        "Alpaca Paper 策略运行异常",
                        lark::CardLevel::Alert,
                        None,
                        Some(&msg),
                    )
                    .await
                    {
                        tracing::warn!(err = %lark_err, "failed to send Lark error alert");
                    }
                    in_error_state = true;
                    last_report_at = Some(Instant::now());
                }
            }
        }
        tokio::select! {
            r = &mut stop => { r?; break },
            _ = tokio::time::sleep(delay) => {},
        }
    }
    Ok(())
}
