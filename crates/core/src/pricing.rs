//! Local estimates from reported native usage; never a provider billing statement.
use crate::{Protocol, stats::TokenUsage};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub type ModelPrices = BTreeMap<String, ModelPrice>;
pub const RATE_SCALE: u64 = 1_000_000;
pub const MONEY_SCALE: f64 = 1_000_000_000_000.0;

#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Currency {
    #[default]
    Usd,
    Cny,
}
impl Currency {
    pub fn label(self) -> &'static str {
        match self {
            Self::Usd => "USD · 美元",
            Self::Cny => "CNY · 人民币",
        }
    }
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Usd => "$",
            Self::Cny => "¥",
        }
    }
}

/// Rates are millionths of currency per one million Tokens (six decimal places).
#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    #[serde(default)]
    pub currency: Currency,
    pub input: u64,
    pub output: u64,
    #[serde(default)]
    pub cache_read: Option<u64>,
    #[serde(default)]
    pub cache_write: Option<u64>,
}
impl ModelPrice {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            [
                Some(self.input),
                Some(self.output),
                self.cache_read,
                self.cache_write
            ]
            .into_iter()
            .flatten()
            .all(|rate| rate <= 1_000_000 * RATE_SCALE),
            "单价不能超过每百万 Token 1,000,000"
        );
        Ok(())
    }

    pub fn estimate(self, usage: TokenUsage, protocol: Protocol) -> Option<u128> {
        let (input, output) = (usage.input?, usage.output?);
        let read_rate = self.cache_read.unwrap_or(self.input);
        let write_rate = self.cache_write.unwrap_or(self.input);
        let read = match usage.cache_read {
            Some(n) => n,
            None if read_rate == self.input => 0,
            None => return None,
        };
        let write = if protocol == Protocol::Claude {
            match usage.cache_write {
                Some(n) => n,
                None if write_rate == self.input => 0,
                None => return None,
            }
        } else {
            0
        };
        // All native protocols are normalized to input INCLUDING cache reads/writes.
        let ordinary = input.checked_sub(read)?.checked_sub(write)?;
        Some(
            u128::from(ordinary) * u128::from(self.input)
                + u128::from(read) * u128::from(read_rate)
                + u128::from(write) * u128::from(write_rate)
                + u128::from(output) * u128::from(self.output),
        )
    }
}

pub fn parse_rate(text: &str) -> Result<u64> {
    let text = text.trim();
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    ensure!(
        !whole.is_empty()
            && whole.bytes().all(|c| c.is_ascii_digit())
            && fraction.len() <= 6
            && fraction.bytes().all(|c| c.is_ascii_digit()),
        "价格请填写非负数字，最多六位小数"
    );
    let whole: u64 = whole.parse().map_err(|_| anyhow::anyhow!("价格过大"))?;
    ensure!(whole <= 1_000_000, "单价不能超过每百万 Token 1,000,000");
    let fraction = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u64>()? * 10_u64.pow(6 - fraction.len() as u32)
    };
    let value = whole * RATE_SCALE + fraction;
    ensure!(
        value <= 1_000_000 * RATE_SCALE,
        "单价不能超过每百万 Token 1,000,000"
    );
    Ok(value)
}

pub fn format_rate(rate: u64) -> String {
    if rate % RATE_SCALE == 0 {
        return (rate / RATE_SCALE).to_string();
    }
    format!("{}.{:06}", rate / RATE_SCALE, rate % RATE_SCALE)
        .trim_end_matches('0')
        .into()
}

// An internally tagged enum buffers its fields and cannot hold a u128 there.
fn picos<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u128, D::Error> {
    u64::deserialize(d).map(u128::from)
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RequestCost {
    #[default]
    Unpriced,
    UnknownUsage,
    Estimated {
        currency: Currency,
        #[serde(deserialize_with = "picos")]
        amount_picos: u128,
    },
}
impl RequestCost {
    pub fn label(self) -> String {
        match self {
            Self::Unpriced => "未定价".into(),
            Self::UnknownUsage => "用量不完整".into(),
            Self::Estimated {
                currency,
                amount_picos,
            } => format_money(currency, amount_picos),
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct CostTotals {
    pub usd_picos: u128,
    pub cny_picos: u128,
    pub estimated: u64,
    pub unpriced: u64,
    pub unknown_usage: u64,
    pub usd_requests: u64,
    pub cny_requests: u64,
}
impl CostTotals {
    pub fn add(&mut self, cost: RequestCost) {
        match cost {
            RequestCost::Unpriced => self.unpriced = self.unpriced.saturating_add(1),
            RequestCost::UnknownUsage => self.unknown_usage = self.unknown_usage.saturating_add(1),
            RequestCost::Estimated {
                currency,
                amount_picos,
            } => {
                self.estimated = self.estimated.saturating_add(1);
                match currency {
                    Currency::Usd => {
                        self.usd_picos = self.usd_picos.saturating_add(amount_picos);
                        self.usd_requests = self.usd_requests.saturating_add(1);
                    }
                    Currency::Cny => {
                        self.cny_picos = self.cny_picos.saturating_add(amount_picos);
                        self.cny_requests = self.cny_requests.saturating_add(1);
                    }
                }
            }
        }
    }
    pub fn label(self) -> String {
        match (self.usd_requests > 0, self.cny_requests > 0) {
            (true, true) => format!(
                "{} · {}",
                format_money(Currency::Usd, self.usd_picos),
                format_money(Currency::Cny, self.cny_picos)
            ),
            (true, false) => format_money(Currency::Usd, self.usd_picos),
            (false, true) => format_money(Currency::Cny, self.cny_picos),
            _ => "—".into(),
        }
    }
    pub fn coverage(self) -> String {
        format!(
            "已估算 {} 条 · 未定价 {} 条 · 用量不完整 {} 条",
            self.estimated, self.unpriced, self.unknown_usage
        )
    }
}
fn format_money(currency: Currency, picos: u128) -> String {
    let amount = picos as f64 / MONEY_SCALE;
    if picos > 0 && picos < 1_000_000 {
        format!("{} {:.9}", currency.symbol(), amount)
    } else {
        format!("{} {:.6}", currency.symbol(), amount)
    }
}

#[cfg(test)]
mod checks {
    use super::*;
    use crate::{
        Store,
        stats::{InFlight, Stats},
    };
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    use tokio_util::sync::CancellationToken;

    fn price() -> ModelPrice {
        ModelPrice {
            currency: Currency::Usd,
            input: 2_000_000,
            output: 8_000_000,
            cache_read: Some(200_000),
            cache_write: Some(2_500_000),
        }
    }

    #[test]
    fn model_price_math_keeps_cache_and_unknown_usage_separate() {
        let usage = TokenUsage {
            input: Some(1000),
            output: Some(200),
            cache_read: Some(400),
            cache_write: Some(100),
        };
        assert_eq!(
            price().estimate(usage, Protocol::Claude),
            Some(2_930_000_000)
        );
        assert_eq!(
            price().estimate(usage, Protocol::Responses),
            Some(2_880_000_000)
        );
        assert_eq!(
            price().estimate(
                TokenUsage {
                    input: None,
                    ..usage
                },
                Protocol::Claude
            ),
            None
        );
        assert_eq!(
            price().estimate(
                TokenUsage {
                    cache_read: None,
                    ..usage
                },
                Protocol::Claude
            ),
            None
        );
        assert_eq!(
            price().estimate(
                TokenUsage {
                    cache_read: Some(2000),
                    ..usage
                },
                Protocol::Openai
            ),
            None
        );
        let ordinary = ModelPrice {
            cache_read: None,
            cache_write: None,
            ..price()
        };
        assert_eq!(
            ordinary.estimate(
                TokenUsage {
                    cache_read: None,
                    cache_write: None,
                    ..usage
                },
                Protocol::Openai
            ),
            Some(3_600_000_000)
        );
        assert_eq!(parse_rate(" 0.000001 ").unwrap(), 1);
        assert_eq!(format_rate(parse_rate("12.345600").unwrap()), "12.3456");
        for invalid in ["-1", "NaN", "inf", "1e2", "1.0000001", "1000000.000001", ""] {
            assert!(parse_rate(invalid).is_err());
        }
        let mut totals = CostTotals::default();
        totals.add(RequestCost::Estimated {
            currency: Currency::Usd,
            amount_picos: 2_930_000_000,
        });
        totals.add(RequestCost::Estimated {
            currency: Currency::Cny,
            amount_picos: 4_000_000_000,
        });
        totals.add(RequestCost::Unpriced);
        totals.add(RequestCost::UnknownUsage);
        assert_eq!(totals.usd_picos, 2_930_000_000);
        assert_eq!(totals.cny_picos, 4_000_000_000);
        assert_eq!(
            (totals.estimated, totals.unpriced, totals.unknown_usage),
            (2, 1, 1)
        );
    }

    #[tokio::test]
    async fn model_price_stats_freeze_prices_and_keep_totals_beyond_history() {
        let stats = Arc::new(Stats::default());
        let permits = Arc::new(Semaphore::new(1));
        stats.set_model_prices(ModelPrices::from([("route".into(), price())]));
        let mut request = InFlight::new(
            stats.clone(),
            permits.clone().acquire_owned().await.unwrap(),
            Protocol::Openai,
            "cost-request".into(),
            CancellationToken::new(),
        );
        request.metadata("configured-model", true);
        request.attempt("source", "route");
        let cumulative = serde_json::json!({"usage":{"input_tokens":1000,"output_tokens":200,
            "input_tokens_details":{"cached_tokens":400}}});
        request.observe_usage(Protocol::Responses, &cumulative);
        request.observe_usage(Protocol::Responses, &cumulative);
        let new = ModelPrice {
            currency: Currency::Cny,
            input: 4_000_000,
            output: 16_000_000,
            cache_read: Some(400_000),
            cache_write: None,
        };
        stats.set_model_prices(ModelPrices::from([("route".into(), new)]));
        request.finish(true);
        request.finish(true);
        drop(request);
        assert_eq!(stats.snapshot().costs.usd_picos, 2_880_000_000);
        assert_eq!(stats.snapshot().output_tokens, 200);
        for index in 0..65 {
            let mut request = InFlight::new(
                stats.clone(),
                permits.clone().acquire_owned().await.unwrap(),
                Protocol::Openai,
                format!("cost-{index}"),
                CancellationToken::new(),
            );
            request.attempt("source", "route");
            request.observe_usage(Protocol::Responses, &cumulative);
            request.finish(true);
            drop(request);
        }
        assert_eq!(stats.recent().len(), crate::stats::RECENT_LIMIT);
        let before = stats.snapshot().costs;
        assert_eq!(before.estimated, 66);
        assert_eq!(before.cny_picos, 65 * 5_760_000_000);
        stats.clear_recent();
        assert!(stats.recent().is_empty());
        assert_eq!(stats.snapshot().costs.estimated, before.estimated);
    }

    #[test]
    fn model_price_storage_survives_reopen_without_gateway_config_changes() {
        let directory = std::env::temp_dir().join(format!(
            "kurouter-price-{}",
            crate::config::random_id(8).unwrap()
        ));
        let store = Store::open(&directory).unwrap();
        let snapshot = store.load().unwrap();
        assert!(store.load_model_prices().unwrap().is_empty());
        let prices = ModelPrices::from([("route".into(), price())]);
        store.save_model_prices(&prices).unwrap();
        assert!(store.load_model_prices().unwrap() == prices);
        let saved = store.load().unwrap();
        assert!(saved.config == snapshot.config);
        assert_eq!(saved.revision, snapshot.revision);
        drop(store);
        let reopened = Store::open(&directory).unwrap();
        assert!(reopened.load_model_prices().unwrap() == prices);
        reopened.save_model_prices(&ModelPrices::default()).unwrap();
        assert!(reopened.load_model_prices().unwrap().is_empty());
        drop(reopened);
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
