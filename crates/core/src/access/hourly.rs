//! The encrypted payload for an hour is a map of logical channels to counters.
//! It has no key, account, request, model or attempt dimension.
use super::{Access, RequestRecord, UsageRange};
use crate::{Provider, config::official_kind, oauth::AccountKind, stats::Outcome};
use anyhow::{Result, ensure};
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const BEIJING: u64 = 8 * 3600;
pub const CHATGPT: &str = "oauth:chatgpt";
pub const ANTIGRAVITY: &str = "oauth:antigravity";
pub const LOCAL: &str = "local";
pub const UNASSIGNED: &str = "unassigned";

/// Capture the logical site at dispatch. In particular a plugin's provider ID
/// embeds an account ID, while its runtime name is the logical site.
pub fn channel_key(provider: &Provider) -> String {
    match official_kind(provider) {
        Some(AccountKind::Chatgpt) => CHATGPT.into(),
        Some(AccountKind::Antigravity) => ANTIGRAVITY.into(),
        None if crate::plugins::is_plugin(provider) => format!("plugin:{}", provider.name),
        None => supplier_key(&provider.id),
    }
}

/// Only a stable channel handle. Resolve its current name on display.
pub fn supplier_key(id: &str) -> String {
    let hash = digest(&SHA256, id.as_bytes());
    let tag = u128::from_be_bytes(hash.as_ref()[..16].try_into().unwrap());
    format!("supplier:{tag:032x}")
}

#[derive(Default, Serialize, Deserialize)]
pub struct Counter {
    pub total: Option<u64>,
    pub complete: u64,
}

impl Counter {
    fn merge(&mut self, other: &Self) {
        if let Some(n) = other.total {
            self.total = Some(self.total.unwrap_or(0).saturating_add(n));
        }
        self.complete += other.complete;
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct ChannelUsage {
    pub requests: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub input: Counter,
    pub output: Counter,
    pub read: Counter,
    pub write: Counter,
    pub paired_read: u64,
    pub paired_input: u64,
    pub samples: u64,
}

impl ChannelUsage {
    fn delta(record: &RequestRecord) -> Self {
        let known = record.known_usage();
        let full = record.usage;
        let counter = |total, complete: Option<u64>| Counter {
            total,
            complete: u64::from(complete.is_some()),
        };
        // Same pairing rule as the recent summary. Partial clock rounds may
        // contribute known amounts, never a guessed numerator or denominator.
        let valid = full.cache_hit_rate().is_some();
        Self {
            requests: 1,
            succeeded: u64::from(record.outcome == Outcome::Success),
            failed: u64::from(matches!(record.outcome, Outcome::Failed | Outcome::Interrupted)),
            cancelled: u64::from(matches!(record.outcome, Outcome::Cancelled | Outcome::Stopped)),
            input: counter(known.input, full.input),
            output: counter(known.output, full.output),
            read: counter(known.cache_read, full.cache_read),
            write: counter(known.cache_write, full.cache_write),
            paired_read: if valid { full.cache_read.unwrap() } else { 0 },
            paired_input: if valid { full.input.unwrap() } else { 0 },
            samples: u64::from(valid),
        }
    }

    fn merge(&mut self, other: &Self) {
        self.requests += other.requests;
        self.succeeded += other.succeeded;
        self.failed += other.failed;
        self.cancelled += other.cancelled;
        self.input.merge(&other.input);
        self.output.merge(&other.output);
        self.read.merge(&other.read);
        self.write.merge(&other.write);
        self.paired_read = self.paired_read.saturating_add(other.paired_read);
        self.paired_input = self.paired_input.saturating_add(other.paired_input);
        self.samples += other.samples;
    }

    pub fn hit_rate(&self) -> Option<f64> {
        (self.paired_input > 0).then(|| self.paired_read as f64 / self.paired_input as f64)
    }
}

type Channels = BTreeMap<String, ChannelUsage>;
pub(super) type Hours = BTreeMap<u64, Channels>;

fn merge_channels(dst: &mut Channels, src: &Channels) {
    for (key, value) in src {
        dst.entry(key.clone()).or_default().merge(value);
    }
}

pub(super) fn restore(pending: &mut Hours, batch: Hours) {
    for (hour, channels) in batch {
        merge_channels(pending.entry(hour).or_default(), &channels);
    }
}

fn aad(hour: u64) -> String {
    format!("apirouter-usage-hour-v1/{hour}")
}

pub struct ChannelReport {
    /// Unix seconds of the first upgraded manager start. Never infer coverage
    /// from the oldest nonempty bucket, or from a previous day's ledger.
    pub since: u64,
    pub today: u64,
    pub current_hour: u64,
    pub by_hour: bool,
    pub channels: BTreeMap<String, ChannelUsage>,
    pub total: ChannelUsage,
    /// Local hour number, including when grouped at local midnight.
    pub points: Vec<(u64, ChannelUsage)>,
    /// For short, unfiltered windows only. Move the decoded buckets into the
    /// same read snapshot so a cross-midnight view never mixes transactions.
    pub short_hours: BTreeMap<u64, BTreeMap<String, ChannelUsage>>,
}

impl Access {
    pub(super) fn add_hour(
        &self,
        batch: &mut Hours,
        record: &RequestRecord,
        final_channel: Option<&str>,
    ) {
        if record.started_at < self.hourly_since {
            return;
        }
        let channel = if record.local_estimate {
            LOCAL
        } else if record.attempts.is_empty() {
            UNASSIGNED
        } else {
            final_channel.unwrap_or(UNASSIGNED)
        };
        let hour = (record.started_at + BEIJING) / 3600;
        batch.entry(hour).or_default().entry(channel.to_owned()).or_default()
            .merge(&ChannelUsage::delta(record));
    }

    pub(super) fn write_hours(&self, tx: &Transaction<'_>, batch: &Hours) -> Result<()> {
        for (hour, channels) in batch {
            let aad = aad(*hour);
            let prior = tx.query_row(
                "SELECT payload FROM usage_hourly WHERE hour=?1", [hour],
                |r| r.get::<_, Vec<u8>>(0),
            ).optional()?;
            let mut saved: Channels = match prior {
                Some(blob) => self.store.open_payload(blob, aad.as_bytes())?,
                None => BTreeMap::new(),
            };
            merge_channels(&mut saved, channels);
            let payload = self.store.seal_payload(&saved, aad.as_bytes())?;
            tx.execute(
                "INSERT INTO usage_hourly (hour,payload) VALUES (?1,?2)
                 ON CONFLICT(hour) DO UPDATE SET payload=excluded.payload",
                params![hour, payload],
            )?;
        }
        Ok(())
    }

    pub fn channel_report_in(
        &self,
        range: UsageRange,
        day: Option<u64>,
        selected: Option<&str>,
    ) -> Result<ChannelReport> {
        self.channel_report_window(range, day, None, selected)
    }

    /// Exact local hour buckets, inclusive. Restrict the SQL read itself so
    /// a cross-midnight result never includes either day's other hours.
    pub fn channel_report_window(
        &self,
        range: UsageRange,
        day: Option<u64>,
        hours: Option<std::ops::RangeInclusive<u64>>,
        selected: Option<&str>,
    ) -> Result<ChannelReport> {
        let db = self.store.connect()?;
        self.store.read_hours(&db, self.hourly_since, range, day, hours, selected)
    }
}

impl crate::Store {
    pub(super) fn read_hours(
        &self,
        db: &rusqlite::Connection,
        since: u64,
        range: UsageRange,
        day: Option<u64>,
        hours: Option<std::ops::RangeInclusive<u64>>,
        selected: Option<&str>,
    ) -> Result<ChannelReport> {
        if let Some(date) = day {
            ensure!((range.first..=range.last).contains(&date), "日期不在查询范围内");
        }
        let by_hour = day.is_some() || range.days() == 1 || hours.is_some();
        let first = day.unwrap_or(range.first) * 24;
        let last = (day.unwrap_or(range.last) * 24 + 23).min(range.current_hour);
        let (first, last, keep_hours) = if let Some(hours) = hours {
            let (from, to) = hours.into_inner();
            ensure!(first <= from && from <= to && to <= last && to - from < 24,
                "小时不在查询范围内");
            (from, to, from != to && selected.is_none())
        } else {
            (first, last, false)
        };
        let step = if by_hour { 1 } else { 24 };
        let mut report = ChannelReport {
            since,
            today: range.today(),
            current_hour: range.current_hour,
            by_hour,
            channels: BTreeMap::new(),
            short_hours: BTreeMap::new(),
            total: ChannelUsage::default(),
            points: (first..=last).step_by(step)
                .map(|h| (h, ChannelUsage::default())).collect(),
        };
        let mut stmt = db.prepare(
            "SELECT hour,payload FROM usage_hourly WHERE hour BETWEEN ?1 AND ?2 ORDER BY hour",
        )?;
        let mut rows = stmt.query([first, last])?;
        while let Some(row) = rows.next()? {
            let hour: u64 = row.get(0)?;
            let channels: Channels = self.open_payload(row.get(1)?, aad(hour).as_bytes())?;
            for (key, usage) in &channels {
                if selected.is_none_or(|s| s == key) {
                    report.total.merge(usage);
                    report.points[(hour - first) as usize / step].1.merge(usage);
                }
            }
            merge_channels(&mut report.channels, &channels);
            if keep_hours {
                report.short_hours.insert(hour, channels);
            }
        }
        Ok(report)
    }
}
