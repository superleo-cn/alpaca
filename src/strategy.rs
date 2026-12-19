use crate::{
    alpaca::{
        Account, Alpaca, Clock, OrderSide, OrderSize, PaperOrder, Position, normalize_symbol,
    },
    config::TargetWeight,
    lark::{CardLevel, LarkClient, LarkReport},
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, Utc};
use std::collections::HashMap;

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
    pub price: f64,
    pub sma_short: f64,
    pub sma_long: f64,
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
    pub crypto_report: Option<SmaSignalReport>,
    pub accepted_orders: Vec<AcceptedOrder>,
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
    let base_ok = [equity, previous, amount, max, loss]
        .iter()
        .all(|n| n.is_finite() && *n > 0.)
        && cash.is_finite()
        && cash >= 0.
        && open
        && !a.trading_blocked
        && a.status == "ACTIVE"
        && amount <= max
        && previous - equity < loss;
    Ok(base_ok && (!require_cash || (cash > 0. && amount <= cash)))
}

pub fn plan_rebalance(
    equity: f64,
    cash: f64,
    targets: &[TargetWeight],
    positions: &HashMap<String, PositionSnapshot>,
    threshold_pct: f64,
    max_order_usd: f64,
) -> Result<Vec<RebalanceCandidate>> {
    ensure!(
        equity.is_finite() && equity > 0.0,
        "invalid equity {equity}"
    );
    ensure!(cash.is_finite() && cash >= 0.0, "invalid cash {cash}");
    ensure!(
        threshold_pct.is_finite()
            && threshold_pct > 0.0
            && max_order_usd.is_finite()
            && max_order_usd > 0.0,
        "invalid threshold or max_order_usd"
    );

    let mut sells = Vec::new();
    let mut buy_deltas = Vec::new();

    for target in targets {
        let pos = positions.get(&target.symbol);
        let current_usd = pos.map(|p| p.market_value).unwrap_or(0.0).max(0.0);
        let target_usd = equity * (target.weight_pct / 100.0);
        let current_pct = (current_usd / equity) * 100.0;
        let drift_pct = current_pct - target.weight_pct;

        if drift_pct.abs() < threshold_pct {
            continue;
        }

        if drift_pct > 0.0 {
            let raw_usd = (current_usd - target_usd)
                .min(max_order_usd)
                .min(current_usd);
            if raw_usd >= 1.0 {
                let size = match pos {
                    Some(p) if raw_usd >= current_usd - 0.01 && !p.qty.trim().is_empty() => {
                        OrderSize::Qty(p.qty.clone())
                    }
                    _ => OrderSize::Notional(raw_usd),
                };
                sells.push(RebalanceCandidate {
                    symbol: target.symbol.clone(),
                    side: OrderSide::Sell,
                    amount_usd: raw_usd,
                    size,
                    current_pct,
                    target_pct: target.weight_pct,
                    drift_pct,
                });
            }
        } else {
            let desired_usd = (target_usd - current_usd).min(max_order_usd);
            if desired_usd >= 1.0 {
                buy_deltas.push((target, current_pct, drift_pct, desired_usd));
            }
        }
    }

    let mut remaining_cash = cash;
    let mut buys = Vec::new();
    for (target, current_pct, drift_pct, desired_usd) in buy_deltas {
        let bounded = desired_usd.min(remaining_cash);
        if bounded >= 1.0 {
            remaining_cash -= bounded;
            buys.push(RebalanceCandidate {
                symbol: target.symbol.clone(),
                side: OrderSide::Buy,
                amount_usd: bounded,
                size: OrderSize::Notional(bounded),
                current_pct,
                target_pct: target.weight_pct,
                drift_pct,
            });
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

pub fn evaluate_crypto_sma(
    closes: &[f64],
    short_period: usize,
    long_period: usize,
    position_usd: f64,
    position_qty: &str,
    max_order_usd: f64,
    cash: f64,
) -> Result<SmaSignalReport> {
    ensure!(
        short_period > 0 && short_period < long_period,
        "invalid SMA periods {short_period}/{long_period}"
    );
    ensure!(
        position_usd.is_finite() && position_usd >= 0.0,
        "invalid position_usd {position_usd}"
    );
    let price = *closes.last().context("missing crypto closes")?;
    ensure!(
        price.is_finite() && price > 0.0,
        "invalid latest price {price}"
    );

    let sma_short = sma(closes, short_period)?;
    let sma_long = sma(closes, long_period)?;

    let (signal, action) = if sma_short > sma_long {
        if position_usd < 1.0 {
            let amount = max_order_usd.min(cash);
            if amount >= 1.0 {
                (
                    CryptoSignal::Buy,
                    Some(CryptoOrderPlan {
                        side: OrderSide::Buy,
                        amount_usd: amount,
                        size: OrderSize::Notional(amount),
                    }),
                )
            } else {
                (CryptoSignal::Hold, None)
            }
        } else {
            (CryptoSignal::Hold, None)
        }
    } else if sma_short < sma_long {
        if position_usd >= 1.0 {
            let amount = position_usd.min(max_order_usd);
            let size = if position_usd <= max_order_usd && !position_qty.trim().is_empty() {
                OrderSize::Qty(position_qty.to_string())
            } else {
                OrderSize::Notional(amount)
            };
            (
                CryptoSignal::Sell,
                Some(CryptoOrderPlan {
                    side: OrderSide::Sell,
                    amount_usd: amount,
                    size,
                }),
            )
        } else {
            (CryptoSignal::Hold, None)
        }
    } else {
        (CryptoSignal::Hold, None)
    };

    Ok(SmaSignalReport {
        price,
        sma_short,
        sma_long,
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

async fn run_equities_rebalance(
    api: &Alpaca,
    account: &Account,
    clock: &Clock,
    pos_map: &HashMap<String, PositionSnapshot>,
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
    let cash = account.cash.parse::<f64>()?;
    let candidates = plan_rebalance(
        equity,
        cash,
        &cfg.equity_targets,
        pos_map,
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

    let market_date = clock.timestamp.date_naive();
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
            "rebalance-{}-{}-{}",
            c.symbol.to_ascii_lowercase(),
            c.side.as_str(),
            market_date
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
            accepted.push(AcceptedOrder {
                symbol: c.symbol,
                side: c.side,
                amount_usd: c.amount_usd,
            });
        }
    }
    Ok(accepted)
}

struct CryptoCheck {
    report: SmaSignalReport,
    latest_bar_time: DateTime<FixedOffset>,
    norm_sym: String,
}

async fn check_crypto_sma(
    api: &Alpaca,
    account: &Account,
    pos_map: &HashMap<String, PositionSnapshot>,
) -> Result<Option<CryptoCheck>> {
    let cfg = api.config();
    if !cfg.enable_crypto {
        tracing::info!("crypto module disabled (ENABLE_CRYPTO=false)");
        return Ok(None);
    }

    let hours_back = (cfg.crypto_sma_long as i64) + 24;
    let bars = api.get_crypto_bars(&cfg.crypto_symbol, hours_back).await?;
    let latest_bar = bars.last().context("missing latest crypto bar")?;
    let bar_age_secs = (Utc::now() - latest_bar.t.with_timezone(&Utc)).num_seconds();
    if bar_age_secs > 7200 {
        tracing::warn!(
            symbol = %cfg.crypto_symbol,
            bar_time = %latest_bar.t,
            bar_age_secs,
            "latest crypto hourly bar is older than 2 hours"
        );
    }

    let closes: Vec<f64> = bars.iter().map(|b| b.c).collect();
    let norm_sym = normalize_symbol(&cfg.crypto_symbol);
    let pos = pos_map.get(&norm_sym);
    let pos_usd = pos.map(|p| p.market_value).unwrap_or(0.0).max(0.0);
    let pos_qty = pos.map(|p| p.qty.as_str()).unwrap_or("0");
    let cash = account.cash.parse::<f64>()?;

    let report = evaluate_crypto_sma(
        &closes,
        cfg.crypto_sma_short,
        cfg.crypto_sma_long,
        pos_usd,
        pos_qty,
        cfg.max,
        cash,
    )?;

    tracing::info!(
        symbol = %cfg.crypto_symbol,
        price = format_args!("{:.2}", report.price),
        bar_time = %latest_bar.t,
        sma_short = format_args!("{:.2}", report.sma_short),
        sma_long = format_args!("{:.2}", report.sma_long),
        short_period = cfg.crypto_sma_short,
        long_period = cfg.crypto_sma_long,
        signal = report.signal.as_str(),
        position_qty = pos_qty,
        position_usd = format_args!("{:.2}", pos_usd),
        dry_run = cfg.dry,
        "crypto 7x24 check"
    );

    Ok(Some(CryptoCheck {
        report,
        latest_bar_time: latest_bar.t,
        norm_sym,
    }))
}

async fn run_crypto_module(
    api: &Alpaca,
    account: &Account,
    pos_map: &HashMap<String, PositionSnapshot>,
) -> Result<(Option<SmaSignalReport>, Option<AcceptedOrder>)> {
    let cfg = api.config();
    let Some(check) = check_crypto_sma(api, account, pos_map).await? else {
        return Ok((None, None));
    };

    let mut accepted = None;
    if let Some(plan) = check.report.action.clone() {
        let allowed = risk_order(
            account,
            true,
            plan.amount_usd,
            cfg.max,
            cfg.loss,
            plan.side == OrderSide::Buy,
        )?;
        let client_order_id = format!(
            "crypto-{}-{}-{}",
            check.norm_sym.to_ascii_lowercase(),
            plan.side.as_str(),
            check.latest_bar_time.format("%Y%m%dT%H")
        );
        tracing::info!(
            %client_order_id,
            symbol = %cfg.crypto_symbol,
            side = plan.side.as_str(),
            amount_usd = format_args!("{:.2}", plan.amount_usd),
            allowed,
            dry_run = cfg.dry,
            "crypto order candidate"
        );
        if !cfg.dry
            && allowed
            && api
                .submit_order(&PaperOrder {
                    symbol: cfg.crypto_symbol.clone(),
                    side: plan.side,
                    size: plan.size,
                    time_in_force: "gtc",
                    client_order_id,
                })
                .await?
        {
            accepted = Some(AcceptedOrder {
                symbol: cfg.crypto_symbol.clone(),
                side: plan.side,
                amount_usd: plan.amount_usd,
            });
        }
    }
    Ok((Some(check.report), accepted))
}

pub async fn cycle(api: &Alpaca, check: bool) -> Result<CycleOutcome> {
    let (account, clock, positions) =
        tokio::try_join!(api.get_account(), api.get_clock(), api.list_positions())?;
    tracing::info!(
        status = %account.status,
        equity = %account.equity,
        cash = %account.cash,
        market_open = clock.is_open,
        positions = positions.len(),
        dry_run = api.config().dry
    );
    if check {
        return Ok(CycleOutcome {
            account,
            clock,
            positions,
            crypto_report: None,
            accepted_orders: Vec::new(),
        });
    }

    let pos_map = build_position_map(&positions);
    let eq_res = run_equities_rebalance(api, &account, &clock, &pos_map).await;
    if let Err(ref err) = eq_res {
        tracing::error!(module = "equities", %err);
    }
    let crypto_res = run_crypto_module(api, &account, &pos_map).await;
    if let Err(ref err) = crypto_res {
        tracing::error!(module = "crypto", %err);
    }
    let mut accepted_orders = eq_res?;
    let (crypto_report, crypto_order) = crypto_res?;
    if let Some(ord) = crypto_order {
        accepted_orders.push(ord);
    }
    Ok(CycleOutcome {
        account,
        clock,
        positions,
        crypto_report,
        accepted_orders,
    })
}

pub async fn notify_lark_snapshot(api: &Alpaca, lark: &LarkClient) -> Result<()> {
    ensure!(lark.is_enabled(), "LARK_WEBHOOK_URL is not configured");
    let (account, clock, positions, orders) = tokio::try_join!(
        api.get_account(),
        api.get_clock(),
        api.list_positions(),
        api.list_orders(5),
    )?;
    let pos_map = build_position_map(&positions);
    let crypto_report = check_crypto_sma(api, &account, &pos_map)
        .await?
        .map(|c| c.report);

    let cfg = api.config();
    let report = LarkReport {
        title: "Alpaca Paper 策略巡检报告",
        level: CardLevel::Summary,
        dry_run: cfg.dry,
        crypto_symbol: &cfg.crypto_symbol,
        sma_short_period: cfg.crypto_sma_short,
        sma_long_period: cfg.crypto_sma_long,
        account: Some(&account),
        clock: Some(&clock),
        positions: &positions,
        orders: &orders,
        crypto_report: crypto_report.as_ref(),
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
        crypto_symbol: &cfg.crypto_symbol,
        sma_short_period: cfg.crypto_sma_short,
        sma_long_period: cfg.crypto_sma_long,
        account: outcome.map(|o| &o.account),
        clock: outcome.map(|o| &o.clock),
        positions: outcome.map(|o| o.positions.as_slice()).unwrap_or(&[]),
        orders: &orders,
        crypto_report: outcome.and_then(|o| o.crypto_report.as_ref()),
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
            trading_blocked: false,
            status: "ACTIVE".into(),
        }
    }

    fn default_targets() -> Vec<TargetWeight> {
        vec![
            TargetWeight {
                symbol: "SGOV".into(),
                weight_pct: 70.0,
            },
            TargetWeight {
                symbol: "SPY".into(),
                weight_pct: 20.0,
            },
            TargetWeight {
                symbol: "QQQ".into(),
                weight_pct: 10.0,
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
    fn rebalance_buys_underweight_capped_by_max_order_and_cash() {
        let targets = default_targets();
        let positions = HashMap::new();
        let plan = plan_rebalance(1000.0, 60.0, &targets, &positions, 5.0, 25.0).unwrap();
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].symbol, "SGOV");
        assert_eq!(plan[0].side, OrderSide::Buy);
        assert!((plan[0].amount_usd - 25.0).abs() < 1e-9);
        assert_eq!(plan[1].symbol, "SPY");
        assert!((plan[1].amount_usd - 25.0).abs() < 1e-9);
        assert_eq!(plan[2].symbol, "QQQ");
        // Remaining cash is 60 - 25 - 25 = 10
        assert!((plan[2].amount_usd - 10.0).abs() < 1e-9);
    }

    #[test]
    fn rebalance_skips_within_threshold_and_orders_sells_before_buys() {
        let targets = default_targets();
        let mut positions = HashMap::new();
        // Equity = 1000: SGOV=660 (-4% < 5% threshold -> skip), SPY=260 (+6% -> sell), QQQ=40 (-6% -> buy)
        positions.insert(
            "SGOV".into(),
            PositionSnapshot {
                qty: "6.6".into(),
                market_value: 660.0,
            },
        );
        positions.insert(
            "SPY".into(),
            PositionSnapshot {
                qty: "0.5".into(),
                market_value: 260.0,
            },
        );
        positions.insert(
            "QQQ".into(),
            PositionSnapshot {
                qty: "0.1".into(),
                market_value: 40.0,
            },
        );
        let plan = plan_rebalance(1000.0, 40.0, &targets, &positions, 5.0, 25.0).unwrap();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].symbol, "SPY");
        assert_eq!(plan[0].side, OrderSide::Sell);
        assert_eq!(plan[0].size, OrderSize::Notional(25.0));
        assert_eq!(plan[1].symbol, "QQQ");
        assert_eq!(plan[1].side, OrderSide::Buy);
        assert_eq!(plan[1].size, OrderSize::Notional(25.0));
    }

    #[test]
    fn rebalance_partial_and_full_overweight_sell() {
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
        let plan = plan_rebalance(100.0, 0.0, &partial_targets, &positions, 5.0, 25.0).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].side, OrderSide::Sell);
        assert_eq!(plan[0].size, OrderSize::Notional(10.0));

        // When target_usd <= 0.01 and current_usd <= max_order_usd, full close uses Qty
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
        let full_plan = plan_rebalance(100.0, 0.0, &tiny_targets, &positions, 5.0, 25.0).unwrap();
        assert_eq!(full_plan.len(), 1);
        assert_eq!(full_plan[0].side, OrderSide::Sell);
        assert_eq!(full_plan[0].size, OrderSize::Qty("0.05".into()));
    }

    #[test]
    fn crypto_sma_signals_buy_hold_sell() {
        // Rising prices: SMA12 > SMA48
        let rising: Vec<f64> = (1..=60).map(|i| 100.0 + i as f64).collect();
        let buy_report = evaluate_crypto_sma(&rising, 12, 48, 0.0, "0", 25.0, 100.0).unwrap();
        assert_eq!(buy_report.signal, CryptoSignal::Buy);
        assert!(buy_report.sma_short > buy_report.sma_long);
        assert_eq!(
            buy_report.action,
            Some(CryptoOrderPlan {
                side: OrderSide::Buy,
                amount_usd: 25.0,
                size: OrderSize::Notional(25.0),
            })
        );

        // Already holding when SMA12 > SMA48 -> Hold
        let hold_report =
            evaluate_crypto_sma(&rising, 12, 48, 25.0, "0.0005", 25.0, 100.0).unwrap();
        assert_eq!(hold_report.signal, CryptoSignal::Hold);
        assert!(hold_report.action.is_none());

        // Falling prices: SMA12 < SMA48 when holding -> Sell
        let falling: Vec<f64> = (1..=60).map(|i| 200.0 - i as f64).collect();
        let sell_report =
            evaluate_crypto_sma(&falling, 12, 48, 20.0, "0.0004", 25.0, 100.0).unwrap();
        assert_eq!(sell_report.signal, CryptoSignal::Sell);
        assert!(sell_report.sma_short < sell_report.sma_long);
        assert_eq!(
            sell_report.action,
            Some(CryptoOrderPlan {
                side: OrderSide::Sell,
                amount_usd: 20.0,
                size: OrderSize::Qty("0.0004".into()),
            })
        );

        // Falling prices when flat -> Hold
        let flat_bear = evaluate_crypto_sma(&falling, 12, 48, 0.0, "0", 25.0, 100.0).unwrap();
        assert_eq!(flat_bear.signal, CryptoSignal::Hold);
        assert!(flat_bear.action.is_none());
    }

    #[test]
    fn crypto_sma_rejects_short_history_or_bad_prices() {
        let too_short = vec![100.0; 20];
        assert!(evaluate_crypto_sma(&too_short, 12, 48, 0.0, "0", 25.0, 100.0).is_err());

        let mut bad = vec![100.0; 50];
        bad[45] = f64::NAN;
        assert!(evaluate_crypto_sma(&bad, 12, 48, 0.0, "0", 25.0, 100.0).is_err());
    }
}
