use crate::{
    alpaca::{Account, Clock, Order, Position},
    config::TargetWeight,
    strategy::SmaSignalReport,
};
use anyhow::{Context, Result, bail};
use chrono::{FixedOffset, Utc};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardLevel {
    Summary,
    OrderAccepted,
    Alert,
}

impl CardLevel {
    pub fn template(self) -> &'static str {
        match self {
            Self::Summary => "blue",
            Self::OrderAccepted => "green",
            Self::Alert => "red",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LarkReport<'a> {
    pub title: &'a str,
    pub level: CardLevel,
    pub dry_run: bool,
    pub equity_targets: &'a [TargetWeight],
    pub crypto_targets: &'a [TargetWeight],
    pub sma_short_period: usize,
    pub sma_long_period: usize,
    pub crypto_base_allocation_pct: f64,
    pub account: Option<&'a Account>,
    pub clock: Option<&'a Clock>,
    pub positions: &'a [Position],
    pub orders: &'a [Order],
    pub crypto_reports: &'a [SmaSignalReport],
    pub event_note: Option<&'a str>,
}

pub struct LarkClient {
    http: Client,
    webhook_url: Option<String>,
}

impl LarkClient {
    pub fn new(webhook_url: Option<String>) -> Result<Self> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self { http, webhook_url })
    }

    pub fn is_enabled(&self) -> bool {
        self.webhook_url.is_some()
    }

    pub async fn send_report(&self, report: &LarkReport<'_>) -> Result<()> {
        let url = self
            .webhook_url
            .as_deref()
            .context("LARK_WEBHOOK_URL is not configured")?;
        let payload = build_card_payload(report);
        let resp = self
            .http
            .post(url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("lark webhook request failed: {}", e.without_url()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .unwrap_or_else(|_| "<unreadable response body>".to_string());
        parse_lark_response(status, &body)
    }
}

pub fn parse_lark_response(status: StatusCode, body: &str) -> Result<()> {
    if !status.is_success() {
        bail!("lark webhook HTTP {status}: {body}");
    }
    let val: Value = serde_json::from_str(body)
        .with_context(|| format!("invalid JSON from lark webhook: {body}"))?;
    if let Some(code) = val.get("code").and_then(Value::as_i64) {
        if code == 0 {
            return Ok(());
        }
        let msg = val
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("lark webhook rejected card: code={code}, msg={msg}");
    }
    if let Some(code) = val.get("StatusCode").and_then(Value::as_i64) {
        if code == 0 {
            return Ok(());
        }
        let msg = val
            .get("StatusMessage")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("lark webhook rejected card: StatusCode={code}, StatusMessage={msg}");
    }
    bail!("unexpected lark webhook response: {body}");
}

fn format_money(raw: &str) -> String {
    match raw.trim().parse::<f64>() {
        Ok(v) if v.is_finite() => format!("${v:.2}"),
        _ => raw.to_string(),
    }
}

fn format_qty(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "-".to_string();
    }
    if let Ok(v) = trimmed.parse::<f64>()
        && v.is_finite()
    {
        if (v - v.round()).abs() < 1e-8 && v.abs() < 1e12 {
            return format!("{}", v.round() as i64);
        }
        let s = format!("{v:.6}");
        return s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    trimmed.to_string()
}

fn format_targets(targets: &[TargetWeight]) -> String {
    if targets.is_empty() {
        return "无".to_string();
    }
    targets
        .iter()
        .map(|t| format!("{} {:.0}%", t.symbol, t.weight_pct))
        .collect::<Vec<_>>()
        .join(" / ")
}

fn build_kpi_column(label: &str, value: &str) -> Value {
    json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "vertical_align": "top",
        "elements": [
            {
                "tag": "markdown",
                "content": format!("**{label}**\n{value}")
            }
        ]
    })
}

pub fn build_card_payload(report: &LarkReport<'_>) -> Value {
    let cst = FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset");
    let now_cst = Utc::now().with_timezone(&cst);
    let subtitle = format!(
        "{} | mybot-vm | Alpaca Paper",
        now_cst.format("%Y-%m-%d %H:%M:%S UTC+8")
    );

    let equity_str = report
        .account
        .map(|a| format_money(&a.equity))
        .unwrap_or_else(|| "-".to_string());
    let cash_str = report
        .account
        .map(|a| format_money(&a.cash))
        .unwrap_or_else(|| "-".to_string());
    let pos_count_str = if report.account.is_some() {
        format!("{}", report.positions.len())
    } else {
        "-".to_string()
    };
    let mode_str = {
        let dry_label = if report.dry_run {
            "DRY_RUN"
        } else {
            "PAPER LIVE"
        };
        let status = report
            .account
            .map(|a| {
                if a.trading_blocked {
                    "BLOCKED"
                } else {
                    a.status.as_str()
                }
            })
            .unwrap_or("ERROR");
        format!("{status} / {dry_label}")
    };

    let mut elements = Vec::new();

    if let Some(note) = report.event_note
        && !note.trim().is_empty()
    {
        let prefix = match report.level {
            CardLevel::Alert => "**异常详情**：",
            CardLevel::OrderAccepted => "**订单触发**：",
            CardLevel::Summary => "**事件说明**：",
        };
        elements.push(json!({
            "tag": "markdown",
            "content": format!("{prefix}{note}")
        }));
    }

    elements.push(json!({
        "tag": "column_set",
        "flex_mode": "bisect",
        "horizontal_spacing": "default",
        "columns": [
            build_kpi_column("账户净值 (Equity)", &equity_str),
            build_kpi_column("可用现金 (Cash)", &cash_str),
        ]
    }));

    elements.push(json!({
        "tag": "column_set",
        "flex_mode": "bisect",
        "horizontal_spacing": "default",
        "columns": [
            build_kpi_column("持仓数量", &pos_count_str),
            build_kpi_column("策略状态 / 模式", &mode_str),
        ]
    }));

    let equity_val = report
        .account
        .and_then(|a| a.equity.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);

    let mut rows = Vec::new();
    for p in report.positions {
        let price = p
            .current_price
            .as_deref()
            .map(format_money)
            .unwrap_or_else(|| "-".to_string());
        let mv_str = format_money(&p.market_value);
        let status_or_value = match (equity_val, p.market_value.parse::<f64>().ok()) {
            (Some(eq), Some(mv)) if mv.is_finite() => {
                format!("{mv_str} ({:.1}%)", (mv / eq) * 100.0)
            }
            _ => mv_str,
        };
        rows.push(json!({
            "symbol": p.symbol,
            "side_or_type": "HOLDING",
            "qty": format_qty(&p.qty),
            "price": price,
            "status_or_value": status_or_value,
        }));
    }

    for o in report.orders {
        let qty = o
            .filled_qty
            .as_deref()
            .filter(|q| q.parse::<f64>().map(|v| v > 0.0).unwrap_or(false))
            .map(format_qty)
            .or_else(|| o.qty.as_deref().map(format_qty))
            .or_else(|| o.notional.as_deref().map(format_money))
            .unwrap_or_else(|| "-".to_string());
        let price = o
            .filled_avg_price
            .as_deref()
            .map(format_money)
            .unwrap_or_else(|| {
                if o.order_type.is_empty() {
                    "MKT".to_string()
                } else {
                    o.order_type.to_ascii_uppercase()
                }
            });
        rows.push(json!({
            "symbol": o.symbol,
            "side_or_type": format!("ORDER {}", o.side.to_ascii_uppercase()),
            "qty": qty,
            "price": price,
            "status_or_value": o.status.to_ascii_uppercase(),
        }));
    }

    for sma in report.crypto_reports {
        rows.push(json!({
            "symbol": sma.symbol,
            "side_or_type": format!("SMA{}/{}", report.sma_short_period, report.sma_long_period),
            "qty": format!("{} ({:.0}%)", sma.signal.as_str(), sma.effective_target_pct),
            "price": format!("${:.2}", sma.price),
            "status_or_value": format!("{:.0} vs {:.0}", sma.sma_short, sma.sma_long),
        }));
    }

    if rows.is_empty() {
        rows.push(json!({
            "symbol": "-",
            "side_or_type": "NONE",
            "qty": "-",
            "price": "-",
            "status_or_value": "暂无持仓或近期订单",
        }));
    }

    elements.push(json!({
        "tag": "table",
        "page_size": 15,
        "row_height": "low",
        "header_style": {
            "background_style": "grey",
            "bold": true,
            "lines": 1
        },
        "columns": [
            {
                "name": "symbol",
                "display_name": "标的",
                "data_type": "text",
                "width": "auto",
                "horizontal_align": "left"
            },
            {
                "name": "side_or_type",
                "display_name": "类型/方向",
                "data_type": "text",
                "width": "auto",
                "horizontal_align": "left"
            },
            {
                "name": "qty",
                "display_name": "数量/信号",
                "data_type": "text",
                "width": "auto",
                "horizontal_align": "right"
            },
            {
                "name": "price",
                "display_name": "价格",
                "data_type": "text",
                "width": "auto",
                "horizontal_align": "right"
            },
            {
                "name": "status_or_value",
                "display_name": "市值/状态",
                "data_type": "text",
                "width": "auto",
                "horizontal_align": "right"
            }
        ],
        "rows": rows
    }));

    let market_status = match report.clock {
        Some(c) if c.is_open => "开市 (Open)",
        Some(_) => "休市 (Closed)",
        None => "未知 (Unavailable)",
    };
    let eq_summary = format_targets(report.equity_targets);
    let crypto_summary = if report.crypto_reports.is_empty() {
        format!(
            "目标 `{}` (底仓 {:.0}%) | 指标暂不可用或未启用",
            format_targets(report.crypto_targets),
            report.crypto_base_allocation_pct
        )
    } else {
        report
            .crypto_reports
            .iter()
            .map(|sma| {
                let regime = if sma.sma_short > sma.sma_long {
                    "趋势满配"
                } else {
                    "核心底仓"
                };
                format!(
                    "{} `${:.2}` | SMA{} `{:.2}` vs SMA{} `{:.2}` | {} 目标 `{:.0}%` (当前 `{:.1}%`, 满配 `{:.0}%`) | `{}`",
                    sma.symbol,
                    sma.price,
                    report.sma_short_period,
                    sma.sma_short,
                    report.sma_long_period,
                    sma.sma_long,
                    regime,
                    sma.effective_target_pct,
                    sma.current_pct,
                    sma.full_target_pct,
                    sma.signal.as_str()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    elements.push(json!({
        "tag": "markdown",
        "content": format!("**美股市场**：{market_status} | 目标：{eq_summary}\n**加密趋势**：\n{crypto_summary}")
    }));

    json!({
        "msg_type": "interactive",
        "card": {
            "schema": "2.0",
            "config": {
                "update_multi": true,
                "width_mode": "default"
            },
            "header": {
                "title": {
                    "tag": "plain_text",
                    "content": report.title
                },
                "subtitle": {
                    "tag": "plain_text",
                    "content": subtitle
                },
                "template": report.level.template(),
                "text_tag_list": [
                    {
                        "tag": "text_tag",
                        "text": {
                            "tag": "plain_text",
                            "content": "PAPER"
                        },
                        "color": "blue"
                    }
                ]
            },
            "body": {
                "elements": elements
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::CryptoSignal;

    fn sample_account() -> Account {
        Account {
            equity: "100250.50".into(),
            last_equity: "100000.00".into(),
            cash: "12500.75".into(),
            buying_power: Some("112500.75".into()),
            non_marginable_buying_power: Some("12500.75".into()),
            trading_blocked: false,
            status: "ACTIVE".into(),
        }
    }

    fn sample_clock() -> Clock {
        Clock {
            is_open: false,
            timestamp: chrono::DateTime::parse_from_rfc3339("2026-12-19T04:00:00Z").unwrap(),
        }
    }

    #[test]
    fn card_payload_uses_schema_2_and_root_table_for_multi_asset_and_crypto() {
        let account = sample_account();
        let clock = sample_clock();
        let eq_targets = vec![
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
        ];
        let cr_targets = vec![
            TargetWeight {
                symbol: "BTC/USD".into(),
                weight_pct: 15.0,
            },
            TargetWeight {
                symbol: "ETH/USD".into(),
                weight_pct: 10.0,
            },
        ];
        let positions = vec![
            Position {
                symbol: "SPY".into(),
                qty: "60".into(),
                market_value: "35000.00".into(),
                current_price: Some("583.33".into()),
            },
            Position {
                symbol: "QQQ".into(),
                qty: "50".into(),
                market_value: "25000.00".into(),
                current_price: Some("500.00".into()),
            },
            Position {
                symbol: "SGOV".into(),
                qty: "150".into(),
                market_value: "15000.00".into(),
                current_price: Some("100.00".into()),
            },
        ];
        let orders = vec![Order {
            symbol: "BTC/USD".into(),
            side: "buy".into(),
            order_type: "market".into(),
            qty: None,
            notional: Some("9000".into()),
            filled_qty: Some("0.197".into()),
            filled_avg_price: Some("45685.27".into()),
            status: "filled".into(),
        }];
        let crypto_reports = vec![
            SmaSignalReport {
                symbol: "BTC/USD".into(),
                price: 45534.55,
                sma_short: 45880.09,
                sma_long: 46565.01,
                full_target_pct: 15.0,
                effective_target_pct: 9.0,
                current_pct: 9.0,
                signal: CryptoSignal::Hold,
                action: None,
            },
            SmaSignalReport {
                symbol: "ETH/USD".into(),
                price: 2550.00,
                sma_short: 2580.00,
                sma_long: 2520.00,
                full_target_pct: 10.0,
                effective_target_pct: 10.0,
                current_pct: 10.0,
                signal: CryptoSignal::Hold,
                action: None,
            },
        ];
        let report = LarkReport {
            title: "Alpaca Paper 策略巡检报告",
            level: CardLevel::Summary,
            dry_run: false,
            equity_targets: &eq_targets,
            crypto_targets: &cr_targets,
            sma_short_period: 12,
            sma_long_period: 48,
            crypto_base_allocation_pct: 60.0,
            account: Some(&account),
            clock: Some(&clock),
            positions: &positions,
            orders: &orders,
            crypto_reports: &crypto_reports,
            event_note: None,
        };

        let payload = build_card_payload(&report);
        assert_eq!(payload["msg_type"], "interactive");
        assert_eq!(payload["card"]["schema"], "2.0");
        assert_eq!(payload["card"]["config"]["update_multi"], true);
        assert_eq!(payload["card"]["config"]["width_mode"], "default");
        assert_eq!(payload["card"]["header"]["template"], "blue");
        assert_eq!(
            payload["card"]["header"]["text_tag_list"][0]["text"]["content"],
            "PAPER"
        );

        let elements = payload["card"]["body"]["elements"]
            .as_array()
            .expect("body.elements must be array");
        let table = elements
            .iter()
            .find(|el| el["tag"] == "table")
            .expect("table must sit directly in body.elements");
        assert_eq!(table["header_style"]["background_style"], "grey");
        assert_eq!(table["header_style"]["bold"], true);

        let rows = table["rows"].as_array().expect("table rows");
        // 3 equity positions + 1 order + 2 crypto SMA rows = 6 rows
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0]["symbol"], "SPY");
        assert_eq!(rows[1]["symbol"], "QQQ");
        assert_eq!(rows[2]["symbol"], "SGOV");
        assert_eq!(rows[3]["side_or_type"], "ORDER BUY");
        assert_eq!(rows[4]["symbol"], "BTC/USD");
        assert_eq!(rows[4]["side_or_type"], "SMA12/48");
        assert_eq!(rows[5]["symbol"], "ETH/USD");
        assert_eq!(rows[5]["side_or_type"], "SMA12/48");
    }

    #[test]
    fn parse_lark_response_checks_code_and_status() {
        assert!(parse_lark_response(StatusCode::OK, r#"{"code":0,"msg":"success"}"#).is_ok());
        assert!(
            parse_lark_response(
                StatusCode::OK,
                r#"{"StatusCode":0,"StatusMessage":"success"}"#
            )
            .is_ok()
        );

        let err = parse_lark_response(
            StatusCode::OK,
            r#"{"code":200674,"msg":"invalid card schema"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("200674"));
        assert!(err.contains("invalid card schema"));

        let legacy_err = parse_lark_response(
            StatusCode::OK,
            r#"{"StatusCode":19024,"StatusMessage":"Key Words Not Found"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(legacy_err.contains("19024"));
        assert!(legacy_err.contains("Key Words Not Found"));

        assert!(
            parse_lark_response(StatusCode::BAD_REQUEST, r#"{"code":9499,"msg":"bad req"}"#)
                .is_err()
        );
    }
}
