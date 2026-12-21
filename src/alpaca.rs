use crate::config::Config;
use anyhow::{Result, ensure};
use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, SecondsFormat, Utc};
use reqwest::{
    Client, StatusCode,
    header::{HeaderMap, HeaderValue},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::{collections::HashMap, time::Duration};

#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    pub equity: String,
    pub last_equity: String,
    pub cash: String,
    #[serde(default)]
    pub buying_power: Option<String>,
    #[serde(default)]
    pub non_marginable_buying_power: Option<String>,
    pub trading_blocked: bool,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Clock {
    pub is_open: bool,
    pub timestamp: DateTime<FixedOffset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Position {
    pub symbol: String,
    pub qty: String,
    pub market_value: String,
    #[serde(default)]
    pub current_price: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Order {
    pub symbol: String,
    pub side: String,
    #[serde(rename = "type", default)]
    pub order_type: String,
    #[serde(default)]
    pub qty: Option<String>,
    #[serde(default)]
    pub notional: Option<String>,
    #[serde(default)]
    pub filled_qty: Option<String>,
    #[serde(default)]
    pub filled_avg_price: Option<String>,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Bar {
    pub c: f64,
    pub t: DateTime<FixedOffset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LatestBars {
    pub bars: HashMap<String, Bar>,
}

#[derive(Debug, Clone, Deserialize)]
struct CryptoBarsResponse {
    bars: HashMap<String, Vec<Bar>>,
    next_page_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "buy",
            Self::Sell => "sell",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OrderSize {
    Notional(f64),
    Qty(String),
}

#[derive(Debug, Clone)]
pub struct PaperOrder {
    pub symbol: String,
    pub side: OrderSide,
    pub size: OrderSize,
    pub time_in_force: &'static str,
    pub client_order_id: String,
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

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    async fn get<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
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
        self.get(&format!("{}/v2/account", self.cfg.base_url)).await
    }

    pub async fn get_clock(&self) -> Result<Clock> {
        self.get(&format!("{}/v2/clock", self.cfg.base_url)).await
    }

    pub async fn list_positions(&self) -> Result<Vec<Position>> {
        self.get(&format!("{}/v2/positions", self.cfg.base_url))
            .await
    }

    pub async fn list_orders(&self, limit: usize) -> Result<Vec<Order>> {
        let resp = self
            .http
            .get(format!("{}/v2/orders", self.cfg.base_url))
            .query(&[("status", "all"), ("limit", &limit.to_string())])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    pub async fn list_open_orders(&self) -> Result<Vec<Order>> {
        let resp = self
            .http
            .get(format!("{}/v2/orders", self.cfg.base_url))
            .query(&[("status", "open"), ("limit", "100")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    pub async fn get_latest_stock_bars(&self, symbols: &[String]) -> Result<LatestBars> {
        let joined = symbols.join(",");
        let resp = self
            .http
            .get(format!("{}/v2/stocks/bars/latest", self.cfg.data_url))
            .query(&[("symbols", joined.as_str()), ("feed", "iex")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(resp)
    }

    pub async fn get_crypto_bars(&self, symbol: &str, hours_back: i64) -> Result<Vec<Bar>> {
        let start = (Utc::now() - ChronoDuration::hours(hours_back))
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        let mut all_bars = Vec::new();
        let mut page_token: Option<String> = None;

        for _ in 0..5 {
            let mut req = self
                .http
                .get(format!("{}/v1beta3/crypto/us/bars", self.cfg.data_url))
                .query(&[
                    ("symbols", symbol),
                    ("timeframe", "1Hour"),
                    ("start", start.as_str()),
                    ("limit", "200"),
                ]);
            if let Some(ref token) = page_token {
                req = req.query(&[("page_token", token.as_str())]);
            }
            let mut resp: CryptoBarsResponse = req.send().await?.error_for_status()?.json().await?;
            if let Some(mut chunk) = resp.bars.remove(symbol) {
                all_bars.append(&mut chunk);
            }
            match resp.next_page_token {
                Some(next) if !next.is_empty() => page_token = Some(next),
                _ => break,
            }
        }

        all_bars.sort_by_key(|b| b.t);
        all_bars.dedup_by_key(|b| b.t);
        ensure!(
            !all_bars.is_empty(),
            "no crypto hourly bars returned for {symbol}"
        );
        Ok(all_bars)
    }

    // Idempotent paper order submission via client_order_id lookup. Never retry POST blindly.
    // Returns true when a new paper order is accepted, false if it was already submitted.
    pub async fn submit_order(&self, order: &PaperOrder) -> Result<bool> {
        let lookup = self
            .http
            .get(format!(
                "{}/v2/orders:by_client_order_id",
                self.cfg.base_url
            ))
            .query(&[("client_order_id", &order.client_order_id)])
            .send()
            .await?;
        if lookup.status().is_success() {
            tracing::info!(
                client_order_id = %order.client_order_id,
                symbol = %order.symbol,
                "order already submitted"
            );
            return Ok(false);
        }
        ensure!(
            lookup.status() == StatusCode::NOT_FOUND,
            "order lookup failed {}: {}",
            order.client_order_id,
            lookup.status()
        );

        let mut payload = Map::new();
        payload.insert("symbol".into(), Value::String(order.symbol.clone()));
        payload.insert("side".into(), Value::String(order.side.as_str().into()));
        payload.insert("type".into(), Value::String("market".into()));
        payload.insert(
            "time_in_force".into(),
            Value::String(order.time_in_force.into()),
        );
        payload.insert(
            "client_order_id".into(),
            Value::String(order.client_order_id.clone()),
        );
        match &order.size {
            OrderSize::Notional(usd) => {
                ensure!(
                    usd.is_finite() && *usd >= 1.0,
                    "invalid notional amount {usd}"
                );
                payload.insert("notional".into(), Value::String(format!("{usd:.2}")));
            }
            OrderSize::Qty(qty) => {
                ensure!(!qty.trim().is_empty(), "empty qty");
                payload.insert("qty".into(), Value::String(qty.clone()));
            }
        }

        let response = self
            .http
            .post(format!("{}/v2/orders", self.cfg.base_url))
            .json(&Value::Object(payload))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body = response
                .text()
                .await
                .unwrap_or_else(|_| "<unreadable body>".into());
            anyhow::bail!("order failed {status}: {body}");
        }
        tracing::info!(
            client_order_id = %order.client_order_id,
            symbol = %order.symbol,
            side = order.side.as_str(),
            "paper order accepted"
        );
        Ok(true)
    }
}

pub fn normalize_symbol(symbol: &str) -> String {
    symbol.replace('/', "").to_ascii_uppercase()
}
