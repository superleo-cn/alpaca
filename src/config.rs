use anyhow::{Context, Result, ensure};
use std::env;

pub const PAPER_HOST: &str = "paper-api.alpaca.markets";
pub const PAPER: &str = "https://paper-api.alpaca.markets";
pub const DATA: &str = "https://data.alpaca.markets";
pub const DEFAULT_EQUITY_TARGETS: &str = "SGOV:70,SPY:20,QQQ:10";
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
    pub equity_targets: Vec<TargetWeight>,
    pub enable_crypto: bool,
    pub crypto_symbol: String,
    pub crypto_sma_short: usize,
    pub crypto_sma_long: usize,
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

pub fn parse_equity_targets(raw: &str) -> Result<Vec<TargetWeight>> {
    let mut targets = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (sym, pct) = entry
            .split_once(':')
            .with_context(|| format!("invalid target weight entry: {entry}"))?;
        let symbol = sym.trim().to_ascii_uppercase();
        ensure!(!symbol.is_empty(), "empty target symbol");
        let weight_pct: f64 = pct
            .trim()
            .parse()
            .with_context(|| format!("invalid weight for {symbol}"))?;
        ensure!(
            weight_pct.is_finite() && weight_pct > 0.0 && weight_pct <= 100.0,
            "invalid weight {weight_pct} for {symbol}"
        );
        ensure!(
            !targets.iter().any(|t: &TargetWeight| t.symbol == symbol),
            "duplicate target symbol {symbol}"
        );
        targets.push(TargetWeight { symbol, weight_pct });
    }
    ensure!(!targets.is_empty(), "EQUITY_TARGETS must not be empty");
    let total: f64 = targets.iter().map(|t| t.weight_pct).sum();
    ensure!(
        (total - 100.0).abs() < 1e-4,
        "EQUITY_TARGETS weights must sum to 100.0, got {total:.4}"
    );
    Ok(targets)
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
        let c = Self {
            key: env::var("APCA_API_KEY_ID")?,
            secret: env::var("APCA_API_SECRET_KEY")?,
            base_url,
            data_url,
            dry: value("DRY_RUN", "true")?.parse()?,
            max: value("MAX_ORDER_USD", "25")?.parse()?,
            loss: value("MAX_DAILY_LOSS_USD", "50")?.parse()?,
            interval: value("POLL_INTERVAL_SECS", "900")?.parse()?,
            rebalance_threshold_pct: value("REBALANCE_THRESHOLD_PCT", "5.0")?.parse()?,
            equity_targets: parse_equity_targets(&value(
                "EQUITY_TARGETS",
                DEFAULT_EQUITY_TARGETS,
            )?)?,
            enable_crypto: value("ENABLE_CRYPTO", "true")?.parse()?,
            crypto_symbol: value("CRYPTO_SYMBOL", "BTC/USD")?
                .trim()
                .to_ascii_uppercase(),
            crypto_sma_short: value("CRYPTO_SMA_SHORT", "12")?.parse()?,
            crypto_sma_long: value("CRYPTO_SMA_LONG", "48")?.parse()?,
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
            !c.crypto_symbol.is_empty() && c.crypto_symbol.contains('/'),
            "CRYPTO_SYMBOL must look like BTC/USD"
        );
        ensure!(
            c.crypto_sma_short > 0 && c.crypto_sma_short < c.crypto_sma_long,
            "CRYPTO_SMA_SHORT must be > 0 and < CRYPTO_SMA_LONG"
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
    fn equity_targets_parse_and_validate() {
        let targets = parse_equity_targets(DEFAULT_EQUITY_TARGETS).unwrap();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].symbol, "SGOV");
        assert!((targets[0].weight_pct - 70.0).abs() < 1e-9);
        assert!(parse_equity_targets("SGOV:50,SPY:30").is_err());
        assert!(parse_equity_targets("SGOV:70,SGOV:30").is_err());
    }
}
