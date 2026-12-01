use super::sample::{Point, Readings};
use rusqlite::{Connection, Row, params};
use std::path::Path;

const MINUTE: i64 = 60_000;
pub(super) const HOUR: i64 = 60 * MINUTE;
pub(super) const WEEK: i64 = 7 * 24 * HOUR;
const COLUMNS: &str = "ts,cpu,memory,network_io,network_rx,network_tx,disk_io,disk_read,disk_write";

pub(super) struct Store {
    db: Connection,
    bucket: Option<(i64, Aggregate)>,
}

impl Store {
    pub(super) fn open(path: &Path) -> rusqlite::Result<Self> {
        let mut db = Connection::open(path)?;
        let migration = db.transaction()?;
        for table in ["samples_raw", "samples_1m"] {
            migration.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {table} (
                   ts INTEGER PRIMARY KEY, cpu REAL NOT NULL, memory REAL NOT NULL,
                   network_io REAL NOT NULL, network_rx REAL NOT NULL DEFAULT 0,
                   network_tx REAL NOT NULL DEFAULT 0, disk_io REAL NOT NULL,
                   disk_read REAL NOT NULL DEFAULT 0, disk_write REAL NOT NULL DEFAULT 0)"
            ))?;
            let columns: Vec<String> = {
                let mut statement =
                    migration.prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?;
                statement
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            for name in ["network_rx", "network_tx", "disk_read", "disk_write"] {
                if !columns.iter().any(|column| column == name) {
                    migration.execute_batch(&format!(
                        "ALTER TABLE {table} ADD COLUMN {name} REAL NOT NULL DEFAULT 0"
                    ))?;
                }
            }
        }
        migration.commit()?;
        Ok(Self { db, bucket: None })
    }

    pub(super) fn record(&mut self, point: Point) -> rusqlite::Result<()> {
        let minute = point.ts / MINUTE * MINUTE;
        let transaction = self.db.transaction()?;
        if let Some((start, samples)) = &self.bucket
            && *start != minute
        {
            insert(&transaction, "samples_1m", samples.average(*start))?;
        }
        insert(&transaction, "samples_raw", point)?;
        transaction.execute("DELETE FROM samples_raw WHERE ts < ?1", [point.ts - HOUR])?;
        transaction.execute("DELETE FROM samples_1m WHERE ts < ?1", [point.ts - WEEK])?;
        transaction.commit()?;
        if self
            .bucket
            .as_ref()
            .is_none_or(|(start, _)| *start != minute)
        {
            self.bucket = Some((minute, Aggregate::default()));
        }
        self.bucket.as_mut().unwrap().1.add(point);
        Ok(())
    }

    pub(super) fn history(&self, range: i64, now: i64) -> rusqlite::Result<Vec<Point>> {
        let from = now - range;
        if range <= HOUR {
            return self.query("samples_raw", from, now);
        }
        let minutes = self.query("samples_1m", from, now)?;
        if !minutes.is_empty() {
            return Ok(minutes);
        }
        let raw = self.query("samples_raw", from, now)?;
        Ok(raw
            .chunk_by(|a, b| a.ts / MINUTE == b.ts / MINUTE)
            .map(|group| {
                let mut aggregate = Aggregate::default();
                for &point in group {
                    aggregate.add(point);
                }
                aggregate.average(group[0].ts / MINUTE * MINUTE)
            })
            .collect())
    }

    fn query(&self, table: &str, from: i64, now: i64) -> rusqlite::Result<Vec<Point>> {
        self.db
            .prepare(&format!(
                "SELECT {COLUMNS} FROM {table} WHERE ts >= ?1 AND ts <= ?2 ORDER BY ts"
            ))?
            .query_map([from, now], read_point)?
            .collect()
    }
}

fn insert(db: &Connection, table: &str, point: Point) -> rusqlite::Result<()> {
    let Readings {
        cpu,
        memory,
        network_io,
        network_rx,
        network_tx,
        disk_io,
        disk_read,
        disk_write,
    } = point.metrics;
    db.execute(
        &format!("INSERT OR REPLACE INTO {table} ({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)"),
        params![
            point.ts, cpu, memory, network_io, network_rx, network_tx, disk_io, disk_read,
            disk_write
        ],
    )?;
    Ok(())
}

fn read_point(row: &Row<'_>) -> rusqlite::Result<Point> {
    Ok(Point {
        ts: row.get(0)?,
        metrics: Readings {
            cpu: row.get(1)?,
            memory: row.get(2)?,
            network_io: row.get(3)?,
            network_rx: row.get(4)?,
            network_tx: row.get(5)?,
            disk_io: row.get(6)?,
            disk_read: row.get(7)?,
            disk_write: row.get(8)?,
        },
    })
}

#[derive(Default)]
struct Aggregate {
    count: u64,
    sum: Readings,
}

impl Aggregate {
    fn add(&mut self, point: Point) {
        self.count += 1;
        self.sum.cpu += point.metrics.cpu;
        self.sum.memory += point.metrics.memory;
        self.sum.network_io += point.metrics.network_io;
        self.sum.network_rx += point.metrics.network_rx;
        self.sum.network_tx += point.metrics.network_tx;
        self.sum.disk_io += point.metrics.disk_io;
        self.sum.disk_read += point.metrics.disk_read;
        self.sum.disk_write += point.metrics.disk_write;
    }

    fn average(&self, ts: i64) -> Point {
        let count = self.count as f64;
        let sum = self.sum;
        Point {
            ts,
            metrics: Readings {
                cpu: sum.cpu / count,
                memory: sum.memory / count,
                network_io: sum.network_io / count,
                network_rx: sum.network_rx / count,
                network_tx: sum.network_tx / count,
                disk_io: sum.disk_io / count,
                disk_read: sum.disk_read / count,
                disk_write: sum.disk_write / count,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_points_read_and_new_points_roll_up_using_existing_tables() {
        let mut id = [0; 16];
        getrandom::fill(&mut id).unwrap();
        let path =
            std::env::temp_dir().join(format!("metrics-{}.sqlite", crate::tools::digest(&id)));
        let old = Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE samples_raw (ts INTEGER PRIMARY KEY, cpu REAL NOT NULL,
             memory REAL NOT NULL, network_io REAL NOT NULL, disk_io REAL NOT NULL);
             INSERT INTO samples_raw VALUES (10,30,45,1,2);",
        )
        .unwrap();
        drop(old);
        let mut store = Store::open(&path).unwrap();
        let result = store.history(HOUR, 11).unwrap();
        assert_eq!(result[0].metrics.cpu, 30.0);
        assert_eq!(result[0].metrics.disk_read, 0.0);
        assert_eq!(store.history(WEEK, 11).unwrap()[0].ts, 0);
        for ts in [1_000, 2_000, 60_000] {
            store
                .record(Point {
                    ts,
                    metrics: Readings {
                        cpu: 10.0,
                        ..Readings::default()
                    },
                })
                .unwrap();
        }
        let result = store.history(WEEK, 60_000).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].metrics.cpu, 10.0);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
}
