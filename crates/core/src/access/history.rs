//! Completed requests of authenticated clients. Metadata only: the same record
//! as the live diagnostics, sealed like every other row. Failures are kept,
//! everything else is trimmed to a configurable number of newest rows.
use super::*;
use rusqlite::Transaction;

const LIMIT_SLOT: &str = "request_log_limit";
pub const DEFAULT_LIMIT: usize = 5000;
pub const LIMITS: std::ops::RangeInclusive<usize> = 100..=20_000;
/// One page view never decodes more rows than this.
pub const SCAN: usize = 30_000;
// A disk that stays unavailable must not turn the queue into a leak.
const QUEUE: usize = 4096;

pub(super) struct Log {
    pending: Mutex<Vec<Arc<RequestRecord>>>,
    limit: std::sync::atomic::AtomicUsize,
}

/// Bounds are inclusive minutes, as shown by the browser's time fields.
#[derive(Default, Clone, Copy)]
pub struct Period {
    pub from: Option<u64>,
    pub until: Option<u64>,
}

#[derive(Default)]
pub struct History {
    /// Newest first.
    pub records: Vec<RequestRecord>,
    pub total: u64,
    pub failed: u64,
    /// More rows match the period than a single view decodes.
    pub truncated: bool,
}

fn aad(started: u64, failed: bool) -> String {
    format!("apirouter-request-log-v1/{started}/{}", failed as u8)
}

fn is_failure(r: &RequestRecord) -> bool {
    matches!(r.outcome, Outcome::Failed | Outcome::Interrupted)
}

impl Log {
    pub(super) fn open(store: &Store, db: &rusqlite::Connection) -> Result<Self> {
        let saved: Option<usize> = crate::cpa::read_slot(store, db, LIMIT_SLOT)?;
        Ok(Self {
            pending: Mutex::default(),
            limit: saved
                .filter(|n| LIMITS.contains(n))
                .unwrap_or(DEFAULT_LIMIT)
                .into(),
        })
    }
    pub(super) fn take(&self) -> Vec<Arc<RequestRecord>> {
        std::mem::take(&mut self.pending.lock().unwrap())
    }
    pub(super) fn restore(&self, mut batch: Vec<Arc<RequestRecord>>) {
        let mut pending = self.pending.lock().unwrap();
        batch.append(&mut pending);
        if batch.len() > QUEUE {
            batch.drain(..batch.len() - QUEUE);
        }
        *pending = batch;
    }
    fn trim(&self, tx: &Transaction<'_>, limit: usize) -> Result<()> {
        tx.execute(
            "DELETE FROM request_log WHERE failed=0 AND seq <= (SELECT seq FROM request_log WHERE failed=0 ORDER BY seq DESC LIMIT 1 OFFSET ?1)",
            [limit as i64],
        )?;
        Ok(())
    }
    pub(super) fn write(
        &self,
        store: &Store,
        tx: &Transaction<'_>,
        batch: &[Arc<RequestRecord>],
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut insert =
            tx.prepare("INSERT INTO request_log(started,failed,payload) VALUES (?1,?2,?3)")?;
        for r in batch {
            let failed = is_failure(r);
            let payload = store.seal_payload(&**r, aad(r.started_at, failed).as_bytes())?;
            insert.execute(params![r.started_at as i64, failed, payload])?;
        }
        self.trim(tx, self.limit.load(std::sync::atomic::Ordering::Relaxed))
    }
}

impl Access {
    pub(crate) fn remember(&self, record: Arc<RequestRecord>) {
        let mut pending = self.log.pending.lock().unwrap();
        if pending.len() >= QUEUE {
            pending.remove(0);
        }
        pending.push(record);
    }

    pub fn history_limit(&self) -> usize {
        self.log.limit.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Applies at once, a smaller limit removes the oldest rows right away.
    pub fn set_history_limit(&self, limit: usize) -> Result<()> {
        ensure!(
            LIMITS.contains(&limit),
            "保留条数请填写 {} 到 {}",
            LIMITS.start(),
            LIMITS.end()
        );
        let _guard = self.writer.lock().unwrap();
        let mut db = self.store.connect()?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::cpa::write_slot(&self.store, &tx, LIMIT_SLOT, &Some(limit))?;
        self.log.trim(&tx, limit)?;
        tx.commit()?;
        self.log
            .limit
            .store(limit, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    pub fn history(&self, period: Period, limit: usize) -> Result<History> {
        self.flush()?;
        self.store
            .read_history(&self.store.connect()?, period, limit)
    }

    /// Saved calls page by page, newest first, or only the failures among them.
    pub fn recall(&self, failures: bool, offset: usize, limit: usize) -> Result<History> {
        self.flush()?;
        self.store
            .read_rows(&self.store.connect()?, (0, i64::MAX), failures, offset, limit)
    }
}

impl Store {
    pub(super) fn read_history(
        &self,
        db: &rusqlite::Connection,
        period: Period,
        limit: usize,
    ) -> Result<History> {
        let bound = |minute: Option<u64>, default: i64| {
            minute.map_or(default, |m| m.saturating_mul(60).min(i64::MAX as u64) as i64)
        };
        let from = bound(period.from, 0);
        let until = bound(period.until.map(|m| m.saturating_add(1)), i64::MAX);
        self.read_rows(db, (from, until), false, 0, limit)
    }

    fn read_rows(
        &self,
        db: &rusqlite::Connection,
        (from, until): (i64, i64),
        failures: bool,
        offset: usize,
        limit: usize,
    ) -> Result<History> {
        let (total, failed) = db.query_row(
            "SELECT COUNT(*), COALESCE(SUM(failed),0) FROM request_log",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?;
        let limit = limit.min(SCAN);
        let mut query = db.prepare(
            "SELECT started,failed,payload FROM request_log WHERE started>=?1 AND started<?2 AND failed>=?3 ORDER BY seq DESC LIMIT ?4 OFFSET ?5",
        )?;
        let mut rows =
            query.query(params![from, until, failures, limit as i64 + 1, offset.min(i64::MAX as usize) as i64])?;
        let mut history = History {
            total,
            failed,
            ..Default::default()
        };
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            if seen == limit {
                history.truncated = true;
                break;
            }
            seen += 1;
            let (started, failed) = (row.get::<_, i64>(0)? as u64, row.get::<_, bool>(1)?);
            // A row from a newer format must not hide all the others.
            if let Ok(record) = self
                .open_payload(row.get(2)?, aad(started, failed).as_bytes())
            {
                history.records.push(record);
            }
        }
        Ok(history)
    }
}

#[cfg(test)]
mod checks {
    use super::*;

    #[test]
    fn failures_stay_reachable_behind_newer_calls() {
        let dir = std::env::temp_dir().join(format!("kurouter-recall-{}", random_id(8).unwrap()));
        let store = Arc::new(Store::open(&dir).unwrap());
        let access = Access::open(store).unwrap();
        for n in 0..200u64 {
            let record = serde_json::json!({
                "id": n.to_string(), "started_at": n, "protocol": "openai", "operation": "inference",
                "transport": "http", "local_estimate": false, "committed": false, "elapsed_ms": 1,
                "outcome": if n < 3 { "failed" } else { "success" }, "attempts": [],
                "cost": {"status": "unpriced"}, "usage": {},
            });
            access.remember(Arc::new(serde_json::from_value(record).unwrap()));
        }
        let bad = access.recall(true, 0, 2).unwrap();
        assert_eq!(bad.records.iter().map(|r| r.started_at).collect::<Vec<_>>(), [2, 1]);
        assert!(bad.truncated && bad.total == 200 && bad.failed == 3);
        let rest = access.recall(true, 2, 2).unwrap();
        assert!(rest.records.len() == 1 && !rest.truncated);
        assert_eq!(access.recall(false, 10, 1).unwrap().records[0].started_at, 189);
        drop(access);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
