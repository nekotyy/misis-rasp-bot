//! Живой прогресс массовой рассылки для администратора.
//!
//! Сама рассылка ставится в outbox одной транзакцией, а сообщения уходят
//! воркером. Здесь отдельный цикл считает доставленные и ошибочные адреса
//! по префиксу `bcast:<event_id>:` и редактирует сообщение администратора.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Local};
use rusqlite::Connection;
use serde_json::{json, Value};
use tokio::sync::{watch, Mutex};

use crate::config::Settings;
use crate::notification::ApiTransport;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS broadcast_progress (
    event_id TEXT PRIMARY KEY,
    platform TEXT NOT NULL,
    chat_id TEXT NOT NULL,
    message_id INTEGER,
    target_platform TEXT NOT NULL,
    audience TEXT NOT NULL,
    broadcast_text TEXT NOT NULL,
    total INTEGER NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    last_processed INTEGER NOT NULL DEFAULT -1,
    done INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_delivery_events_message ON delivery_events(message_id);
"#;

pub fn ensure_schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(SCHEMA)
}

#[derive(Debug, Clone)]
pub struct ProgressJob {
    pub event_id: String,
    pub platform: String,
    pub chat_id: String,
    pub message_id: Option<i64>,
    pub target_platform: String,
    pub audience: String,
    pub text: String,
    pub total: i64,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub last_processed: i64,
}

#[allow(clippy::too_many_arguments)]
pub fn start(
    tx: &rusqlite::Transaction<'_>,
    event_id: &str,
    platform: &str,
    chat_id: &str,
    message_id: Option<i64>,
    target_platform: &str,
    audience: &str,
    text: &str,
    total: usize,
    now: DateTime<Local>,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT OR REPLACE INTO broadcast_progress (event_id,platform,chat_id,message_id,target_platform,audience,broadcast_text,total,started_at,finished_at,last_processed,done) VALUES (?,?,?,?,?,?,?,?,?,NULL,-1,0)",
        rusqlite::params![
            event_id,
            platform,
            chat_id,
            message_id,
            target_platform,
            audience,
            text,
            total as i64,
            now.format("%d.%m.%Y %H:%M:%S").to_string()
        ],
    )?;
    Ok(())
}

fn platform_label(value: &str) -> &'static str {
    match value {
        "telegram" => "Telegram",
        "vk" => "ВКонтакте",
        _ => "Глобально (везде)",
    }
}

fn audience_label(value: &str) -> &'static str {
    match value {
        "students" => "Студентам",
        "teachers" => "Преподавателям",
        _ => "Всем",
    }
}

pub fn progress_bar(percent: i64) -> String {
    let percent = percent.clamp(0, 100);
    let filled = ((10.0 * percent as f64) / 100.0).round() as usize;
    format!(
        "[{}{}] {percent}%",
        "█".repeat(filled.min(10)),
        "░".repeat(10_usize.saturating_sub(filled))
    )
}

pub fn format_progress(job: &ProgressJob, processed: i64, html: bool) -> String {
    let total = job.total.max(1);
    let percent = ((processed as f64 / total as f64) * 100.0).round() as i64;
    let bar = progress_bar(percent);
    let platform = platform_label(&job.target_platform);
    let audience = audience_label(&job.audience);
    if html {
        format!(
            "<b>Рассылка выполняется...</b>\n\n<b>Служебная информация:</b>\n• <b>Платформа:</b> {platform}\n• <b>Кому:</b> {audience}\n• <b>Время начала:</b> {}\n\n<b>Текст рассылки:</b>\n{}\n\n<b>Прогресс рассылки:</b>\n• <b>Состояние:</b> В процессе...\n• <b>Отправлено:</b> {processed} / {}\n• <b>Прогресс:</b> <code>{bar}</code>",
            job.started_at,
            crate::format::escape_html(&job.text),
            job.total
        )
    } else {
        format!(
            "Рассылка выполняется...\n\nСлужебная информация:\n• Платформа: {platform}\n• Кому: {audience}\n• Время начала: {}\n\nТекст рассылки:\n{}\n\nПрогресс рассылки:\n• Состояние: В процессе...\n• Отправлено: {processed} / {}\n• Прогресс: {bar}",
            job.started_at, job.text, job.total
        )
    }
}

pub fn format_report(
    job: &ProgressJob,
    sent: i64,
    failed: i64,
    finished_at: &str,
    html: bool,
) -> String {
    let total = job.total.max(1);
    let success_pct = ((sent as f64 / total as f64) * 100.0).round() as i64;
    let platform = platform_label(&job.target_platform);
    let audience = audience_label(&job.audience);
    let bar = progress_bar(100);
    if html {
        format!(
            "<b>Рассылка завершена</b>\n\n<b>Служебная информация:</b>\n• <b>Платформа:</b> {platform}\n• <b>Кому:</b> {audience}\n• <b>Время начала:</b> {}\n• <b>Время окончания:</b> {finished_at}\n\n<b>Текст рассылки:</b>\n{}\n\n<b>Итоги рассылки:</b>\n• <b>Всего получателей:</b> {}\n• <b>Успешно доставлено:</b> {sent}\n• <b>Ошибки доставки:</b> {failed}\n• <b>Процент успеха:</b> {success_pct}%\n• <b>Прогресс:</b> <code>{bar}</code>",
            job.started_at,
            crate::format::escape_html(&job.text),
            job.total
        )
    } else {
        format!(
            "Рассылка завершена\n\nСлужебная информация:\n• Платформа: {platform}\n• Кому: {audience}\n• Время начала: {}\n• Время окончания: {finished_at}\n\nТекст рассылки:\n{}\n\nИтоги рассылки:\n• Всего получателей: {}\n• Успешно доставлено: {sent}\n• Ошибки доставки: {failed}\n• Процент успеха: {success_pct}%\n• Прогресс: {bar}",
            job.started_at, job.text, job.total
        )
    }
}

fn active_jobs(db: &Connection) -> rusqlite::Result<Vec<ProgressJob>> {
    let mut stmt = db.prepare(
        "SELECT event_id,platform,chat_id,message_id,target_platform,audience,broadcast_text,total,started_at,finished_at,last_processed FROM broadcast_progress WHERE done=0 ORDER BY started_at",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ProgressJob {
            event_id: row.get(0)?,
            platform: row.get(1)?,
            chat_id: row.get(2)?,
            message_id: row.get(3)?,
            target_platform: row.get(4)?,
            audience: row.get(5)?,
            text: row.get(6)?,
            total: row.get(7)?,
            started_at: row.get(8)?,
            finished_at: row.get(9)?,
            last_processed: row.get(10)?,
        })
    })?;
    rows.collect()
}

/// Возвращает (доставлено, ошибок, ещё в очереди). Считаются уникальные
/// получатели: длинный текст может занимать несколько строк outbox.
fn counts(db: &Connection, event_id: &str) -> rusqlite::Result<(i64, i64, i64)> {
    let prefix = format!("bcast:{event_id}:%");
    let pending: i64 = db.query_row(
        "SELECT COUNT(DISTINCT peer_key) FROM delivery_outbox WHERE delivery_id LIKE ?",
        [&prefix],
        |row| row.get(0),
    )?;
    let (sent, failed): (i64, i64) = db.query_row(
        "SELECT COALESCE(SUM(CASE WHEN st='sent' THEN 1 ELSE 0 END),0), COALESCE(SUM(CASE WHEN st='failed' THEN 1 ELSE 0 END),0) FROM (SELECT e.user_id, (SELECT x.status FROM delivery_events x WHERE x.message_id=e.message_id ORDER BY x.id DESC LIMIT 1) AS st FROM delivery_events e WHERE e.message_id LIKE ? GROUP BY e.user_id)",
        [&prefix],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((sent, failed, pending))
}

fn set_message_id(db: &Connection, event_id: &str, message_id: i64) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE broadcast_progress SET message_id=? WHERE event_id=?",
        rusqlite::params![message_id, event_id],
    )?;
    Ok(())
}

fn set_last_processed(db: &Connection, event_id: &str, processed: i64) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE broadcast_progress SET last_processed=? WHERE event_id=?",
        rusqlite::params![processed, event_id],
    )?;
    Ok(())
}

fn mark_done(db: &Connection, event_id: &str, finished_at: &str) -> rusqlite::Result<()> {
    db.execute(
        "UPDATE broadcast_progress SET done=1,finished_at=? WHERE event_id=?",
        rusqlite::params![finished_at, event_id],
    )?;
    Ok(())
}

async fn send_or_edit(
    transport: &ApiTransport,
    job: &ProgressJob,
    text: &str,
    html: bool,
) -> Option<i64> {
    if job.platform == "telegram" {
        if let Some(message_id) = job.message_id {
            let mut payload = json!({
                "chat_id": job.chat_id,
                "message_id": message_id,
                "text": text,
            });
            if html {
                payload["parse_mode"] = json!("HTML");
            }
            transport
                .send("telegram", "editMessageText", &payload)
                .await
                .ok()?;
            return Some(message_id);
        }
        let mut payload = json!({"chat_id": job.chat_id, "text": text});
        if html {
            payload["parse_mode"] = json!("HTML");
        }
        let value = transport
            .send("telegram", "sendMessage", &payload)
            .await
            .ok()?;
        return value.get("message_id").and_then(Value::as_i64);
    }
    if let Some(message_id) = job.message_id {
        let payload = json!({
            "peer_id": job.chat_id,
            "message_id": message_id,
            "message": crate::format::html_to_plain(text),
        });
        transport.send("vk", "messages.edit", &payload).await.ok()?;
        return Some(message_id);
    }
    let payload = json!({
        "peer_id": job.chat_id,
        "message": crate::format::html_to_plain(text),
        "random_id": crate::notification::vk_random_id(&job.event_id, "progress"),
    });
    let value = transport.send("vk", "messages.send", &payload).await.ok()?;
    value.as_i64()
}

async fn send_vk_completion(transport: &ApiTransport, job: &ProgressJob) {
    let payload = json!({
        "peer_id": job.chat_id,
        "message": "Рассылка завершена.",
        "random_id": crate::notification::vk_random_id(&job.event_id, "completion"),
        "keyboard": Value::String(crate::vk_engine::vk_admin_main_keyboard().to_string()),
    });
    let _ = transport.send("vk", "messages.send", &payload).await;
}

pub async fn run_monitor(
    _settings: Arc<Settings>,
    transport: Arc<ApiTransport>,
    db: Arc<Mutex<Connection>>,
    shutdown: watch::Receiver<bool>,
) {
    let mut shutdown = shutdown;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return; }
                continue;
            }
            _ = ticker.tick() => {}
        }
        let jobs = {
            let db = db.lock().await;
            active_jobs(&db).unwrap_or_default()
        };
        for job in jobs {
            let (sent, failed, pending) = {
                let db = db.lock().await;
                match counts(&db, &job.event_id) {
                    Ok(values) => values,
                    Err(_) => continue,
                }
            };
            let processed = sent + failed;
            if pending == 0 {
                let finished_at = Local::now().format("%d.%m.%Y %H:%M:%S").to_string();
                let text =
                    format_report(&job, sent, failed, &finished_at, job.platform == "telegram");
                let message_id =
                    send_or_edit(&transport, &job, &text, job.platform == "telegram").await;
                if job.platform == "vk" {
                    send_vk_completion(&transport, &job).await;
                }
                let db = db.lock().await;
                if let Some(message_id) = message_id {
                    let _ = set_message_id(&db, &job.event_id, message_id);
                }
                let _ = mark_done(&db, &job.event_id, &finished_at);
                continue;
            }
            if processed == job.last_processed {
                continue;
            }
            let text = format_progress(&job, processed, job.platform == "telegram");
            let message_id =
                send_or_edit(&transport, &job, &text, job.platform == "telegram").await;
            let db = db.lock().await;
            if let Some(message_id) = message_id {
                let _ = set_message_id(&db, &job.event_id, message_id);
            }
            let _ = set_last_processed(&db, &job.event_id, processed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_unique_recipients_by_latest_status() {
        let mut db = Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        ensure_schema(&db).unwrap();
        db.execute_batch(
            "INSERT INTO delivery_events(message_id,campaign_type,platform,user_id,via_broker,status,attempt,error_text,created_at) VALUES
             ('bcast:ev:notification:a:text:0','admin_broadcast','telegram',1,0,'failed',1,'timeout','2026-12-11T10:00:00'),
             ('bcast:ev:notification:a:text:0','admin_broadcast','telegram',1,0,'sent',2,'','2026-12-11T10:00:01'),
             ('bcast:ev:notification:b:text:0','admin_broadcast','telegram',2,0,'failed',1,'blocked','2026-12-11T10:00:02');
             INSERT INTO delivery_outbox(delivery_id,platform,peer_key,method,payload_json,metadata_json,created_at,updated_at,expires_at,next_attempt_at) VALUES
             ('bcast:ev:notification:c:text:0','telegram','3','sendMessage','{}','{}',1,1,2,1);",
        )
        .unwrap();
        let (sent, failed, pending) = counts(&db, "ev").unwrap();
        assert_eq!((sent, failed, pending), (1, 1, 1));
    }

    #[test]
    fn progress_bar_and_report_follow_python_shape() {
        assert_eq!(progress_bar(0), "[░░░░░░░░░░] 0%");
        assert_eq!(progress_bar(100), "[██████████] 100%");
        let job = ProgressJob {
            event_id: "bcast-1".into(),
            platform: "telegram".into(),
            chat_id: "1".into(),
            message_id: Some(2),
            target_platform: "all".into(),
            audience: "students".into(),
            text: "Текст".into(),
            total: 10,
            started_at: "01.01.2026 10:00:00".into(),
            finished_at: None,
            last_processed: -1,
        };
        let progress = format_progress(&job, 5, true);
        assert!(progress.contains("Отправлено:</b> 5 / 10"));
        assert!(progress.contains("[█████░░░░░] 50%"));
        let report = format_report(&job, 9, 1, "01.01.2026 10:05:00", true);
        assert!(report.contains("<b>Рассылка завершена</b>"));
        assert!(report.contains("Успешно доставлено:</b> 9"));
        assert!(report.contains("Ошибки доставки:</b> 1"));
        assert!(report.contains("Процент успеха:</b> 90%"));
    }
}
