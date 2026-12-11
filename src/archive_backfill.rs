//! Пакетное восстановление ежедневного архива из сохранённых снимков.
//! Каждый пакет и контрольная точка фиксируются одной транзакцией, поэтому
//! прерывание не теряет и не задваивает обработанные снимки.

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use rusqlite::Connection;
use serde_json::Value;

pub const BACKFILL_NAME: &str = "snapshots_v1";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct BatchResult {
    pub last_id: i64,
    pub processed: i64,
    pub skipped: i64,
    pub done: bool,
}

fn parse_observed(value: &str, timezone: chrono_tz::Tz) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            let local = timezone
                .from_local_datetime(&naive)
                .earliest()
                .or_else(|| timezone.from_local_datetime(&naive).latest())?;
            return Some(local.with_timezone(&Utc));
        }
    }
    None
}

fn day_is_valid(
    day: &Value,
    key_counts: &std::collections::HashMap<(String, i64), usize>,
    schedule_id: Option<i64>,
    observed_local_date: NaiveDate,
) -> Option<(String, i64)> {
    let object = day.as_object()?;
    let date_iso = object.get("date_iso")?.as_str()?;
    let parsed = NaiveDate::parse_from_str(date_iso, "%Y-%m-%d").ok()?;
    if parsed.format("%Y-%m-%d").to_string() != date_iso {
        return None;
    }
    let raw_variant = object.get("week_variant");
    let variant = match raw_variant {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_i64().filter(|value| (0..=2).contains(value))?,
    };
    if key_counts.get(&(date_iso.to_string(), variant)).copied() != Some(1) {
        return None;
    }
    let lessons = object.get("lessons")?.as_array()?;
    for lesson in lessons {
        let lesson = lesson.as_object()?;
        let number = lesson.get("number")?.as_i64()?;
        if number <= 0 {
            return None;
        }
        for field in ["subject", "teacher", "classroom"] {
            lesson.get(field)?.as_str()?;
        }
    }
    if schedule_id.is_some_and(|id| id < 0)
        && date_iso < observed_local_date.format("%Y-%m-%d").to_string().as_str()
    {
        return None;
    }
    Some((date_iso.to_string(), variant))
}

/// Один пакет: читает до `limit` снимков после контрольной точки и пишет
/// архивные дни. `content_json` дня сохраняется с отсортированными ключами.
pub fn run_batch(
    conn: &mut Connection,
    timezone: chrono_tz::Tz,
    limit: usize,
) -> Result<BatchResult, Box<dyn std::error::Error>> {
    if limit == 0 {
        return Err("Размер пакета должен быть положительным".into());
    }
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR IGNORE INTO schedule_archive_backfill (name) VALUES (?)",
        [BACKFILL_NAME],
    )?;
    let (mut last_id, mut processed, mut skipped): (i64, i64, i64) = tx.query_row(
        "SELECT last_id, processed, skipped FROM schedule_archive_backfill WHERE name=?",
        [BACKFILL_NAME],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    struct SnapshotRow {
        id: i64,
        kind: Option<String>,
        source_type: Option<String>,
        source_key: Option<String>,
        schedule_id: Option<i64>,
        content: String,
        fetched_at: Option<String>,
        projected: bool,
    }
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT id, snapshot_type, source_type, source_key, schedule_id, content_json, fetched_at,
                    EXISTS (SELECT 1 FROM schedule_archive_projected_snapshots m WHERE m.snapshot_id = s.id)
             FROM schedule_snapshots s WHERE id > ? ORDER BY id LIMIT ?",
        )?;
        let mapped = stmt.query_map(rusqlite::params![last_id, limit as i64], |row| {
            Ok(SnapshotRow {
                id: row.get(0)?,
                kind: row.get(1)?,
                source_type: row.get(2)?,
                source_key: row.get(3)?,
                schedule_id: row.get(4)?,
                content: row.get(5)?,
                fetched_at: row.get(6)?,
                projected: row.get(7)?,
            })
        })?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for row in &rows {
        last_id = row.id;
        processed += 1;
        if row.projected {
            continue;
        }
        let kind = row.kind.as_deref().unwrap_or("");
        if !matches!(kind, "current" | "daily_baseline") {
            skipped += 1;
            continue;
        }
        let mut source_key = row.source_key.clone();
        let mut source_type = row.source_type.clone();
        if source_key.is_none() {
            if let Some(schedule_id) = row.schedule_id {
                source_key = Some(format!("group:{schedule_id}"));
                source_type = source_type.or_else(|| Some("group".into()));
            }
        }
        let (Some(source_key), Some(source_type)) = (source_key, source_type) else {
            skipped += 1;
            continue;
        };
        let Some(fetched_at) = row.fetched_at.as_deref() else {
            skipped += 1;
            continue;
        };
        let Some(observed) = parse_observed(fetched_at, timezone) else {
            skipped += 1;
            continue;
        };
        let Ok(content) = serde_json::from_str::<Value>(&row.content) else {
            skipped += 1;
            continue;
        };
        let Some(days) = content.get("days").and_then(Value::as_array) else {
            skipped += 1;
            continue;
        };
        let mut key_counts: std::collections::HashMap<(String, i64), usize> =
            std::collections::HashMap::new();
        for day in days {
            let Some(object) = day.as_object() else {
                continue;
            };
            let Some(date_iso) = object.get("date_iso").and_then(Value::as_str) else {
                continue;
            };
            let raw_variant = object.get("week_variant");
            let variant = match raw_variant {
                None | Some(Value::Null) => 0,
                Some(value) => match value.as_i64() {
                    Some(value) if (0..=2).contains(&value) => value,
                    _ => continue,
                },
            };
            *key_counts
                .entry((date_iso.to_string(), variant))
                .or_insert(0) += 1;
        }
        let observed_iso = observed.to_rfc3339_opts(SecondsFormat::Micros, false);
        let observed_local_date = observed.with_timezone(&timezone).date_naive();
        let recorded = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false);
        for day in days {
            let Some((date_iso, variant)) =
                day_is_valid(day, &key_counts, row.schedule_id, observed_local_date)
            else {
                skipped += 1;
                continue;
            };
            let content_json = serde_json::to_string(day)?;
            tx.execute(
                "INSERT INTO schedule_day_archive
                   (source_key, source_type, date_iso, week_variant, content_json, completeness,
                    origin, observed_at, recorded_at, snapshot_id)
                 VALUES (?, ?, ?, ?, ?, 'unknown', ?, ?, ?, ?)
                 ON CONFLICT(source_key, date_iso, week_variant) DO UPDATE SET
                   source_type=excluded.source_type, content_json=excluded.content_json,
                   completeness=excluded.completeness, origin=excluded.origin,
                   observed_at=excluded.observed_at, recorded_at=excluded.recorded_at,
                   snapshot_id=excluded.snapshot_id
                 WHERE excluded.observed_at > schedule_day_archive.observed_at
                    OR (excluded.observed_at = schedule_day_archive.observed_at
                        AND excluded.origin = 'legacy_current'
                        AND schedule_day_archive.origin = 'legacy_baseline')",
                rusqlite::params![
                    source_key,
                    source_type,
                    date_iso,
                    variant,
                    content_json,
                    if kind == "current" {
                        "legacy_current"
                    } else {
                        "legacy_baseline"
                    },
                    observed_iso,
                    recorded,
                    row.id
                ],
            )?;
        }
    }
    tx.execute(
        "UPDATE schedule_archive_backfill SET last_id=?, processed=?, skipped=? WHERE name=?",
        rusqlite::params![last_id, processed, skipped, BACKFILL_NAME],
    )?;
    tx.commit()?;
    Ok(BatchResult {
        last_id,
        processed,
        skipped,
        done: rows.len() < limit,
    })
}

/// Прогоняет пакеты до конца. Вызывается один раз при старте, как в Python.
pub fn run_all(
    conn: &mut Connection,
    timezone: chrono_tz::Tz,
) -> Result<BatchResult, Box<dyn std::error::Error>> {
    let mut total = BatchResult::default();
    loop {
        let batch = run_batch(conn, timezone, 100)?;
        total.last_id = batch.last_id;
        total.processed = batch.processed;
        total.skipped = batch.skipped;
        total.done = batch.done;
        if batch.done {
            return Ok(total);
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut conn).unwrap();
        conn
    }

    #[test]
    fn backfill_writes_days_once_and_resumes() {
        let mut conn = setup();
        conn.execute(
            "INSERT INTO schedule_snapshots(snapshot_type,source_type,source_key,source_title,group_name,schedule_id,snapshot_hash,content_json,fetched_at,created_at) VALUES ('current','group','group:1','ИСП-25-1','ИСП-25-1',1,'h',?,'2026-11-09T12:00:00','2026-11-09T12:00:00')",
            [r#"{"group_name":"ИСП-25-1","fetched_at":"2026-11-09T12:00:00","days":[{"date_label":"9 ноября","date_iso":"2026-11-09","lessons":[{"number":1,"subject":"Математика","teacher":"Иванов","classroom":"101"}]}]}"#],
        )
        .unwrap();
        let tz = chrono_tz::Europe::Moscow;
        let first = run_batch(&mut conn, tz, 100).unwrap();
        assert!(first.done);
        assert_eq!(first.processed, 1);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM schedule_day_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1);
        let second = run_batch(&mut conn, tz, 100).unwrap();
        assert!(second.done);
        assert_eq!(second.processed, 1);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM schedule_day_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn ambiguous_variant_and_bad_lessons_are_skipped() {
        let mut conn = setup();
        let content = r#"{"group_name":"У","fetched_at":"2026-11-09T12:00:00","days":[
            {"date_iso":"2026-11-09","week_variant":1,"lessons":"нет"},
            {"date_iso":"2026-11-09","week_variant":2,"lessons":[]},
            {"date_iso":"2026-11-09","week_variant":2,"lessons":[]}
        ]}"#;
        conn.execute(
            "INSERT INTO schedule_snapshots(snapshot_type,source_type,source_key,group_name,schedule_id,snapshot_hash,content_json,fetched_at,created_at) VALUES ('daily_baseline','group','group:-5','У',-5,'h',?, '2026-11-09T12:00:00','2026-11-09T12:00:00')",
            [content],
        )
        .unwrap();
        let result = run_batch(&mut conn, chrono_tz::Europe::Moscow, 100).unwrap();
        assert_eq!(result.skipped, 3);
        let rows: i64 = conn
            .query_row("SELECT count(*) FROM schedule_day_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0);
    }
}
