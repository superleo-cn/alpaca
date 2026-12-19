use crate::{
    config::{Config, DATA, PAPER},
    strategy,
};
use anyhow::{Result, ensure};
use chrono::{DateTime, FixedOffset};
use reqwest::{
    Client, StatusCode,
    header::{HeaderMap, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::json;
use std::{collections::HashMap, time::Duration};

#[derive(Deserialize)]
pub struct Account {
    pub equity: String,
    pub last_equity: String,
    pub cash: String,
    pub trading_blocked: bool,
    pub status: String,
}
#[derive(Deserialize)]
pub struct Clock {
    pub is_open: bool,
    pub timestamp: DateTime<FixedOffset>,
}
#[derive(Deserialize)]
pub struct Position {
    pub symbol: String,
}
#[derive(Deserialize)]
pub struct Bar {
    pub c: f64,
    pub t: DateTime<FixedOffset>,
}
#[derive(Deserialize)]
pub struct Bars {
    pub bars: HashMap<String, Bar>,
}
pub struct Alpaca {
    http: Client,
    cfg: Config,
}
impl Alpaca {
    pub fn new(cfg: Config) -> Result<Self> {
        let mut headers = HeaderMap::new();
        for (name, v) in [
            ("apca-api-key-id", &cfg.key),
            ("apca-api-secret-key", &cfg.secret),
        ] {
            let mut h = HeaderValue::from_str(v)?;
            h.set_sensitive(true);
            headers.insert(name, h);
        }
        Ok(Self {
            http: Client::builder()
                .default_headers(headers)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()?,
            cfg,
        })
    }
    async fn get<T: DeserializeOwned>(&self, url: String) -> Result<T> {
        Ok(self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    pub async fn get_account(&self) -> Result<Account> {
        self.get(format!("{PAPER}/v2/account")).await
    }
    pub async fn get_clock(&self) -> Result<Clock> {
        self.get(format!("{PAPER}/v2/clock")).await
    }
    pub async fn list_positions(&self) -> Result<Vec<Position>> {
        self.get(format!("{PAPER}/v2/positions")).await
    }
    pub async fn get_latest_bars(&self) -> Result<Bars> {
        self.get(format!(
            "{DATA}/v2/stocks/bars/latest?symbols=SGOV,SPY&feed=iex"
        ))
        .await
    }

    // One fixed SGOV candidate per market date. Never retry a POST blindly.
    pub async fn submit_order(&self, a: &Account, c: &Clock) -> Result<()> {
        let id = format!("starter-sgov-{}", c.timestamp.date_naive());
        let allowed = strategy::risk(a, c.is_open, 10., self.cfg.max, self.cfg.loss)?;
        tracing::info!(%id,allowed,dry_run=self.cfg.dry,"SGOV $10 candidate");
        if self.cfg.dry || !allowed {
            return Ok(());
        }
        let lookup = self
            .http
            .get(format!("{PAPER}/v2/orders:by_client_order_id"))
            .query(&[("client_order_id", &id)])
            .send()
            .await?;
        if lookup.status().is_success() {
            tracing::info!(%id,"already submitted");
            return Ok(());
        }
        ensure!(
            lookup.status() == StatusCode::NOT_FOUND,
            "lookup failed {}",
            lookup.status()
        );
        let response=self.http.post(format!("{PAPER}/v2/orders")).json(&json!({"symbol":"SGOV","notional":"10.00","side":"buy","type":"market","time_in_force":"day","client_order_id":id})).send().await?;
        ensure!(
            response.status().is_success(),
            "order failed {}",
            response.status()
        );
        tracing::info!(%id,"paper order accepted");
        Ok(())
    }
}
