use anyhow::{Result, ensure};
use std::env;

pub const PAPER: &str = "https://paper-api.alpaca.markets";
pub const DATA: &str = "https://data.alpaca.markets";
pub struct Config {
    pub key: String,
    pub secret: String,
    pub dry: bool,
    pub max: f64,
    pub loss: f64,
    pub interval: u64,
}
fn value(name: &str, default: &str) -> Result<String> {
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(default.into()),
        other => Ok(other?),
    }
}
impl Config {
    pub fn load() -> Result<Self> {
        if std::path::Path::new(".env").try_exists()? {
            dotenvy::from_path(".env").map_err(|_| anyhow::anyhow!("invalid .env"))?;
        }
        ensure!(
            value("APCA_BASE_URL", PAPER)? == PAPER && value("APCA_DATA_URL", DATA)? == DATA,
            "only official paper and data endpoints allowed"
        );
        let c = Self {
            key: env::var("APCA_API_KEY_ID")?,
            secret: env::var("APCA_API_SECRET_KEY")?,
            dry: value("DRY_RUN", "true")?.parse()?,
            max: value("MAX_ORDER_USD", "25")?.parse()?,
            loss: value("MAX_DAILY_LOSS_USD", "50")?.parse()?,
            interval: value("POLL_INTERVAL_SECS", "900")?.parse()?,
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
        Ok(c)
    }
}
