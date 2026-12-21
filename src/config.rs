use anyhow::{Context, Result, ensure};
use std::{collections::HashSet, env};

pub const PAPER_HOST: &str = "paper-api.alpaca.markets";
pub const PAPER: &str = "https://paper-api.alpaca.markets";
pub const DATA: &str = "https://data.alpaca.markets";
pub const DEFAULT_EQUITY_TARGETS: &str = "SPY:35,QQQ:25,SGOV:15";
pub const DEFAULT_CRYPTO_TARGETS: &str = "BTC/USD:15,ETH/USD:10";
pub const DEFAULT_MAX_ORDER_USD: &str = "15000";
pub const DEFAULT_MAX_DAILY_LOSS_USD: &str = "3000";
pub const DEFAULT_POLL_INTERVAL_SECS: &str = "300";
pub const DEFAULT_REBALANCE_THRESHOLD_PCT: &str = "2.0";
pub const DEFAULT_CRYPTO_BASE_ALLOCATION_PCT: &str = "60.0";
pub const DEFAULT_BUYING_POWER_BUFFER_PCT: &str = "0.5";
pub const DEFAULT_LARK_REPORT_INTERVAL_SECS: u64 = 28_800;

#[derive(Debug, Clone, PartialEq)]
pub struct TargetWeight {
    pub symbol: String,
    pub weight_pct: f64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub key: String,
    pub secret: String,
    pub base_url: String,
    pub data_url: String,
    pub dry: bool,
    pub max: f64,
    pub loss: f64,
    pub interval: u64,
    pub rebalance_threshold_pct: f64,
    pub buying_power_buffer_pct: f64,
    pub equity_targets: Vec<TargetWeight>,
    pub enable_crypto: bool,
    pub crypto_targets: Vec<TargetWeight>,
    pub crypto_sma_short: usize,
    pub crypto_sma_long: usize,
    pub crypto_base_allocation_pct: f64,
    pub lark_webhook_url: Option<String>,
    pub lark_report_interval_secs: u64,
}

fn value(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(default.into()),
        other => Ok(other?),
    }
}

pub fn validate_paper_urls(base_url: &str, data_url: &str) -> Result<(String, String)> {
    let base = base_url.trim().trim_end_matches('/').to_string();
    let data = data_url.trim().trim_end_matches('/').to_string();
    ensure!(
        base == PAPER && base.contains(PAPER_HOST) && data == DATA,
        "only official paper ({PAPER}) and data ({DATA}) endpoints allowed"
    );
    Ok((base, data))
}

pub fn parse_target_weights(
    raw: &str,
    label: &str,
    require_slash: bool,
) -> Result<Vec<TargetWeight>> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (sym, pct) = entry
            .split_once(':')
            .with_context(|| format!("invalid {label} entry: {entry}"))?;
        let symbol = sym.trim().to_ascii_uppercase();
        ensure!(!symbol.is_empty(), "empty symbol in {label}");
        if require_slash {
            ensure!(
                symbol.contains('/'),
                "{label} symbol must look like BTC/USD, got {symbol}"
            );
        }
        let weight_pct: f64 = pct
            .trim()
            .parse()
            .with_context(|| format!("invalid weight for {symbol} in {label}"))?;
        ensure!(
            weight_pct.is_finite() && weight_pct > 0.0 && weight_pct <= 100.0,
            "invalid weight {weight_pct} for {symbol} in {label}"
        );
        ensure!(
            seen.insert(symbol.clone()),
            "duplicate target symbol {symbol} in {label}"
        );
        targets.push(TargetWeight { symbol, weight_pct });
    }
    ensure!(!targets.is_empty(), "{label} must not be empty");
    let total: f64 = targets.iter().map(|t| t.weight_pct).sum();
    ensure!(
        total.is_finite() && total > 0.0 && total <= 100.0 + 1e-4,
        "{label} weights must be in (0, 100], got {total:.4}"
    );
    Ok(targets)
}

pub fn validate_allocation_totals(
    equity_targets: &[TargetWeight],
    crypto_targets: &[TargetWeight],
    enable_crypto: bool,
) -> Result<()> {
    let eq_total: f64 = equity_targets.iter().map(|t| t.weight_pct).sum();
    let crypto_total: f64 = if enable_crypto {
        crypto_targets.iter().map(|t| t.weight_pct).sum()
    } else {
        0.0
    };
    let combined = eq_total + crypto_total;
    ensure!(
        combined <= 100.0 + 1e-4,
        "EQUITY_TARGETS ({eq_total:.2}%) + CRYPTO_TARGETS ({crypto_total:.2}%) must not exceed 100.0%"
    );
    Ok(())
}

impl Config {
    pub fn load() -> Result<Self> {
        if std::path::Path::new(".env").try_exists()? {
            dotenvy::from_path(".env").map_err(|_| anyhow::anyhow!("invalid .env"))?;
        }
        let (base_url, data_url) = validate_paper_urls(
            &value("APCA_BASE_URL", PAPER)?,
            &value("APCA_DATA_URL", DATA)?,
        )?;
        let lark_raw = value("LARK_WEBHOOK_URL", "")?;
        let lark_trimmed = lark_raw.trim();
        let lark_webhook_url = if lark_trimmed.is_empty() {
            None
        } else {
            ensure!(
                lark_trimmed.starts_with("https://"),
                "LARK_WEBHOOK_URL must use https://"
            );
            Some(lark_trimmed.to_string())
        };
        let lark_interval_raw = value("LARK_REPORT_INTERVAL_SECS", "28800")?;
        let lark_report_interval_secs = if lark_interval_raw.trim().is_empty() {
            DEFAULT_LARK_REPORT_INTERVAL_SECS
        } else {
            lark_interval_raw.trim().parse()?
        };

        let equity_targets = parse_target_weights(
            &value("EQUITY_TARGETS", DEFAULT_EQUITY_TARGETS)?,
            "EQUITY_TARGETS",
            false,
        )?;
        let enable_crypto: bool = value("ENABLE_CRYPTO", "true")?.parse()?;
        let crypto_targets = if enable_crypto {
            parse_target_weights(
                &value("CRYPTO_TARGETS", DEFAULT_CRYPTO_TARGETS)?,
                "CRYPTO_TARGETS",
                true,
            )?
        } else {
            Vec::new()
        };
        validate_allocation_totals(&equity_targets, &crypto_targets, enable_crypto)?;

        let c = Self {
            key: env::var("APCA_API_KEY_ID")?,
            secret: env::var("APCA_API_SECRET_KEY")?,
            base_url,
            data_url,
            dry: value("DRY_RUN", "true")?.parse()?,
            max: value("MAX_ORDER_USD", DEFAULT_MAX_ORDER_USD)?.parse()?,
            loss: value("MAX_DAILY_LOSS_USD", DEFAULT_MAX_DAILY_LOSS_USD)?.parse()?,
            interval: value("POLL_INTERVAL_SECS", DEFAULT_POLL_INTERVAL_SECS)?.parse()?,
            rebalance_threshold_pct: value(
                "REBALANCE_THRESHOLD_PCT",
                DEFAULT_REBALANCE_THRESHOLD_PCT,
            )?
            .parse()?,
            buying_power_buffer_pct: value(
                "BUYING_POWER_BUFFER_PCT",
                DEFAULT_BUYING_POWER_BUFFER_PCT,
            )?
            .parse()?,
            equity_targets,
            enable_crypto,
            crypto_targets,
            crypto_sma_short: value("CRYPTO_SMA_SHORT", "12")?.parse()?,
            crypto_sma_long: value("CRYPTO_SMA_LONG", "48")?.parse()?,
            crypto_base_allocation_pct: value(
                "CRYPTO_BASE_ALLOCATION_PCT",
                DEFAULT_CRYPTO_BASE_ALLOCATION_PCT,
            )?
            .parse()?,
            lark_webhook_url,
            lark_report_interval_secs,
        };
        ensure!(
            !c.key.trim().is_empty() && !c.secret.trim().is_empty(),
            "missing Paper keys"
        );
        ensure!(
            [c.max, c.loss].iter().all(|v| v.is_finite() && *v > 0.)
                && (60..=86400).contains(&c.interval),
            "invalid risk limits or interval"
        );
        ensure!(
            c.rebalance_threshold_pct.is_finite()
                && c.rebalance_threshold_pct > 0.0
                && c.rebalance_threshold_pct <= 100.0,
            "invalid REBALANCE_THRESHOLD_PCT"
        );
        ensure!(
            c.buying_power_buffer_pct.is_finite()
                && (0.0..=20.0).contains(&c.buying_power_buffer_pct),
            "invalid BUYING_POWER_BUFFER_PCT"
        );
        ensure!(
            c.crypto_sma_short > 0 && c.crypto_sma_short < c.crypto_sma_long,
            "CRYPTO_SMA_SHORT must be > 0 and < CRYPTO_SMA_LONG"
        );
        ensure!(
            c.crypto_base_allocation_pct.is_finite()
                && (0.0..=100.0).contains(&c.crypto_base_allocation_pct),
            "CRYPTO_BASE_ALLOCATION_PCT must be between 0 and 100"
        );
        ensure!(
            (60..=604_800).contains(&c.lark_report_interval_secs),
            "LARK_REPORT_INTERVAL_SECS must be between 60 and 604800"
        );
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paper_url_guard_rejects_live_and_custom_hosts() {
        assert!(validate_paper_urls(PAPER, DATA).is_ok());
        assert!(validate_paper_urls("https://paper-api.alpaca.markets/", DATA).is_ok());
        assert!(validate_paper_urls("https://api.alpaca.markets", DATA).is_err());
        assert!(
            validate_paper_urls("https://evil.example/paper-api.alpaca.markets", DATA).is_err()
        );
        assert!(validate_paper_urls(PAPER, "https://evil.example").is_err());
    }

    #[test]
    fn equity_and_crypto_targets_parse_and_validate() {
        let eq = parse_target_weights(DEFAULT_EQUITY_TARGETS, "EQUITY_TARGETS", false).unwrap();
        assert_eq!(eq.len(), 3);
        assert_eq!(eq[0].symbol, "SPY");
        assert!((eq[0].weight_pct - 35.0).abs() < 1e-9);
        assert_eq!(eq[1].symbol, "QQQ");
        assert!((eq[1].weight_pct - 25.0).abs() < 1e-9);
        assert_eq!(eq[2].symbol, "SGOV");
        assert!((eq[2].weight_pct - 15.0).abs() < 1e-9);

        let cr = parse_target_weights(DEFAULT_CRYPTO_TARGETS, "CRYPTO_TARGETS", true).unwrap();
        assert_eq!(cr.len(), 2);
        assert_eq!(cr[0].symbol, "BTC/USD");
        assert!((cr[0].weight_pct - 15.0).abs() < 1e-9);
        assert_eq!(cr[1].symbol, "ETH/USD");
        assert!((cr[1].weight_pct - 10.0).abs() < 1e-9);

        assert!(validate_allocation_totals(&eq, &cr, true).is_ok());

        let total: f64 = eq.iter().chain(cr.iter()).map(|t| t.weight_pct).sum();
        assert!((total - 100.0).abs() < 1e-9);

        // Over 100% combined must fail
        let overweight_eq =
            parse_target_weights("SGOV:70,SPY:20,QQQ:10", "EQUITY_TARGETS", false).unwrap();
        assert!(validate_allocation_totals(&overweight_eq, &cr, true).is_err());
        assert!(validate_allocation_totals(&overweight_eq, &cr, false).is_ok());

        // Duplicates and invalid formats fail
        assert!(parse_target_weights("SPY:60,SPY:40", "EQUITY_TARGETS", false).is_err());
        assert!(parse_target_weights("BTCUSD:15", "CRYPTO_TARGETS", true).is_err());
        assert!(parse_target_weights("SPY:60,QQQ:50", "EQUITY_TARGETS", false).is_err());
    }
}
