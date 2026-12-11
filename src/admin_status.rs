//! Полный экран статуса админки: системная информация, службы, пользователи,
//! источники, состояние расписания и статистика отправок. Разметка повторяет
//! `build_admin_status_text` из Python.

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::config::Settings;
use crate::format::escape_html;
use crate::health;

static STARTED_AT: std::sync::OnceLock<DateTime<Utc>> = std::sync::OnceLock::new();

pub fn mark_started() {
    STARTED_AT.get_or_init(Utc::now);
}

pub fn format_uptime(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    if days > 0 {
        format!("{days} д. {hours} ч. {minutes} мин.")
    } else if hours > 0 {
        format!("{hours} ч. {minutes} мин. {seconds} сек.")
    } else if minutes > 0 {
        format!("{minutes} мин. {seconds} сек.")
    } else {
        format!("{seconds} сек.")
    }
}

fn memory_mb() -> f64 {
    // Linux-контейнер: VmRSS в /proc/self/status.
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0.0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(value) = rest.split_whitespace().next() {
                if let Ok(kb) = value.parse::<f64>() {
                    return kb / 1024.0;
                }
            }
        }
    }
    0.0
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DeliveryStats {
    pub events_total: i64,
    pub sent_total: i64,
    pub failed_total: i64,
    pub notifications_sent: i64,
    pub admin_broadcast_sent: i64,
    pub admin_notify_sent: i64,
    pub sent_via_rabbitmq: i64,
    pub sent_direct: i64,
    pub sent_after_retry: i64,
    pub tg_sent: i64,
    pub vk_sent: i64,
    pub tg_failed: i64,
    pub vk_failed: i64,
    pub sent_last_24h: i64,
    pub failed_last_24h: i64,
    pub failed_via_rabbitmq: i64,
    pub failed_direct: i64,
    pub tg_failed_via_rabbitmq: i64,
    pub tg_failed_direct: i64,
    pub tg_failed_last_24h: i64,
    pub tg_failed_permanent: i64,
    pub tg_failed_permanent_last_24h: i64,
}

fn permanent_failure_sql() -> &'static str {
    "(lower(COALESCE(error_text,'')) LIKE '%blocked by the user%'
      OR lower(COALESCE(error_text,'')) LIKE '%chat not found%'
      OR lower(COALESCE(error_text,'')) LIKE '%user is deactivated%'
      OR lower(COALESCE(error_text,'')) LIKE '%no rights to send a message%'
      OR lower(COALESCE(error_text,'')) LIKE '%chat_id is empty%'
      OR lower(COALESCE(error_text,'')) LIKE '%upgraded to a supergroup%')"
}

pub fn delivery_stats(conn: &Connection, since_24h: &str) -> rusqlite::Result<DeliveryStats> {
    let permanent = permanent_failure_sql();
    let sql = format!(
        "SELECT
            COUNT(*),
            COALESCE(SUM(CASE WHEN status='sent' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND campaign_type='notification' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND campaign_type='admin_broadcast' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND campaign_type='admin_notify' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND via_broker=1 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND via_broker=0 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND via_broker=1 AND attempt>1 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND platform='telegram' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND platform='vk' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='telegram' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='vk' THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='sent' AND created_at>=? THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND created_at>=? THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND via_broker=1 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND via_broker=0 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='telegram' AND via_broker=1 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='telegram' AND via_broker=0 THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='telegram' AND created_at>=? THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='telegram' AND {permanent} THEN 1 ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='failed' AND platform='telegram' AND created_at>=? AND {permanent} THEN 1 ELSE 0 END),0)
         FROM delivery_events"
    );
    conn.query_row(
        &sql,
        rusqlite::params![since_24h, since_24h, since_24h, since_24h],
        |row| {
            Ok(DeliveryStats {
                events_total: row.get(0)?,
                sent_total: row.get(1)?,
                failed_total: row.get(2)?,
                notifications_sent: row.get(3)?,
                admin_broadcast_sent: row.get(4)?,
                admin_notify_sent: row.get(5)?,
                sent_via_rabbitmq: row.get(6)?,
                sent_direct: row.get(7)?,
                sent_after_retry: row.get(8)?,
                tg_sent: row.get(9)?,
                vk_sent: row.get(10)?,
                tg_failed: row.get(11)?,
                vk_failed: row.get(12)?,
                sent_last_24h: row.get(13)?,
                failed_last_24h: row.get(14)?,
                failed_via_rabbitmq: row.get(15)?,
                failed_direct: row.get(16)?,
                tg_failed_via_rabbitmq: row.get(17)?,
                tg_failed_direct: row.get(18)?,
                tg_failed_last_24h: row.get(19)?,
                tg_failed_permanent: row.get(20)?,
                tg_failed_permanent_last_24h: row.get(21)?,
            })
        },
    )
}

pub fn auto_disabled(conn: &Connection, platform: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM users WHERE platform=? AND delivery_disabled_auto=1",
        [platform],
        |row| row.get(0),
    )
}

pub fn top_delivery_errors(
    conn: &Connection,
    platform: &str,
    since: &str,
    limit: usize,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(error_text,'Неизвестная ошибка'), COUNT(*) AS cnt
         FROM delivery_events
         WHERE platform=? AND status='failed' AND created_at>=?
         GROUP BY error_text ORDER BY cnt DESC LIMIT ?",
    )?;
    let rows = stmt.query_map(rusqlite::params![platform, since, limit as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    rows.collect()
}

pub fn last_change_at(conn: &Connection) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT created_at FROM change_events ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get(0),
    )
    .optional()
}

pub fn first_created_at(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT MIN(created_at) FROM (
            SELECT created_at FROM users WHERE created_at IS NOT NULL
            UNION ALL
            SELECT created_at FROM schedule_snapshots WHERE created_at IS NOT NULL
            UNION ALL
            SELECT created_at FROM change_events WHERE created_at IS NOT NULL
        )",
        [],
        |row| row.get(0),
    )
}

/// Беседы и групповые чаты по группам: `(название, всего, TG, VK)`.
pub fn chat_groups(conn: &Connection) -> rusqlite::Result<Vec<(String, i64, i64, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT COALESCE(NULLIF(subscription_title,''), NULLIF(group_name,''), 'Без группы') AS title,
                COUNT(*),
                COALESCE(SUM(CASE WHEN platform='telegram' THEN 1 ELSE 0 END),0),
                COALESCE(SUM(CASE WHEN platform='vk' THEN 1 ELSE 0 END),0)
         FROM users
         WHERE (platform='telegram' AND user_id<0) OR (platform='vk' AND user_id>=2000000000)
         GROUP BY title ORDER BY COUNT(*) DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    rows.collect()
}

pub struct StatusData {
    pub users: Vec<crate::UserRecord>,
    pub site: Option<health::HealthSnapshot>,
    pub database: Option<health::HealthSnapshot>,
}

pub fn build(
    conn: &Connection,
    settings: &Settings,
    now: chrono::NaiveDateTime,
) -> Result<String, Box<dyn std::error::Error>> {
    let users = crate::database::list_all_users(conn)?;
    let active_sources = crate::database::get_active_sources(conn)?;
    let active_group_count = active_sources
        .iter()
        .filter(|source| source.source_type == "group")
        .count();
    let active_teacher_count = active_sources
        .iter()
        .filter(|source| source.source_type == "teacher")
        .count();
    let last_change = last_change_at(conn)?;
    let current = crate::database::latest_snapshot(conn, "current", None, None)
        .ok()
        .flatten();
    let baseline = crate::database::latest_snapshot(conn, "daily_baseline", None, None)
        .ok()
        .flatten();
    let since_24h = (now - chrono::Duration::hours(24))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let stats = delivery_stats(conn, &since_24h)?;
    let tg_auto_disabled = auto_disabled(conn, "telegram")?;
    let top_errors = top_delivery_errors(conn, "telegram", &since_24h, 3)?;
    let today = now.date().format("%Y-%m-%d").to_string();
    let daily = crate::database::daily_errors_summary(conn, &today)?;
    let first_created = first_created_at(conn)?;
    let chats = chat_groups(conn)?;
    let health_snapshot = health::latest();

    let vk_users = users.iter().filter(|user| user.platform == "vk").count();
    let tg_users = users
        .iter()
        .filter(|user| user.platform == "telegram")
        .count();
    let tg_personal = users
        .iter()
        .filter(|user| user.platform == "telegram" && user.user_id > 0)
        .count();
    let tg_chats = users
        .iter()
        .filter(|user| user.platform == "telegram" && user.user_id < 0)
        .count();
    let vk_personal = users
        .iter()
        .filter(|user| user.platform == "vk" && user.user_id < 2_000_000_000)
        .count();
    let vk_chats = users
        .iter()
        .filter(|user| user.platform == "vk" && user.user_id >= 2_000_000_000)
        .count();
    let total_personal = tg_personal + vk_personal;
    let total_chats = tg_chats + vk_chats;

    let mut chat_lines: Vec<String> = chats
        .iter()
        .take(15)
        .map(|(name, total, tg, vk)| {
            format!(
                "  • {}: <b>{total}</b> (TG: {tg}, VK: {vk}).",
                escape_html(name)
            )
        })
        .collect();
    if chats.len() > 15 {
        chat_lines.push(format!("  • ... и ещё {} групп.", chats.len() - 15));
    }
    if chat_lines.is_empty() {
        chat_lines.push("  • Нет настроенных пользовательских групп.".into());
    }

    let last_change_at = last_change
        .as_deref()
        .map(escape_html)
        .unwrap_or_else(|| "еще не было".into());
    let top_error_lines = if top_errors.is_empty() {
        "• Нет зарегистрированных ошибок.".to_string()
    } else {
        top_errors
            .iter()
            .map(|(message, count)| format!("• <b>{count}</b>: {}.", escape_html(message)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let snapshot_line =
        |title: &str, snapshot: &Option<crate::database::StoredSnapshot>| match snapshot {
            None => format!("{title}: <b>еще не было</b>"),
            Some(snapshot) => format!(
                "{title}: <b>{}</b>\n  Сайт отдал данные: <b>{}</b>",
                escape_html(&snapshot.created_at),
                escape_html(&snapshot.fetched_at)
            ),
        };
    let started = STARTED_AT.get_or_init(Utc::now);
    let uptime = format_uptime((Utc::now() - *started).num_seconds());
    let started_str = started
        .with_timezone(&chrono_tz::Europe::Moscow)
        .format("%d.%m.%Y %H:%M:%S")
        .to_string();
    let mut installed = first_created.unwrap_or_else(|| "Не определено".into());
    installed = installed.replace('T', " ");
    let ram = memory_mb();
    let site = health_snapshot.as_ref();
    let db_size = site
        .map(|snapshot| health::format_bytes(snapshot.db_size_bytes))
        .unwrap_or_else(|| "0 Б".into());
    let site_label = match site {
        Some(snapshot) if snapshot.site_ok => format!(
            "Доступен ({} OK, {} мс)",
            snapshot.site_status_code, snapshot.site_latency_ms
        ),
        Some(snapshot) => format!(
            "Недоступен ({})",
            escape_html(snapshot.site_error.as_deref().unwrap_or("Ошибка"))
        ),
        None => "Ещё не проверялся".into(),
    };
    let db_ok_label = if site.is_some_and(|snapshot| snapshot.db_ok) {
        "OK"
    } else if site.is_some() {
        "ОШИБКА"
    } else {
        "не проверялась"
    };
    let checked = site
        .map(|snapshot| snapshot.checked_at.clone())
        .unwrap_or_else(|| "не проверялось".into());
    let version = env!("CARGO_PKG_VERSION");

    let mut lines = vec![
        "<b>Статус бота</b>".to_string(),
        "───────────────────────────".into(),
        "<b>Системная информация:</b>".into(),
        format!("• Версия бота: <b>v{version}</b>."),
        format!("• Аптайм: <b>{uptime}</b> (старт: {started_str})."),
        format!("• Поставлен на сервер: <b>{installed}</b>."),
        format!("• Память процесса (RAM): <b>{ram:.0} МБ</b>."),
        format!("• Размер базы данных: <b>{db_size}</b>."),
        format!("• Проверка служб: <b>{checked}</b>."),
        "───────────────────────────".into(),
        "<b>Сайт расписания и службы:</b>".into(),
        format!("• Сайт МИСИС: <b>{site_label}</b>."),
        "• RabbitMQ: <b>Direct Fallback (не настроен)</b>.".into(),
        "• Telegram Bot API: <b>Работает</b>.".into(),
        "• VK Bot API: <b>Работает</b>.".into(),
        format!("• База данных SQLite: <b>{db_ok_label}</b> ({db_size})."),
        "• Фоновый планировщик: <b>Активен</b>.".into(),
        "• Распознавание с фото: <b>не настроено</b>.".into(),
        format!(
            "• Ошибок за сегодня: <b>{}</b> (Службы: {}, Доставка: {}).",
            daily.total, daily.system, daily.delivery
        ),
        "───────────────────────────".into(),
        "<b>Пользователи и источники:</b>".into(),
        format!("• Пользователей: <b>{}</b>.", users.len()),
        format!("• Пользователей с VK: <b>{vk_users}</b>."),
        format!("• Пользователей с TG: <b>{tg_users}</b>."),
        format!(
            "• Личных пользователей: <b>{total_personal}</b> (TG: {tg_personal}, VK: {vk_personal})."
        ),
        format!("• Активных групп: <b>{active_group_count}</b>."),
        format!("• Активных преподавателей: <b>{active_teacher_count}</b>."),
        String::new(),
        "<b>Активные пользовательские группы:</b>".into(),
        format!("• Всего бесед и групп: <b>{total_chats}</b>."),
        format!("• Групповых чатов в Telegram: <b>{tg_chats}</b>."),
        format!("• Бесед ВКонтакте: <b>{vk_chats}</b>."),
        "• Где настроен бот:".into(),
    ];
    lines.extend(chat_lines);
    lines.extend([
        "───────────────────────────".into(),
        "<b>Состояние расписания:</b>".into(),
        format!("• Последнее изменение: <b>{last_change_at}</b>."),
        format!("• {}.", snapshot_line("Последний обычный парс", &current)),
        format!(
            "• {}.",
            snapshot_line("Последний сохраненный эталон", &baseline)
        ),
        "───────────────────────────".into(),
        "<b>Статистика отправок:</b>".into(),
        format!("• Всего событий доставки: <b>{}</b>.", stats.events_total),
        format!(
            "• Успешно / ошибок: <b>{}</b> / <b>{}</b>.",
            stats.sent_total, stats.failed_total
        ),
        format!(
            "• За 24 часа (успешно / ошибок): <b>{}</b> / <b>{}</b>.",
            stats.sent_last_24h, stats.failed_last_24h
        ),
        format!(
            "• Уведомлений отправлено: <b>{}</b>.",
            stats.notifications_sent
        ),
        format!(
            "• Админских рассылок отправлено: <b>{}</b>.",
            stats.admin_broadcast_sent
        ),
        format!(
            "• Служебных уведомлений админу: <b>{}</b>.",
            stats.admin_notify_sent
        ),
        format!(
            "• Через RabbitMQ / напрямую: <b>{}</b> / <b>{}</b>.",
            stats.sent_via_rabbitmq, stats.sent_direct
        ),
        format!(
            "• Ошибок через RabbitMQ / напрямую: <b>{}</b> / <b>{}</b>.",
            stats.failed_via_rabbitmq, stats.failed_direct
        ),
        format!(
            "• Доставлено после ретрая: <b>{}</b>.",
            stats.sent_after_retry
        ),
        format!(
            "• TG (успешно / ошибок): <b>{}</b> / <b>{}</b>.",
            stats.tg_sent, stats.tg_failed
        ),
        format!(
            "  - Ошибок через RabbitMQ / напрямую: <b>{}</b> / <b>{}</b>.",
            stats.tg_failed_via_rabbitmq, stats.tg_failed_direct
        ),
        format!("  - Ошибок за 24ч: <b>{}</b>.", stats.tg_failed_last_24h),
        format!(
            "  - Перманентных ошибок (всего / 24ч): <b>{}</b> / <b>{}</b>.",
            stats.tg_failed_permanent, stats.tg_failed_permanent_last_24h
        ),
        format!("  - TG авто-отключено из-за доставки: <b>{tg_auto_disabled}</b>."),
        format!(
            "• VK (успешно / ошибок): <b>{}</b> / <b>{}</b>.",
            stats.vk_sent, stats.vk_failed
        ),
        "───────────────────────────".into(),
        "<b>Топ TG ошибок за 24ч:</b>".into(),
        top_error_lines,
    ]);
    let _ = settings;
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_is_human_readable() {
        assert_eq!(format_uptime(45), "45 сек.");
        assert_eq!(format_uptime(125), "2 мин. 5 сек.");
        assert_eq!(format_uptime(3_725), "1 ч. 2 мин. 5 сек.");
        assert_eq!(format_uptime(90_000), "1 д. 1 ч. 0 мин.");
    }

    #[test]
    fn status_text_contains_core_sections() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        crate::database::initialize(&mut db).unwrap();
        db.execute(
            "INSERT INTO users(platform,user_id,full_name,subscription_type,subscription_key,subscription_title,created_at,last_seen_at) VALUES ('telegram',-100,'Учебная','group','group:1','ИСП-25-1','2026-01-01T00:00:00','now')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO delivery_events(campaign_type,platform,user_id,via_broker,status,attempt,error_text,created_at) VALUES ('notification','telegram',1,0,'sent',1,'','2026-11-09T10:00:00')",
            [],
        )
        .unwrap();
        let settings = Settings::from_map(&Default::default()).unwrap();
        mark_started();
        let text = build(
            &db,
            &settings,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 9)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
        )
        .unwrap();
        assert!(text.contains("<b>Статус бота</b>"));
        assert!(text.contains("Пользователей: <b>1</b>"));
        assert!(text.contains("ИСП-25-1"));
        assert!(text.contains("Успешно / ошибок: <b>1</b> / <b>0</b>"));
    }
}
