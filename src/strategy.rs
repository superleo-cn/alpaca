use crate::alpaca::{Account, Alpaca};
use anyhow::{Context, Result, ensure};
pub fn risk(a: &Account, open: bool, amount: f64, max: f64, loss: f64) -> Result<bool> {
    let equity = a.equity.parse::<f64>()?;
    let previous = a.last_equity.parse::<f64>()?;
    let cash = a.cash.parse::<f64>()?;
    Ok([equity, previous, cash, amount, max, loss]
        .iter()
        .all(|n| n.is_finite() && *n > 0.)
        && open
        && !a.trading_blocked
        && a.status == "ACTIVE"
        && amount <= max
        && amount <= cash
        && previous - equity < loss)
}
pub async fn cycle(api: &Alpaca, check: bool) -> Result<()> {
    let (a, c, p) = tokio::try_join!(api.get_account(), api.get_clock(), api.list_positions())?;
    tracing::info!(status=%a.status,equity=%a.equity,market_open=c.is_open,positions=p.len());
    if check || !c.is_open {
        return Ok(());
    }
    let bars = api.get_latest_bars().await?;
    for symbol in ["SPY", "SGOV"] {
        let b = bars.bars.get(symbol).context("missing IEX bar")?;
        ensure!(
            b.c.is_finite() && b.c > 0. && (0..=300).contains(&(c.timestamp - b.t).num_seconds()),
            "invalid or stale {symbol} bar"
        );
        tracing::info!(symbol, close = b.c);
    }
    if !p.iter().any(|x| x.symbol == "SGOV") {
        api.submit_order(&a, &c).await?;
    }
    Ok(())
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
    #[test]
    fn limits() {
        let a = account();
        assert!(risk(&a, true, 10., 10., 5.).unwrap());
        assert!(!risk(&a, true, 10., 9., 5.).unwrap());
        assert!(!risk(&a, true, 11., 20., 5.).unwrap());
        assert!(!risk(&a, false, 10., 10., 5.).unwrap());
    }
    #[test]
    fn loss_and_invalid_data() {
        let mut a = account();
        for v in ["95", "90", "NaN"] {
            a.equity = v.into();
            assert!(!risk(&a, true, 10., 10., 5.).unwrap());
        }
    }
}
