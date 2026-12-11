//! Очередь административных действий. Изменяющие операции (перепарсинг и
//! эталоны) требуют сети и общего подключения SQLite, поэтому обработчик
//! события только ставит задачу, а фоновый работник выполняет её и присылает
//! отчёт. Таблица создаётся лениво и не входит в `schema.sql`: старые базы
//! остаются совместимыми, Python её просто не видит.

use rusqlite::{Connection, OptionalExtension, Transaction};

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS admin_tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    platform TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    created_at REAL NOT NULL,
    started_at REAL,
    finished_at REAL,
    result TEXT
); CREATE INDEX IF NOT EXISTS idx_admin_tasks_pending ON admin_tasks(status, id);";

pub fn ensure_schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: i64,
    pub kind: String,
    pub platform: String,
    pub chat_id: String,
}

pub fn enqueue(
    tx: &Transaction<'_>,
    kind: &str,
    platform: &str,
    chat_id: &str,
    now: f64,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO admin_tasks(kind,platform,chat_id,status,created_at) VALUES (?,?,?,'pending',?)",
        rusqlite::params![kind, platform, chat_id, now],
    )?;
    Ok(tx.last_insert_rowid())
}

/// Забирает старейшую задачу. Обновление и выборка идут одной транзакцией,
/// поэтому второй работник не получит ту же задачу.
pub fn claim_next(db: &mut Connection, now: f64) -> rusqlite::Result<Option<Task>> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let task = tx
        .query_row(
            "SELECT id,kind,platform,chat_id FROM admin_tasks WHERE status='pending' ORDER BY id LIMIT 1",
            [],
            |row| {
                Ok(Task {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    platform: row.get(2)?,
                    chat_id: row.get(3)?,
                })
            },
        )
        .optional()?;
    if let Some(task) = &task {
        let changed = tx.execute(
            "UPDATE admin_tasks SET status='running', started_at=? WHERE id=? AND status='pending'",
            rusqlite::params![now, task.id],
        )?;
        if changed != 1 {
            tx.commit()?;
            return Ok(None);
        }
    }
    tx.commit()?;
    Ok(task)
}

pub fn finish(
    db: &Connection,
    id: i64,
    success: bool,
    result: &str,
    now: f64,
) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE admin_tasks SET status=?, finished_at=?, result=? WHERE id=?",
        rusqlite::params![
            if success { "done" } else { "failed" },
            now,
            result.chars().take(2000).collect::<String>(),
            id
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        ensure_schema(&db).unwrap();
        let tx = db.transaction().unwrap();
        enqueue(&tx, "refresh", "telegram", "42", 1.0).unwrap();
        enqueue(&tx, "baseline", "vk", "7", 2.0).unwrap();
        tx.commit().unwrap();
        db
    }

    #[test]
    fn tasks_are_claimed_once_and_reported() {
        let mut db = db();
        let first = claim_next(&mut db, 3.0).unwrap().unwrap();
        assert_eq!(first.kind, "refresh");
        assert_eq!(first.chat_id, "42");
        finish(&db, first.id, true, "Источники обновлены", 4.0).unwrap();
        let second = claim_next(&mut db, 5.0).unwrap().unwrap();
        assert_eq!(second.kind, "baseline");
        assert_eq!(second.platform, "vk");
        finish(&db, second.id, false, "ошибка сети", 6.0).unwrap();
        assert!(claim_next(&mut db, 7.0).unwrap().is_none());
        let statuses: Vec<String> = db
            .prepare("SELECT status FROM admin_tasks ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(statuses, vec!["done", "failed"]);
    }

    #[test]
    fn report_is_bounded_and_failure_keeps_task_id() {
        let mut db = db();
        let task = claim_next(&mut db, 3.0).unwrap().unwrap();
        finish(&db, task.id, false, &"x".repeat(5000), 4.0).unwrap();
        let (status, result): (String, String) = db
            .query_row(
                "SELECT status,result FROM admin_tasks WHERE id=?",
                [task.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        assert_eq!(result.len(), 2000);
    }
}
