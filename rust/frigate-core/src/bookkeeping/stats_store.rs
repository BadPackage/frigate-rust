//! Persists stats samples and their rolled-up averages in `stats.db`, separate
//! from the upstream-compatible `frigate.db` schema.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tier {
    period: i64,
    keep: i64,
}

pub const RAW: Tier = Tier {
    period: 15,
    keep: 1200,
};
const DAY: Tier = Tier {
    period: 300,
    keep: 86_400,
};
const WEEK: Tier = Tier {
    period: 1800,
    keep: 7 * 86_400,
};
const MONTH: Tier = Tier {
    period: 7200,
    keep: 30 * 86_400,
};
const TIERS: [Tier; 4] = [RAW, DAY, WEEK, MONTH];

impl Tier {
    pub fn from_range(range: &str) -> Option<Self> {
        match range {
            "day" => Some(DAY),
            "week" => Some(WEEK),
            "month" => Some(MONTH),
            _ => None,
        }
    }
}

pub struct StatsStore {
    conn: Mutex<Connection>,
}

impl StatsStore {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let store = Self::init(Connection::open(path)?)?;
        crate::ownership::chown_db_files(path);
        Ok(store)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS sample (
                 period INTEGER NOT NULL,
                 ts INTEGER NOT NULL,
                 data TEXT NOT NULL,
                 PRIMARY KEY (period, ts)
             );
             CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, data TEXT NOT NULL);",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn load(&self, tier: Tier, now: i64) -> rusqlite::Result<Vec<Value>> {
        let conn = self.conn.lock().unwrap();
        read_samples(&conn, tier.period, now - tier.keep, now + 1)
    }

    pub fn load_state(&self, key: &str) -> rusqlite::Result<Option<Value>> {
        let raw: Option<String> = self
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT data FROM state WHERE key = ?1", [key], |r| r.get(0))
            .optional()?;
        Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn save(
        &self,
        samples: &[(i64, Value)],
        state: (&str, &Value),
        now: i64,
    ) -> rusqlite::Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for (ts, sample) in samples {
            write_sample(&tx, RAW.period, *ts, sample)?;
        }
        for pair in TIERS.windows(2) {
            let (source, target) = (pair[0], pair[1]);
            let buckets: BTreeSet<i64> = samples
                .iter()
                .map(|(ts, _)| ts - ts.rem_euclid(target.period))
                .collect();
            for start in buckets {
                let rows = read_samples(&tx, source.period, start, start + target.period)?;
                if !rows.is_empty() {
                    let refs: Vec<&Value> = rows.iter().collect();
                    write_sample(&tx, target.period, start, &average("", &refs))?;
                }
            }
        }
        for tier in TIERS {
            tx.execute(
                "DELETE FROM sample WHERE period = ?1 AND ts < ?2",
                params![tier.period, now - tier.keep],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO state (key, data) VALUES (?1, ?2)",
            params![state.0, state.1.to_string()],
        )?;
        tx.commit()
    }
}

fn write_sample(conn: &Connection, period: i64, ts: i64, sample: &Value) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO sample (period, ts, data) VALUES (?1, ?2, ?3)")?
        .execute(params![period, ts, sample.to_string()])?;
    Ok(())
}

fn read_samples(
    conn: &Connection,
    period: i64,
    from: i64,
    until: i64,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare_cached(
        "SELECT data FROM sample WHERE period = ?1 AND ts >= ?2 AND ts < ?3 ORDER BY ts",
    )?;
    let rows = stmt.query_map(params![period, from, until], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = serde_json::from_str(&row?) {
            out.push(value);
        }
    }
    Ok(out)
}

/// Merge samples, oldest first: numbers (and numeric strings such as `"12.5%"`)
/// become their mean, and anything else keeps its latest value.
fn average(key: &str, values: &[&Value]) -> Value {
    let Some(last) = values.last().copied() else {
        return Value::Null;
    };
    if last.is_object() {
        let maps: Vec<&Map<String, Value>> = values.iter().filter_map(|v| v.as_object()).collect();
        let keys: BTreeSet<&String> = maps.iter().flat_map(|m| m.keys()).collect();
        return Value::Object(
            keys.into_iter()
                .map(|k| {
                    let present: Vec<&Value> = maps
                        .iter()
                        .filter_map(|m| m.get(k))
                        .filter(|v| !v.is_null())
                        .collect();
                    (k.clone(), average(k, &present))
                })
                .collect(),
        );
    }
    if key.ends_with("pid")
        || matches!(key, "last_updated" | "uptime" | "detection_start")
        || values.iter().all(|v| *v == last)
    {
        return last.clone();
    }
    if key.ends_with("_last_hour") {
        return json!(values.iter().filter_map(|v| v.as_u64()).max().unwrap_or(0));
    }
    let mean = |numbers: Vec<f64>| {
        let mean = numbers.iter().sum::<f64>() / numbers.len() as f64;
        (mean * 100.0).round() / 100.0
    };
    if last.is_number() {
        if values.iter().all(|v| v.is_i64() || v.is_u64()) {
            let sum: f64 = values.iter().filter_map(|v| v.as_f64()).sum();
            return json!((sum / values.len() as f64).round() as i64);
        }
        return json!(mean(values.iter().filter_map(|v| v.as_f64()).collect()));
    }
    if let Some(text) = last.as_str() {
        let suffix = if text.ends_with('%') { "%" } else { "" };
        let parse = |v: &str| v.trim_end_matches('%').trim().parse::<f64>().ok();
        if parse(text).is_some() {
            let numbers = values
                .iter()
                .filter_map(|v| v.as_str().and_then(parse))
                .collect();
            return json!(format!("{}{suffix}", mean(numbers)));
        }
    }
    last.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ts: i64, fps: f64) -> (i64, Value) {
        (
            ts,
            json!({"camera_fps": fps, "service": {"last_updated": ts}}),
        )
    }

    #[test]
    fn average_handles_each_value_kind() {
        let a = json!({"fps": 4.0, "gpu": "10.0%", "cpu": "1.0", "pid": 7, "stalls_last_hour": 3, "q": "good"});
        let b = json!({"fps": 6.0, "gpu": "20.0%", "cpu": "2.0", "pid": 9, "stalls_last_hour": 1, "q": "poor", "new": 1});
        assert_eq!(
            average("", &[&a, &b]),
            json!({"fps": 5.0, "gpu": "15%", "cpu": "1.5", "pid": 9, "stalls_last_hour": 3, "q": "poor", "new": 1})
        );
    }

    #[test]
    fn samples_survive_reopen_and_continue_the_same_bucket() {
        let path = std::env::temp_dir().join(format!("frigate-stats-{}.db", std::process::id()));
        let start = 1_800_000_000;
        let state = json!({"stalls": {}});
        StatsStore::open(&path)
            .unwrap()
            .save(&[sample(start, 2.0)], ("windows", &state), start)
            .unwrap();

        let store = StatsStore::open(&path).unwrap();
        assert_eq!(store.load(RAW, start).unwrap().len(), 1);
        assert_eq!(store.load_state("windows").unwrap(), Some(state.clone()));
        let next = start + 60;
        store
            .save(&[sample(next, 4.0)], ("windows", &state), next)
            .unwrap();
        for tier in [DAY, WEEK, MONTH] {
            let rows = store.load(tier, next).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["camera_fps"], json!(3.0));
            assert_eq!(rows[0]["service"]["last_updated"], json!(next));
        }
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn each_tier_expires_on_its_own_schedule() {
        let store = StatsStore::init(Connection::open_in_memory().unwrap()).unwrap();
        let state = json!({});
        let start = 1_800_000_000;
        store
            .save(&[sample(start, 1.0)], ("windows", &state), start)
            .unwrap();
        let later = start + 2 * 86_400;
        store
            .save(&[sample(later, 1.0)], ("windows", &state), later)
            .unwrap();
        let count = |tier| store.load(tier, later).unwrap().len();
        assert_eq!(
            [count(RAW), count(DAY), count(WEEK), count(MONTH)],
            [1, 1, 2, 2]
        );
    }
}
