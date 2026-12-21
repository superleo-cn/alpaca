use crate::{
    alpaca::{
        Account, Alpaca, Clock, Order, OrderSide, OrderSize, PaperOrder, Position, normalize_symbol,
    },
    config::TargetWeight,
    lark::{CardLevel, LarkClient, LarkReport},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct PositionSnapshot {
    pub qty: String,
    pub market_value: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RebalanceCandidate {
    pub symbol: String,
    pub side: OrderSide,
    pub amount_usd: f64,
    pub size: OrderSize,
    pub current_pct: f64,
    pub target_pct: f64,
    pub drift_pct: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoSignal {
    Buy,
    Sell,
    Hold,
}

impl CryptoSignal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
            Self::Hold => "HOLD",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CryptoOrderPlan {
    pub side: OrderSide,
    pub amount_usd: f64,
    pub size: OrderSize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SmaSignalReport {
    pub symbol: String,
    pub price: f64,
    pub sma_short: f64,
    pub sma_long: f64,
    pub full_target_pct: f64,
    pub effective_target_pct: f64,
    pub current_pct: f64,
    pub signal: CryptoSignal,
    pub action: Option<CryptoOrderPlan>,
}

#[derive(Debug, Clone)]
pub struct AcceptedOrder {
    pub symbol: String,
    pub side: OrderSide,
    pub amount_usd: f64,
}

#[derive(Debug, Clone)]
pub struct CycleOutcome {
    pub account: Account,
    pub clock: Clock,
    pub positions: Vec<Position>,
    pub crypto_reports: Vec<SmaSignalReport>,
    pub accepted_orders: Vec<AcceptedOrder>,
}

pub fn order_bucket(now_utc: DateTime<Utc>, interval_secs: u64) -> i64 {
    let step = interval_secs.max(60) as i64;
    now_utc.timestamp().div_euclid(step)
}

pub fn effective_spendable_buying_power(account: &Account, buffer_pct: f64) -> Result<f64> {
    let equity = account.equity.parse::<f64>()?;
    let cash = account.cash.parse::<f64>()?;
    ensure!(
        equity.is_finite() && equity > 0.0,
        "invalid equity {equity}"
    );
    ensure!(cash.is_finite(), "invalid cash {cash}");
    ensure!(
        buffer_pct.is_finite() && (0.0..=20.0).contains(&buffer_pct),
        "invalid buffer_pct {buffer_pct}"
    );

    let mut bp = cash.max(0.0);
    if let Some(raw) = &account.buying_power {
        let v = raw.parse::<f64>()?;
        ensure!(v.is_finite(), "invalid buying_power {v}");
        bp = bp.min(v.max(0.0));
    }
    if let Some(raw) = &account.non_marginable_buying_power {
        let v = raw.parse::<f64>()?;
        ensure!(v.is_finite(), "invalid non_marginable_buying_power {v}");
        bp = bp.min(v.max(0.0));
    }

    let buffer_usd = equity * (buffer_pct / 100.0);
    Ok((bp - buffer_usd).max(0.0))
}

#[cfg(test)]
pub fn risk(a: &Account, open: bool, amount: f64, max: f64, loss: f64) -> Result<bool> {
    risk_order(a, open, amount, max, loss, true)
}

pub fn risk_order(
    a: &Account,
    open: bool,
    amount: f64,
    max: f64,
    loss: f64,
    require_cash: bool,
) -> Result<bool> {
    let equity = a.equity.parse::<f64>()?;
    let previous = a.last_equity.parse::<f64>()?;
    let cash = a.cash.parse::<f64>()?;
    let loss_ok = previous <= 0.0 || (previous - equity < loss);
    let base_ok = [equity, amount, max, loss]
        .iter()
        .all(|n| n.is_finite() && *n > 0.)
        && previous.is_finite()
        && previous >= 0.0
        && cash.is_finite()
        && open
        && !a.trading_blocked
        && a.status == "ACTIVE"
        && amount <= max
        && loss_ok;
    if !base_ok || !require_cash {
        return Ok(base_ok);
    }
    let mut bp_ok = cash > 0. && amount <= cash;
    if let Some(raw) = &a.buying_power {
        let bp = raw.parse::<f64>()?;
        bp_ok &= bp.is_finite() && amount <= bp;
    }
    if let Some(raw) = &a.non_marginable_buying_power {
        let nmbp = raw.parse::<f64>()?;
        bp_ok &= nmbp.is_finite() && amount <= nmbp;
    }
    Ok(bp_ok)
}

fn min_order_usd(equity: f64, max_order_usd: f64) -> f64 {
    (equity * 0.00025).clamp(1.0, 25.0).min(max_order_usd)
}

fn plan_single_target(
    symbol: &str,
    target_pct: f64,
    equity: f64,
    pos: Option<&PositionSnapshot>,
    threshold_pct: f64,
    max_order_usd: f64,
) -> Option<RebalanceCandidate> {
    let current_usd = pos.map(|p| p.market_value).unwrap_or(0.0).max(0.0);
    let target_usd = equity * (target_pct / 100.0);
    let current_pct = (current_usd / equity) * 100.0;
    let drift_pct = current_pct - target_pct;

    if drift_pct.abs() < threshold_pct {
        return None;
    }

    let min_usd = min_order_usd(equity, max_order_usd);
    if drift_pct > 0.0 {
        let raw_usd = (current_usd - target_usd)
            .min(max_order_usd)
            .min(current_usd);
        if raw_usd < min_usd {
            return None;
        }
        let size = match pos {
            Some(p) if raw_usd >= current_usd - 0.01 && !p.qty.trim().is_empty() => {
                OrderSize::Qty(p.qty.clone())
            }
            _ => OrderSize::Notional(raw_usd),
        };
        Some(RebalanceCandidate {
            symbol: symbol.to_string(),
            side: OrderSide::Sell,
            amount_usd: raw_usd,
            size,
            current_pct,
            target_pct,
            drift_pct,
        })
    } else {
        let desired_usd = (target_usd - current_usd).min(max_order_usd);
        if desired_usd < min_usd {
            return None;
        }
        Some(RebalanceCandidate {
            symbol: symbol.to_string(),
            side: OrderSide::Buy,
            amount_usd: desired_usd,
            size: OrderSize::Notional(desired_usd),
            current_pct,
            target_pct,
            drift_pct,
        })
    }
}

pub fn plan_rebalance(
    equity: f64,
    spendable_bp: f64,
    targets: &[TargetWeight],
    positions: &HashMap<String, PositionSnapshot>,
    open_order_symbols: &HashSet<String>,
    threshold_pct: f64,
    max_order_usd: f64,
) -> Result<Vec<RebalanceCandidate>> {
    ensure!(
        equity.is_finite() && equity > 0.0,
        "invalid equity {equity}"
    );
    ensure!(
        spendable_bp.is_finite() && spendable_bp >= 0.0,
        "invalid spendable_bp {spendable_bp}"
    );
    ensure!(
        threshold_pct.is_finite()
            && threshold_pct > 0.0
            && max_order_usd.is_finite()
            && max_order_usd > 0.0,
        "invalid threshold or max_order_usd"
    );

    let min_usd = min_order_usd(equity, max_order_usd);
    let mut sells = Vec::new();
    let mut buys_raw = Vec::new();

    for target in targets {
        let norm_sym = normalize_symbol(&target.symbol);
        if open_order_symbols.contains(&norm_sym) {
            continue;
        }
        let pos = positions.get(&norm_sym);
        if let Some(candidate) = plan_single_target(
            &target.symbol,
            target.weight_pct,
            equity,
            pos,
            threshold_pct,
            max_order_usd,
        ) {
            match candidate.side {
                OrderSide::Sell => sells.push(candidate),
                OrderSide::Buy => buys_raw.push(candidate),
            }
        }
    }

    let mut remaining_bp = spendable_bp;
    let mut buys = Vec::new();
    for mut b in buys_raw {
        let bounded = b.amount_usd.min(remaining_bp);
        if bounded >= min_usd {
            remaining_bp -= bounded;
            b.amount_usd = bounded;
            b.size = OrderSize::Notional(bounded);
            buys.push(b);
        }
    }

    sells.extend(buys);
    Ok(sells)
}

pub fn sma(values: &[f64], period: usize) -> Result<f64> {
    ensure!(period > 0, "SMA period must be > 0");
    ensure!(
        values.len() >= period,
        "need at least {period} prices for SMA, got {}",
        values.len()
    );
    let slice = &values[values.len() - period..];
    ensure!(
        slice.iter().all(|v| v.is_finite() && *v > 0.0),
        "SMA input contains non-finite or non-positive price"
    );
    Ok(slice.iter().sum::<f64>() / period as f64)
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_crypto_target(
    symbol: &str,
    closes: &[f64],
    short_period: usize,
    long_period: usize,
    full_target_pct: f64,
    core_ratio_pct: f64,
    equity: f64,
    pos: Option<&PositionSnapshot>,
    has_open_order: bool,
    threshold_pct: f64,
    max_order_usd: f64,
    remaining_bp: &mut f64,
) -> Result<SmaSignalReport> {
    ensure!(
        short_period > 0 && short_period < long_period,
        "invalid SMA periods {short_period}/{long_period}"
    );
    ensure!(
        equity.is_finite() && equity > 0.0,
        "invalid equity {equity}"
    );
    ensure!(
        full_target_pct.is_finite() && full_target_pct > 0.0 && full_target_pct <= 100.0,
        "invalid full_target_pct {full_target_pct}"
    );
    ensure!(
        core_ratio_pct.is_finite() && (0.0..=100.0).contains(&core_ratio_pct),
        "invalid core_ratio_pct {core_ratio_pct}"
    );
    ensure!(
        remaining_bp.is_finite() && *remaining_bp >= 0.0,
        "invalid remaining_bp {remaining_bp}"
    );

    let price = *closes.last().context("missing crypto closes")?;
    ensure!(
        price.is_finite() && price > 0.0,
        "invalid latest price {price}"
    );

    let sma_short = sma(closes, short_period)?;
    let sma_long = sma(closes, long_period)?;

    let effective_target_pct = if sma_short > sma_long {
        full_target_pct
    } else {
        full_target_pct * (core_ratio_pct / 100.0)
    };

    let current_usd = pos.map(|p| p.market_value).unwrap_or(0.0).max(0.0);
    let current_pct = (current_usd / equity) * 100.0;

    let (signal, action) = if has_open_order {
        (CryptoSignal::Hold, None)
    } else if let Some(candidate) = plan_single_target(
        symbol,
        effective_target_pct,
        equity,
        pos,
        threshold_pct,
        max_order_usd,
    ) {
        let min_usd = min_order_usd(equity, max_order_usd);
        match candidate.side {
            OrderSide::Buy => {
                let bounded = candidate.amount_usd.min(*remaining_bp);
                if bounded >= min_usd {
                    *remaining_bp -= bounded;
                    (
                        CryptoSignal::Buy,
                        Some(CryptoOrderPlan {
                            side: OrderSide::Buy,
                            amount_usd: bounded,
                            size: OrderSize::Notional(bounded),
                        }),
                    )
                } else {
                    (CryptoSignal::Hold, None)
                }
            }
            OrderSide::Sell => (
                CryptoSignal::Sell,
                Some(CryptoOrderPlan {
                    side: OrderSide::Sell,
                    amount_usd: candidate.amount_usd,
                    size: candidate.size,
                }),
            ),
        }
    } else {
        (CryptoSignal::Hold, None)
    };

    Ok(SmaSignalReport {
        symbol: symbol.to_string(),
        price,
        sma_short,
        sma_long,
        full_target_pct,
        effective_target_pct,
        current_pct,
        signal,
        action,
    })
}

fn build_position_map(positions: &[Position]) -> HashMap<String, PositionSnapshot> {
    let mut map = HashMap::new();
    for p in positions {
        let mv = p.market_value.parse::<f64>().unwrap_or(0.0);
        map.insert(
            normalize_symbol(&p.symbol),
            PositionSnapshot {
                qty: p.qty.clone(),
                market_value: mv,
            },
        );
    }
    map
}

fn build_open_order_symbols(open_orders: &[Order]) -> HashSet<String> {
    open_orders
        .iter()
        .map(|o| normalize_symbol(&o.symbol))
        .collect()
}

async fn run_equities_rebalance(
    api: &Alpaca,
    account: &Account,
    clock: &Clock,
    pos_map: &HashMap<String, PositionSnapshot>,
    open_order_symbols: &HashSet<String>,
    spendable_bp: &mut f64,
    bucket: i64,
) -> Result<Vec<AcceptedOrder>> {
    let cfg = api.config();
    if !clock.is_open {
        tracing::info!("US equities market closed; skipping equity rebalance");
        return Ok(Vec::new());
    }

    let symbols: Vec<String> = cfg
        .equity_targets
        .iter()
        .map(|t| t.symbol.clone())
        .collect();
    let bars = api.get_latest_stock_bars(&symbols).await?;
    for symbol in &symbols {
        let b = bars
            .bars
            .get(symbol)
            .with_context(|| format!("missing IEX bar for {symbol}"))?;
        let age_secs = (clock.timestamp - b.t).num_seconds();
        ensure!(
            b.c.is_finite() && b.c > 0.0,
            "invalid {symbol} bar close {}",
            b.c
        );
        if !(0..=900).contains(&age_secs) {
            tracing::warn!(symbol = %symbol, age_secs, close = b.c, "stale IEX bar; skipping equity rebalance");
            return Ok(Vec::new());
        }
        tracing::info!(symbol = %symbol, close = b.c, age_secs, "equity bar");
    }

    let equity = account.equity.parse::<f64>()?;
    let candidates = plan_rebalance(
        equity,
        *spendable_bp,
        &cfg.equity_targets,
        pos_map,
        open_order_symbols,
        cfg.rebalance_threshold_pct,
        cfg.max,
    )?;

    if candidates.is_empty() {
        tracing::info!(
            threshold_pct = cfg.rebalance_threshold_pct,
            "US equities within target allocation threshold; no rebalance orders"
        );
        return Ok(Vec::new());
    }

    let mut accepted = Vec::new();
    for c in candidates {
        let allowed = risk_order(
            account,
            clock.is_open,
            c.amount_usd,
            cfg.max,
            cfg.loss,
            c.side == OrderSide::Buy,
        )?;
        let client_order_id = format!(
            "eq-{}-{}-b{}",
            c.symbol.to_ascii_lowercase(),
            c.side.as_str(),
            bucket
        );
        tracing::info!(
            %client_order_id,
            symbol = %c.symbol,
            side = c.side.as_str(),
            amount_usd = format_args!("{:.2}", c.amount_usd),
            current_pct = format_args!("{:.2}", c.current_pct),
            target_pct = format_args!("{:.2}", c.target_pct),
            drift_pct = format_args!("{:.2}", c.drift_pct),
            allowed,
            dry_run = cfg.dry,
            "equity rebalance candidate"
        );
        if cfg.dry || !allowed {
            continue;
        }
        if api
            .submit_order(&PaperOrder {
                symbol: c.symbol.clone(),
                side: c.side,
                size: c.size,
                time_in_force: "day",
                client_order_id,
            })
            .await?
        {
            if c.side == OrderSide::Buy {
                *spendable_bp = (*spendable_bp - c.amount_usd).max(0.0);
            }
            accepted.push(AcceptedOrder {
                symbol: c.symbol,
                side: c.side,
                amount_usd: c.amount_usd,
            });
        }
    }
    Ok(accepted)
}

struct CryptoEvaluation {
    report: SmaSignalReport,
    norm_sym: String,
}

async fn check_crypto_targets(
    api: &Alpaca,
    account: &Account,
    pos_map: &HashMap<String, PositionSnapshot>,
    open_order_symbols: &HashSet<String>,
    spendable_bp: f64,
) -> Result<Vec<CryptoEvaluation>> {
    let cfg = api.config();
    if !cfg.enable_crypto {
        tracing::info!("crypto module disabled (ENABLE_CRYPTO=false)");
        return Ok(Vec::new());
    }

    let equity = account.equity.parse::<f64>()?;
    let mut remaining_bp = spendable_bp;
    let hours_back = (cfg.crypto_sma_long as i64) + 24;
    let mut evals = Vec::with_capacity(cfg.crypto_targets.len());

    for target in &cfg.crypto_targets {
        let bars = api.get_crypto_bars(&target.symbol, hours_back).await?;
        let latest_bar = bars.last().context("missing latest crypto bar")?;
        let bar_age_secs = (Utc::now() - latest_bar.t.with_timezone(&Utc)).num_seconds();
        if bar_age_secs > 7200 {
            tracing::warn!(
                symbol = %target.symbol,
                bar_time = %latest_bar.t,
                bar_age_secs,
                "latest crypto hourly bar is older than 2 hours"
            );
        }

        let closes: Vec<f64> = bars.iter().map(|b| b.c).collect();
        let norm_sym = normalize_symbol(&target.symbol);
        let pos = pos_map.get(&norm_sym);
        let has_open_order = open_order_symbols.contains(&norm_sym);

        let report = evaluate_crypto_target(
            &target.symbol,
            &closes,
            cfg.crypto_sma_short,
            cfg.crypto_sma_long,
            target.weight_pct,
            cfg.crypto_base_allocation_pct,
            equity,
            pos,
            has_open_order,
            cfg.rebalance_threshold_pct,
            cfg.max,
            &mut remaining_bp,
        )?;

        let pos_usd = pos.map(|p| p.market_value).unwrap_or(0.0);
        let pos_qty = pos.map(|p| p.qty.as_str()).unwrap_or("0");
        tracing::info!(
            symbol = %target.symbol,
            price = format_args!("{:.2}", report.price),
            bar_time = %latest_bar.t,
            sma_short = format_args!("{:.2}", report.sma_short),
            sma_long = format_args!("{:.2}", report.sma_long),
            short_period = cfg.crypto_sma_short,
            long_period = cfg.crypto_sma_long,
            full_target_pct = format_args!("{:.1}", report.full_target_pct),
            effective_target_pct = format_args!("{:.1}", report.effective_target_pct),
            current_pct = format_args!("{:.2}", report.current_pct),
            signal = report.signal.as_str(),
            position_qty = pos_qty,
            position_usd = format_args!("{:.2}", pos_usd),
            has_open_order,
            dry_run = cfg.dry,
            "crypto 7x24 check"
        );

        evals.push(CryptoEvaluation { report, norm_sym });
    }

    Ok(evals)
}

async fn run_crypto_module(
    api: &Alpaca,
    account: &Account,
    pos_map: &HashMap<String, PositionSnapshot>,
    open_order_symbols: &HashSet<String>,
    spendable_bp: f64,
    bucket: i64,
) -> Result<(Vec<SmaSignalReport>, Vec<AcceptedOrder>)> {
    let cfg = api.config();
    let evals =
        check_crypto_targets(api, account, pos_map, open_order_symbols, spendable_bp).await?;

    let mut reports = Vec::with_capacity(evals.len());
    let mut accepted = Vec::new();

    for eval in evals {
        if let Some(plan) = eval.report.action.clone() {
            let allowed = risk_order(
                account,
                true,
                plan.amount_usd,
                cfg.max,
                cfg.loss,
                plan.side == OrderSide::Buy,
            )?;
            let client_order_id = format!(
                "cr-{}-{}-b{}",
                eval.norm_sym.to_ascii_lowercase(),
                plan.side.as_str(),
                bucket
            );
            tracing::info!(
                %client_order_id,
                symbol = %eval.report.symbol,
                side = plan.side.as_str(),
                amount_usd = format_args!("{:.2}", plan.amount_usd),
                effective_target_pct = format_args!("{:.1}", eval.report.effective_target_pct),
                current_pct = format_args!("{:.2}", eval.report.current_pct),
                allowed,
                dry_run = cfg.dry,
                "crypto order candidate"
            );
            if !cfg.dry
                && allowed
                && api
                    .submit_order(&PaperOrder {
                        symbol: eval.report.symbol.clone(),
                        side: plan.side,
                        size: plan.size,
                        time_in_force: "gtc",
                        client_order_id,
                    })
                    .await?
            {
                accepted.push(AcceptedOrder {
                    symbol: eval.report.symbol.clone(),
                    side: plan.side,
                    amount_usd: plan.amount_usd,
                });
            }
        }
        reports.push(eval.report);
    }

    Ok((reports, accepted))
}

pub async fn cycle(api: &Alpaca, check: bool) -> Result<CycleOutcome> {
    let (account, clock, positions, open_orders) = tokio::try_join!(
        api.get_account(),
        api.get_clock(),
        api.list_positions(),
        api.list_open_orders(),
    )?;
    let cfg = api.config();
    let mut spendable_bp = effective_spendable_buying_power(&account, cfg.buying_power_buffer_pct)?;
    tracing::info!(
        status = %account.status,
        equity = %account.equity,
        cash = %account.cash,
        spendable_bp = format_args!("{:.2}", spendable_bp),
        market_open = clock.is_open,
        positions = positions.len(),
        open_orders = open_orders.len(),
        dry_run = cfg.dry
    );
    if check {
        return Ok(CycleOutcome {
            account,
            clock,
            positions,
            crypto_reports: Vec::new(),
            accepted_orders: Vec::new(),
        });
    }

    let pos_map = build_position_map(&positions);
    let open_order_symbols = build_open_order_symbols(&open_orders);
    let bucket = order_bucket(Utc::now(), cfg.interval);

    let eq_res = run_equities_rebalance(
        api,
        &account,
        &clock,
        &pos_map,
        &open_order_symbols,
        &mut spendable_bp,
        bucket,
    )
    .await;
    if let Err(ref err) = eq_res {
        tracing::error!(module = "equities", %err);
    }

    let crypto_res = run_crypto_module(
        api,
        &account,
        &pos_map,
        &open_order_symbols,
        spendable_bp,
        bucket,
    )
    .await;
    if let Err(ref err) = crypto_res {
        tracing::error!(module = "crypto", %err);
    }

    let mut accepted_orders = eq_res?;
    let (crypto_reports, crypto_orders) = crypto_res?;
    accepted_orders.extend(crypto_orders);
    Ok(CycleOutcome {
        account,
        clock,
        positions,
        crypto_reports,
        accepted_orders,
    })
}

pub async fn notify_lark_snapshot(api: &Alpaca, lark: &LarkClient) -> Result<()> {
    ensure!(lark.is_enabled(), "LARK_WEBHOOK_URL is not configured");
    let (account, clock, positions, orders, open_orders) = tokio::try_join!(
        api.get_account(),
        api.get_clock(),
        api.list_positions(),
        api.list_orders(5),
        api.list_open_orders(),
    )?;
    let cfg = api.config();
    let pos_map = build_position_map(&positions);
    let open_order_symbols = build_open_order_symbols(&open_orders);
    let spendable_bp = effective_spendable_buying_power(&account, cfg.buying_power_buffer_pct)?;
    let crypto_reports: Vec<SmaSignalReport> =
        check_crypto_targets(api, &account, &pos_map, &open_order_symbols, spendable_bp)
            .await?
            .into_iter()
            .map(|e| e.report)
            .collect();

    let report = LarkReport {
        title: "Alpaca Paper 策略巡检报告",
        level: CardLevel::Summary,
        dry_run: cfg.dry,
        equity_targets: &cfg.equity_targets,
        crypto_targets: &cfg.crypto_targets,
        sma_short_period: cfg.crypto_sma_short,
        sma_long_period: cfg.crypto_sma_long,
        crypto_base_allocation_pct: cfg.crypto_base_allocation_pct,
        account: Some(&account),
        clock: Some(&clock),
        positions: &positions,
        orders: &orders,
        crypto_reports: &crypto_reports,
        event_note: None,
    };
    lark.send_report(&report).await?;
    tracing::info!("Lark notification sent");
    Ok(())
}

pub async fn send_daemon_lark_report(
    api: &Alpaca,
    lark: &LarkClient,
    title: &str,
    level: CardLevel,
    outcome: Option<&CycleOutcome>,
    event_note: Option<&str>,
) -> Result<()> {
    let orders = if outcome.is_some() {
        api.list_orders(5).await.unwrap_or_else(|err| {
            tracing::warn!(%err, "failed to fetch recent orders for Lark card");
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let cfg = api.config();
    let report = LarkReport {
        title,
        level,
        dry_run: cfg.dry,
        equity_targets: &cfg.equity_targets,
        crypto_targets: &cfg.crypto_targets,
        sma_short_period: cfg.crypto_sma_short,
        sma_long_period: cfg.crypto_sma_long,
        crypto_base_allocation_pct: cfg.crypto_base_allocation_pct,
        account: outcome.map(|o| &o.account),
        clock: outcome.map(|o| &o.clock),
        positions: outcome.map(|o| o.positions.as_slice()).unwrap_or(&[]),
        orders: &orders,
        crypto_reports: outcome.map(|o| o.crypto_reports.as_slice()).unwrap_or(&[]),
        event_note,
    };
    lark.send_report(&report).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            equity: "100".into(),
            last_equity: "100".into(),
            cash: "10".into(),
            buying_power: None,
            non_marginable_buying_power: None,
            trading_blocked: false,
            status: "ACTIVE".into(),
        }
    }

    fn balanced_equity_targets() -> Vec<TargetWeight> {
        vec![
            TargetWeight {
                symbol: "SPY".into(),
                weight_pct: 35.0,
            },
            TargetWeight {
                symbol: "QQQ".into(),
                weight_pct: 25.0,
            },
            TargetWeight {
                symbol: "SGOV".into(),
                weight_pct: 15.0,
            },
        ]
    }

    #[test]
    fn limits() {
        let a = account();
        assert!(risk(&a, true, 10., 10., 5.).unwrap());
        assert!(!risk(&a, true, 10., 9., 5.).unwrap());
        assert!(!risk(&a, true, 11., 20., 5.).unwrap());
        assert!(!risk(&a, false, 10., 10., 5.).unwrap());
    }

    #[test]
    fn risk_allows_sell_without_cash_but_enforces_loss_and_max() {
        let mut a = account();
        a.cash = "0".into();
        assert!(!risk_order(&a, true, 10., 10., 5., true).unwrap());
        assert!(risk_order(&a, true, 10., 10., 5., false).unwrap());
        assert!(!risk_order(&a, true, 11., 10., 5., false).unwrap());
        a.equity = "94".into();
        assert!(!risk_order(&a, true, 5., 10., 5., false).unwrap());

        // Insufficient non_marginable_buying_power blocks buy even if cash is high
        let mut bp_limited = account();
        bp_limited.cash = "50000".into();
        bp_limited.buying_power = Some("100000".into());
        bp_limited.non_marginable_buying_power = Some("1000".into());
        assert!(!risk_order(&bp_limited, true, 5000., 15000., 3000., true).unwrap());
        assert!(risk_order(&bp_limited, true, 1000., 15000., 3000., true).unwrap());

        // Alpaca Paper accounts without prior close report last_equity="0"
        let mut zero_prev = account();
        zero_prev.equity = "100000".into();
        zero_prev.last_equity = "0".into();
        zero_prev.cash = "100000".into();
        assert!(risk_order(&zero_prev, true, 9000., 15000., 3000., true).unwrap());
    }

    #[test]
    fn loss_and_invalid_data() {
        let mut a = account();
        for v in ["95", "90", "NaN"] {
            a.equity = v.into();
            assert!(!risk(&a, true, 10., 10., 5.).unwrap());
        }
    }

    #[test]
    fn spendable_buying_power_respects_non_marginable_bp_and_buffer() {
        let a = Account {
            equity: "100000".into(),
            last_equity: "100000".into(),
            cash: "100000".into(),
            buying_power: Some("200000".into()),
            non_marginable_buying_power: Some("98000".into()),
            trading_blocked: false,
            status: "ACTIVE".into(),
        };
        // min(100000, 200000, 98000) - 0.5% * 100000 = 98000 - 500 = 97500
        let bp = effective_spendable_buying_power(&a, 0.5).unwrap();
        assert!((bp - 97_500.0).abs() < 1e-6);

        // Low cash leaves 0 after buffer rather than negative
        let low = Account {
            equity: "100000".into(),
            last_equity: "100000".into(),
            cash: "300".into(),
            buying_power: Some("50000".into()),
            non_marginable_buying_power: Some("300".into()),
            trading_blocked: false,
            status: "ACTIVE".into(),
        };
        assert!((effective_spendable_buying_power(&low, 0.5).unwrap() - 0.0).abs() < 1e-9);
    }

    #[test]
    fn rebalance_100k_equities_ramps_with_15k_cap_and_skips_open_orders() {
        let targets = balanced_equity_targets();
        let mut positions = HashMap::new();
        let open = HashSet::new();

        // Round 1: $0 held -> SPY 15k, QQQ 15k, SGOV 15k (all capped at $15k)
        let r1 = plan_rebalance(
            100_000.0, 99_500.0, &targets, &positions, &open, 2.0, 15_000.0,
        )
        .unwrap();
        assert_eq!(r1.len(), 3);
        assert_eq!(r1[0].symbol, "SPY");
        assert!((r1[0].amount_usd - 15_000.0).abs() < 1e-6);
        assert_eq!(r1[1].symbol, "QQQ");
        assert!((r1[1].amount_usd - 15_000.0).abs() < 1e-6);
        assert_eq!(r1[2].symbol, "SGOV");
        assert!((r1[2].amount_usd - 15_000.0).abs() < 1e-6);

        // Round 2: after fills -> SPY 15k/35k, QQQ 15k/25k, SGOV 15k/15k
        positions.insert(
            "SPY".into(),
            PositionSnapshot {
                qty: "25".into(),
                market_value: 15_000.0,
            },
        );
        positions.insert(
            "QQQ".into(),
            PositionSnapshot {
                qty: "28".into(),
                market_value: 15_000.0,
            },
        );
        positions.insert(
            "SGOV".into(),
            PositionSnapshot {
                qty: "149".into(),
                market_value: 15_000.0,
            },
        );
        let r2 = plan_rebalance(
            100_000.0, 54_500.0, &targets, &positions, &open, 2.0, 15_000.0,
        )
        .unwrap();
        assert_eq!(r2.len(), 2);
        assert_eq!(r2[0].symbol, "SPY");
        assert!((r2[0].amount_usd - 15_000.0).abs() < 1e-6);
        assert_eq!(r2[1].symbol, "QQQ");
        assert!((r2[1].amount_usd - 10_000.0).abs() < 1e-6);

        // Round 3: SPY 30k/35k, QQQ 25k/25k -> SPY buys remaining $5k
        positions.get_mut("SPY").unwrap().market_value = 30_000.0;
        positions.get_mut("QQQ").unwrap().market_value = 25_000.0;
        let r3 = plan_rebalance(
            100_000.0, 29_500.0, &targets, &positions, &open, 2.0, 15_000.0,
        )
        .unwrap();
        assert_eq!(r3.len(), 1);
        assert_eq!(r3[0].symbol, "SPY");
        assert!((r3[0].amount_usd - 5_000.0).abs() < 1e-6);

        // If SPY has an open order in flight, skip SPY
        let mut open_spy = HashSet::new();
        open_spy.insert("SPY".into());
        let r3_open = plan_rebalance(
            100_000.0, 29_500.0, &targets, &positions, &open_spy, 2.0, 15_000.0,
        )
        .unwrap();
        assert!(r3_open.is_empty());
    }

    #[test]
    fn rebalance_skips_within_threshold_and_orders_sells_before_buys() {
        let targets = balanced_equity_targets();
        let open = HashSet::new();
        let mut positions = HashMap::new();
        // Equity = 1000: SPY=340 (-1% < 2% -> skip), QQQ=300 (+5% -> sell), SGOV=100 (-5% -> buy)
        positions.insert(
            "SPY".into(),
            PositionSnapshot {
                qty: "0.6".into(),
                market_value: 340.0,
            },
        );
        positions.insert(
            "QQQ".into(),
            PositionSnapshot {
                qty: "0.6".into(),
                market_value: 300.0,
            },
        );
        positions.insert(
            "SGOV".into(),
            PositionSnapshot {
                qty: "1.0".into(),
                market_value: 100.0,
            },
        );
        let plan = plan_rebalance(1000.0, 260.0, &targets, &positions, &open, 2.0, 25.0).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].symbol, "QQQ");
        assert_eq!(plan[0].side, OrderSide::Sell);
        assert_eq!(plan[0].size, OrderSize::Notional(25.0));
        assert_eq!(plan[1].symbol, "SGOV");
        assert_eq!(plan[1].side, OrderSide::Buy);
        assert_eq!(plan[1].size, OrderSize::Notional(25.0));
    }

    #[test]
    fn rebalance_partial_and_full_overweight_sell() {
        let open = HashSet::new();
        let mut positions = HashMap::new();
        let partial_targets = vec![
            TargetWeight {
                symbol: "SGOV".into(),
                weight_pct: 90.0,
            },
            TargetWeight {
                symbol: "SPY".into(),
                weight_pct: 10.0,
            },
        ];
        positions.insert(
            "SGOV".into(),
            PositionSnapshot {
                qty: "0.8".into(),
                market_value: 80.0,
            },
        );
        positions.insert(
            "SPY".into(),
            PositionSnapshot {
                qty: "0.05".into(),
                market_value: 20.0,
            },
        );
        let plan =
            plan_rebalance(100.0, 0.0, &partial_targets, &positions, &open, 5.0, 25.0).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].side, OrderSide::Sell);
        assert_eq!(plan[0].size, OrderSize::Notional(10.0));

        let tiny_targets = vec![
            TargetWeight {
                symbol: "SGOV".into(),
                weight_pct: 99.99,
            },
            TargetWeight {
                symbol: "SPY".into(),
                weight_pct: 0.01,
            },
        ];
        let full_plan =
            plan_rebalance(100.0, 0.0, &tiny_targets, &positions, &open, 5.0, 25.0).unwrap();
        assert_eq!(full_plan.len(), 1);
        assert_eq!(full_plan[0].side, OrderSide::Sell);
        assert_eq!(full_plan[0].size, OrderSize::Qty("0.05".into()));
    }

    #[test]
    fn crypto_core_plus_trend_avoids_idle_cash_and_rebalances_across_regimes() {
        let rising: Vec<f64> = (1..=60).map(|i| 100.0 + i as f64).collect();
        let falling: Vec<f64> = (1..=60).map(|i| 200.0 - i as f64).collect();
        let mut remaining_bp = 99_500.0;

        // 1. Bearish SMA12 < SMA48 with $0 held -> builds 60% core position (BTC 15% * 60% = 9% = $9,000)
        let bear_entry = evaluate_crypto_target(
            "BTC/USD",
            &falling,
            12,
            48,
            15.0,
            60.0,
            100_000.0,
            None,
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert!((bear_entry.effective_target_pct - 9.0).abs() < 1e-9);
        assert_eq!(bear_entry.signal, CryptoSignal::Buy);
        assert_eq!(
            bear_entry.action,
            Some(CryptoOrderPlan {
                side: OrderSide::Buy,
                amount_usd: 9_000.0,
                size: OrderSize::Notional(9_000.0),
            })
        );
        assert!((remaining_bp - 90_500.0).abs() < 1e-6);

        // 2. Bearish SMA12 < SMA48 when core 9% ($9,000) already held -> Hold
        let core_pos = PositionSnapshot {
            qty: "0.2".into(),
            market_value: 9_000.0,
        };
        let bear_hold = evaluate_crypto_target(
            "BTC/USD",
            &falling,
            12,
            48,
            15.0,
            60.0,
            100_000.0,
            Some(&core_pos),
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert_eq!(bear_hold.signal, CryptoSignal::Hold);
        assert!(bear_hold.action.is_none());

        // 3. Trend turns bullish (SMA12 > SMA48) while holding 9% -> adds 6% ($6,000) to reach full 15%
        let bull_add = evaluate_crypto_target(
            "BTC/USD",
            &rising,
            12,
            48,
            15.0,
            60.0,
            100_000.0,
            Some(&core_pos),
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert!((bull_add.effective_target_pct - 15.0).abs() < 1e-9);
        assert_eq!(bull_add.signal, CryptoSignal::Buy);
        assert_eq!(
            bull_add.action,
            Some(CryptoOrderPlan {
                side: OrderSide::Buy,
                amount_usd: 6_000.0,
                size: OrderSize::Notional(6_000.0),
            })
        );

        // 4. Trend turns bearish while holding full 15% ($15,000) -> trims $6,000 back to 9% core (never exits to 0!)
        let full_pos = PositionSnapshot {
            qty: "0.33".into(),
            market_value: 15_000.0,
        };
        let bull_to_bear = evaluate_crypto_target(
            "BTC/USD",
            &falling,
            12,
            48,
            15.0,
            60.0,
            100_000.0,
            Some(&full_pos),
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert!((bull_to_bear.effective_target_pct - 9.0).abs() < 1e-9);
        assert_eq!(bull_to_bear.signal, CryptoSignal::Sell);
        assert_eq!(
            bull_to_bear.action,
            Some(CryptoOrderPlan {
                side: OrderSide::Sell,
                amount_usd: 6_000.0,
                size: OrderSize::Notional(6_000.0),
            })
        );

        // 5. ETH/USD (10% full -> 6% core): 4% delta triggers cleanly with 2% threshold
        let eth_core = PositionSnapshot {
            qty: "2.0".into(),
            market_value: 6_000.0,
        };
        let eth_bull = evaluate_crypto_target(
            "ETH/USD",
            &rising,
            12,
            48,
            10.0,
            60.0,
            100_000.0,
            Some(&eth_core),
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert_eq!(eth_bull.signal, CryptoSignal::Buy);
        assert_eq!(
            eth_bull.action,
            Some(CryptoOrderPlan {
                side: OrderSide::Buy,
                amount_usd: 4_000.0,
                size: OrderSize::Notional(4_000.0),
            })
        );
    }

    #[test]
    fn crypto_multi_symbol_respects_buying_power_and_open_orders() {
        let rising: Vec<f64> = (1..=60).map(|i| 100.0 + i as f64).collect();
        let mut remaining_bp = 20_000.0;

        // BTC wants 15% ($15,000), leaves $5,000 for ETH (wants $10,000)
        let btc = evaluate_crypto_target(
            "BTC/USD",
            &rising,
            12,
            48,
            15.0,
            60.0,
            100_000.0,
            None,
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert_eq!(btc.action.as_ref().unwrap().amount_usd, 15_000.0);
        assert!((remaining_bp - 5_000.0).abs() < 1e-6);

        let eth = evaluate_crypto_target(
            "ETH/USD",
            &rising,
            12,
            48,
            10.0,
            60.0,
            100_000.0,
            None,
            false,
            2.0,
            15_000.0,
            &mut remaining_bp,
        )
        .unwrap();
        assert_eq!(eth.action.as_ref().unwrap().amount_usd, 5_000.0);
        assert!((remaining_bp - 0.0).abs() < 1e-6);

        // Open order prevents duplicate submission
        let mut bp2 = 50_000.0;
        let blocked = evaluate_crypto_target(
            "BTC/USD", &rising, 12, 48, 15.0, 60.0, 100_000.0, None, true, 2.0, 15_000.0, &mut bp2,
        )
        .unwrap();
        assert_eq!(blocked.signal, CryptoSignal::Hold);
        assert!(blocked.action.is_none());
    }

    #[test]
    fn crypto_sma_rejects_short_history_or_bad_prices() {
        let too_short = vec![100.0; 20];
        let mut bp = 10_000.0;
        assert!(
            evaluate_crypto_target(
                "BTC/USD", &too_short, 12, 48, 15.0, 60.0, 100_000.0, None, false, 2.0, 15_000.0,
                &mut bp,
            )
            .is_err()
        );

        let mut bad = vec![100.0; 50];
        bad[45] = f64::NAN;
        assert!(
            evaluate_crypto_target(
                "BTC/USD", &bad, 12, 48, 15.0, 60.0, 100_000.0, None, false, 2.0, 15_000.0,
                &mut bp,
            )
            .is_err()
        );
    }

    #[test]
    fn order_bucket_stays_stable_within_interval_and_advances_next_cycle() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-21T14:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t1 = DateTime::parse_from_rfc3339("2026-12-21T14:34:59Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-12-21T14:35:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(order_bucket(t0, 300), order_bucket(t1, 300));
        assert_eq!(order_bucket(t0, 300) + 1, order_bucket(t2, 300));
    }
}
