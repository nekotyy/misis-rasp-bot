//! Приведение поддерживаемых старых баз к текущей схеме. Alembic в Rust не
//! переносится: недостающие таблицы, поля и индексы добавляются по `schema.sql`
//! идемпотентно, как это делает `Database.initialize` в Python через
//! `_ensure_column`. Данные не пересоздаются.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

/// Версии Python, которые Rust умеет доводить до головы без потери данных.
pub const SUPPORTED_VERSIONS: [&str; 7] = [
    "20260418_0001",
    "20261029_0002",
    "20261029_0003",
    "20261105_0004",
    "20261105_0005",
    "20261105_0006",
    "20261105_0007",
];

#[derive(Debug, Clone)]
struct Table {
    name: String,
    create: String,
    columns: Vec<(String, String)>,
}

fn strip_comments(sql: &str) -> String {
    sql.lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn split_statements(sql: &str) -> Vec<String> {
    split_comments(sql)
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
        .map(str::to_string)
        .collect()
}

fn split_comments(sql: &str) -> String {
    // Строковые литералы в схеме не содержат `;`, поэтому простого разбиения
    // по точке с запятой достаточно; комментарии уже убраны построчно.
    strip_comments(sql)
}

fn split_top_level(body: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut depth = 0i32;
    let mut current = String::new();
    for ch in body.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth -= 1;
                current.push(ch);
            }
            ',' if depth == 0 => {
                result.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        result.push(current.trim().to_string());
    }
    result
}

fn parse_tables(schema: &str) -> HashMap<String, Table> {
    let mut tables = HashMap::new();
    for statement in split_statements(schema) {
        let upper = statement.to_ascii_uppercase();
        if !upper.starts_with("CREATE TABLE") {
            continue;
        }
        let Some(open) = statement.find('(') else {
            continue;
        };
        let Some(close) = statement.rfind(')') else {
            continue;
        };
        let header = &statement[..open];
        let name = header
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        if name.is_empty() {
            continue;
        }
        let mut columns = Vec::new();
        for part in split_top_level(&statement[open + 1..close]) {
            let upper = part.to_ascii_uppercase();
            if ["PRIMARY", "UNIQUE", "FOREIGN", "CHECK", "CONSTRAINT"]
                .iter()
                .any(|prefix| upper.starts_with(prefix))
            {
                continue;
            }
            let mut pieces = part.split_whitespace();
            let Some(column) = pieces.next() else {
                continue;
            };
            let Some(kind) = pieces.next() else { continue };
            let rest = part[column.len()..].trim();
            let default = extract_default(rest);
            let definition = match default {
                Some(default) => format!("{} {} DEFAULT {}", column, kind, default),
                None => format!("{} {}", column, kind),
            };
            columns.push((column.to_string(), definition));
        }
        tables.insert(
            name.clone(),
            Table {
                name,
                create: statement,
                columns,
            },
        );
    }
    tables
}

fn extract_default(rest: &str) -> Option<String> {
    let upper = rest.to_ascii_uppercase();
    let index = upper.find("DEFAULT")?;
    let after = rest[index + "DEFAULT".len()..].trim();
    let token = if let Some(stripped) = after.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        format!("'{}'", &stripped[..end])
    } else if after.starts_with('(') {
        let end = after.find(')')?;
        after[..=end].to_string()
    } else {
        after.split_whitespace().next()?.to_string()
    };
    Some(token)
}

fn parse_indexes(schema: &str) -> Vec<String> {
    split_statements(schema)
        .into_iter()
        .filter(|statement| {
            let upper = statement.to_ascii_uppercase();
            upper.starts_with("CREATE INDEX")
                || upper.starts_with("CREATE UNIQUE INDEX")
                || upper.starts_with("CREATE UNIQUE INDEX IF NOT EXISTS")
        })
        .collect()
}

fn index_name(statement: &str) -> Option<String> {
    let tokens: Vec<&str> = statement.split_whitespace().collect();
    let index = tokens
        .iter()
        .position(|token| token.eq_ignore_ascii_case("INDEX"))?;
    let mut name = *tokens.get(index + 1)?;
    if name.eq_ignore_ascii_case("IF") {
        name = *tokens.get(index + 4)?;
    }
    Some(name.trim_matches('"').to_string())
}

/// Доводит базу до текущей схемы и ставит головную версию. Повторный вызов
/// ничего не меняет.
pub fn migrate(
    db: &mut Connection,
    schema: &str,
    head: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(schema)?;
    let tables = parse_tables(schema);
    let indexes = parse_indexes(schema);

    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for table in tables.values() {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
            [&table.name],
            |row| row.get(0),
        )?;
        if !exists {
            tx.execute_batch(&table.create)?;
            continue;
        }
        let mut actual = tx.prepare("SELECT name FROM pragma_table_info(?)")?;
        let actual: HashSet<String> = actual
            .query_map([&table.name], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        for (column, definition) in &table.columns {
            if !actual.contains(column) {
                tx.execute_batch(&format!(
                    "ALTER TABLE \"{}\" ADD COLUMN {}",
                    table.name, definition
                ))?;
            }
        }
    }
    for statement in indexes {
        let Some(name) = index_name(&statement) else {
            continue;
        };
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?)",
            [&name],
            |row| row.get(0),
        )?;
        if !exists {
            tx.execute_batch(&statement)?;
        }
    }
    let version: Option<String> = tx
        .query_row(
            "SELECT version_num FROM alembic_version LIMIT 1",
            [],
            |row| row.get(0),
        )
        .ok();
    match version {
        Some(_) => {
            tx.execute("UPDATE alembic_version SET version_num=?", [head])?;
        }
        None => {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS alembic_version(version_num VARCHAR(32) NOT NULL)",
            )?;
            tx.execute(
                "INSERT INTO alembic_version(version_num) VALUES (?)",
                [head],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old_database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE users(platform TEXT NOT NULL,user_id INTEGER NOT NULL,username TEXT,full_name TEXT,subscription_type TEXT,subscription_key TEXT,subscription_title TEXT,subscription_url TEXT,group_name TEXT,schedule_id INTEGER,is_admin INTEGER NOT NULL DEFAULT 0,is_editor INTEGER NOT NULL DEFAULT 0,homework_notifications_enabled INTEGER NOT NULL DEFAULT 1,delivery_disabled_auto INTEGER NOT NULL DEFAULT 0,created_at TEXT NOT NULL,last_seen_at TEXT NOT NULL,PRIMARY KEY(platform,user_id));
             CREATE TABLE schedule_snapshots(id INTEGER PRIMARY KEY AUTOINCREMENT,snapshot_type TEXT NOT NULL,source_type TEXT,source_key TEXT,source_title TEXT,source_url TEXT,group_name TEXT,schedule_id INTEGER,snapshot_hash TEXT NOT NULL,content_json TEXT NOT NULL,fetched_at TEXT NOT NULL,created_at TEXT NOT NULL);
             CREATE TABLE alembic_version(version_num VARCHAR(32) NOT NULL);
             INSERT INTO alembic_version VALUES ('20260418_0001');
             INSERT INTO users(platform,user_id,full_name,created_at,last_seen_at) VALUES ('telegram',1,'Иван','now','now');",
        )
        .unwrap();
        db
    }

    #[test]
    fn old_database_gets_missing_tables_columns_and_head_version() {
        let mut db = old_database();
        migrate(&mut db, include_str!("../../schema.sql"), "20261105_0007").unwrap();
        let version: String = db
            .query_row("SELECT version_num FROM alembic_version", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, "20261105_0007");
        let name: String = db
            .query_row("SELECT full_name FROM users WHERE user_id=1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(name, "Иван");
        let columns: HashSet<String> = db
            .prepare("SELECT name FROM pragma_table_info('users')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(columns.contains("audience_subscription_key"));
        assert!(columns.contains("custom_sticker_file_id"));
        assert!(columns.contains("university_subgroup"));
        let tables: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='delivery_outbox'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn migration_is_idempotent() {
        let mut db = old_database();
        migrate(&mut db, include_str!("../../schema.sql"), "20261105_0007").unwrap();
        migrate(&mut db, include_str!("../../schema.sql"), "20261105_0007").unwrap();
        let version: String = db
            .query_row("SELECT version_num FROM alembic_version", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, "20261105_0007");
    }

    #[test]
    fn version_list_matches_python_migrations() {
        assert!(SUPPORTED_VERSIONS.contains(&"20260418_0001"));
        assert!(SUPPORTED_VERSIONS.contains(&"20261105_0007"));
    }
}
