//! Time-series metrics backed by SQLite.
//!
//! Stores per-resource I/O rates (bytes/s) at 5-second intervals with 30-day retention.
//! For longer time ranges, samples are bucketed and averaged to keep response sizes small.

use std::sync::Mutex;

use nasty_common::metrics_types::{IoSample, ResourceHistory, is_guest_link};
use rusqlite::Connection;
use tracing::{info, warn};

const DB_PATH: &str = "/var/lib/nasty/metrics.db";
const RETENTION_SECS: i64 = 30 * 24 * 3600; // 30 days

pub struct MetricsDb {
    conn: Mutex<Connection>,
}

impl MetricsDb {
    pub fn open() -> Result<Self, String> {
        let conn =
            Connection::open(DB_PATH).map_err(|e| format!("failed to open metrics db: {e}"))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS io_samples (
                 ts      INTEGER NOT NULL,
                 kind    TEXT NOT NULL,
                 name    TEXT NOT NULL,
                 in_rate REAL NOT NULL,
                 out_rate REAL NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_io_lookup
                 ON io_samples(kind, name, ts);",
        )
        .map_err(|e| format!("failed to initialize metrics schema: {e}"))?;

        info!("Metrics database opened at {DB_PATH}");
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Insert a batch of I/O rate samples.
    pub fn insert(&self, kind: &str, samples: &[(&str, f64, f64)]) {
        let conn = self.conn.lock().expect("metrics db mutex poisoned");
        let ts = now_ms();
        let mut stmt = match conn.prepare(
            "INSERT INTO io_samples (ts, kind, name, in_rate, out_rate) VALUES (?1, ?2, ?3, ?4, ?5)",
        ) {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to prepare metrics insert: {e}");
                return;
            }
        };
        for &(name, in_rate, out_rate) in samples {
            if let Err(e) = stmt.execute(rusqlite::params![ts, kind, name, in_rate, out_rate]) {
                warn!("Failed to insert metric for {kind}/{name}: {e}");
            }
        }
    }

    /// Prune samples older than the retention period and reclaim disk space.
    pub fn prune(&self) {
        let cutoff = now_ms() - RETENTION_SECS * 1000;
        let conn = self.conn.lock().expect("metrics db mutex poisoned");
        match conn.execute("DELETE FROM io_samples WHERE ts < ?1", [cutoff]) {
            Ok(n) if n > 0 => {
                info!("Pruned {n} old metric samples");
                // Reclaim disk space after deleting rows
                if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
                    warn!("WAL checkpoint failed: {e}");
                }
            }
            Err(e) => warn!("Failed to prune metrics: {e}"),
            _ => {}
        }
    }

    /// Delete stored network series for container/VM plumbing links
    /// (`is_guest_link`). The collector no longer records them, so this
    /// only clears history written by older versions (#1128). After a
    /// large deletion the file is vacuumed once to give the space back.
    pub fn purge_guest_link_series(&self) {
        let conn = self.conn.lock().expect("metrics db mutex poisoned");
        match purge_guest_link_series(&conn) {
            Ok((0, _)) => {}
            Ok((rows, series)) => {
                info!("Removed {rows} samples of {series} container/VM network series");
                if rows >= VACUUM_AFTER_ROWS
                    && let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
                {
                    warn!("Metrics VACUUM failed: {e}");
                }
            }
            Err(e) => warn!("Failed to purge container/VM network series: {e}"),
        }
    }

    /// Query history for a given kind and optional resource name.
    ///
    /// `range` is one of: "5m", "1h", "1d", "7d", "30d".
    /// `offset_ms` shifts the window into the past (0 = anchored to now).
    pub fn query(
        &self,
        kind: &str,
        name: Option<&str>,
        range: &str,
        offset_ms: i64,
    ) -> Vec<ResourceHistory> {
        let (duration_ms, bucket_ms) = range_to_params(range);
        let until = now_ms() - offset_ms;
        let since = until - duration_ms;
        let conn = self.conn.lock().expect("metrics db mutex poisoned");

        let names: Vec<String> = if let Some(n) = name {
            vec![n.to_string()]
        } else {
            match conn.prepare(
                "SELECT DISTINCT name FROM io_samples WHERE kind = ?1 AND ts >= ?2 AND ts <= ?3",
            ) {
                Ok(mut stmt) => stmt
                    .query_map(rusqlite::params![kind, since, until], |row| row.get(0))
                    .map(|rows| rows.filter_map(|r| r.ok()).collect())
                    .unwrap_or_default(),
                Err(e) => {
                    warn!("Failed to query metric names for {kind}: {e}");
                    return Vec::new();
                }
            }
        };

        let mut results = Vec::new();

        if bucket_ms == 0 {
            let mut stmt = match conn.prepare(
                "SELECT ts, in_rate, out_rate FROM io_samples
                 WHERE kind = ?1 AND name = ?2 AND ts >= ?3 AND ts <= ?4
                 ORDER BY ts",
            ) {
                Ok(s) => s,
                Err(e) => {
                    warn!("Failed to prepare raw metrics query: {e}");
                    return Vec::new();
                }
            };

            for n in &names {
                let samples: Vec<IoSample> = stmt
                    .query_map(rusqlite::params![kind, n, since, until], |row| {
                        Ok(IoSample {
                            ts: row.get(0)?,
                            in_rate: row.get(1)?,
                            out_rate: row.get(2)?,
                        })
                    })
                    .map(|rows| rows.filter_map(|r| r.ok()).collect())
                    .unwrap_or_default();

                results.push(ResourceHistory {
                    name: n.clone(),
                    samples,
                });
            }
        } else {
            let mut stmt = match conn.prepare(
                "SELECT (ts / ?5) * ?5 AS bucket,
                        AVG(in_rate), AVG(out_rate)
                 FROM io_samples
                 WHERE kind = ?1 AND name = ?2 AND ts >= ?3 AND ts <= ?4
                 GROUP BY bucket
                 ORDER BY bucket",
            ) {
                Ok(s) => s,
                Err(e) => {
                    warn!("Failed to prepare bucketed metrics query: {e}");
                    return Vec::new();
                }
            };

            for n in &names {
                let samples: Vec<IoSample> = stmt
                    .query_map(rusqlite::params![kind, n, since, until, bucket_ms], |row| {
                        Ok(IoSample {
                            ts: row.get(0)?,
                            in_rate: row.get(1)?,
                            out_rate: row.get(2)?,
                        })
                    })
                    .map(|rows| rows.filter_map(|r| r.ok()).collect())
                    .unwrap_or_default();

                results.push(ResourceHistory {
                    name: n.clone(),
                    samples,
                });
            }
        }

        results
    }
}

/// Deleting at least this many rows is worth a VACUUM to shrink the file.
const VACUUM_AFTER_ROWS: usize = 100_000;

/// Returns (rows deleted, series deleted).
fn purge_guest_link_series(conn: &Connection) -> rusqlite::Result<(usize, usize)> {
    let names: Vec<String> = conn
        .prepare("SELECT DISTINCT name FROM io_samples WHERE kind = 'net'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut delete = conn.prepare("DELETE FROM io_samples WHERE kind = 'net' AND name = ?1")?;
    let mut rows = 0;
    let mut series = 0;
    for name in names.iter().filter(|n| is_guest_link(n)) {
        rows += delete.execute([name])?;
        series += 1;
    }
    Ok((rows, series))
}

fn range_to_params(range: &str) -> (i64, i64) {
    match range {
        "1h" => (3_600_000, 60_000),
        "1d" => (86_400_000, 300_000),
        "7d" => (604_800_000, 1_800_000),
        "30d" => (2_592_000_000, 7_200_000),
        _ => (300_000, 0),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock is before Unix epoch")
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::purge_guest_link_series;
    use rusqlite::Connection;

    #[test]
    fn purge_drops_only_guest_link_network_series() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE io_samples (ts INTEGER, kind TEXT, name TEXT, in_rate REAL, out_rate REAL);",
        )
        .unwrap();
        for (kind, name) in [
            ("net", "eth0"),
            ("net", "br0"),
            ("net", "veth1234abc"),
            ("net", "veth1234abc"),
            ("net", "br-0123456789ab"),
            ("net", "docker0"),
            ("disk", "tap0"),
        ] {
            conn.execute(
                "INSERT INTO io_samples VALUES (1, ?1, ?2, 0, 0)",
                [kind, name],
            )
            .unwrap();
        }
        assert_eq!(purge_guest_link_series(&conn).unwrap(), (4, 3));
        let left: Vec<String> = conn
            .prepare("SELECT kind || '/' || name FROM io_samples ORDER BY 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, ["disk/tap0", "net/br0", "net/eth0"]);
    }
}
