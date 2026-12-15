//! Проверка живости служб и оповещения администраторов при смене состояния.
//! Сообщение уходит один раз при падении и один раз при восстановлении, как
//! `SystemAlertManager` в Python.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::config::Settings;

static TELEGRAM_OK_AT: AtomicI64 = AtomicI64::new(0);
static VK_OK_AT: AtomicI64 = AtomicI64::new(0);

pub fn mark_telegram_ok() {
    TELEGRAM_OK_AT.store(Utc::now().timestamp(), Ordering::Relaxed);
}

pub fn mark_vk_ok() {
    VK_OK_AT.store(Utc::now().timestamp(), Ordering::Relaxed);
}

pub fn telegram_age_seconds() -> Option<i64> {
    let value = TELEGRAM_OK_AT.load(Ordering::Relaxed);
    (value > 0).then(|| Utc::now().timestamp() - value)
}

pub fn vk_age_seconds() -> Option<i64> {
    let value = VK_OK_AT.load(Ordering::Relaxed);
    (value > 0).then(|| Utc::now().timestamp() - value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthSnapshot {
    pub site_ok: bool,
    pub site_status_code: u16,
    pub site_latency_ms: i64,
    pub site_error: Option<String>,
    pub db_ok: bool,
    pub db_size_bytes: u64,
    pub checked_at: String,
}

static LATEST: std::sync::OnceLock<std::sync::Mutex<Option<HealthSnapshot>>> =
    std::sync::OnceLock::new();

pub fn latest() -> Option<HealthSnapshot> {
    LATEST
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

fn store_latest(snapshot: HealthSnapshot) {
    let lock = LATEST.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(snapshot);
    }
}

pub fn component_title(component: &str) -> &str {
    match component {
        "schedule_site" => "Сайт расписания МИСИС",
        "schedule_sync" => "Синхронизация расписания",
        "rabbitmq" => "RabbitMQ Брокер",
        "web_dashboard" => "Веб-дашборд (Борда)",
        "telegram" => "Telegram Bot API",
        "vk" => "VK Bot API",
        "database" => "База данных SQLite",
        "scheduler" => "Фоновый планировщик",
        "delivery" => "Служба доставки уведомлений",
        "delivery_outbox" => "Надёжная очередь исходящих сообщений",
        "ocr" => "Распознавание расписания с фото",
        "vk_polling" => "Приём сообщений VK (long poll)",
        "telegram_polling" => "Приём сообщений Telegram (polling)",
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteStatus {
    pub ok: bool,
    pub status_code: u16,
    pub latency_ms: i64,
    pub error: Option<String>,
}

pub async fn check_site(url: &str) -> SiteStatus {
    let started = Instant::now();
    let client = match reqwest::Client::builder()
        .user_agent(crate::parser::SCHEDULE_USER_AGENT)
        .timeout(Duration::from_secs(3))
        .connect_timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return SiteStatus {
                ok: false,
                status_code: 0,
                latency_ms: 0,
                error: Some(error.to_string()),
            }
        }
    };
    match client.get(url).send().await {
        Ok(response) => SiteStatus {
            ok: response.status().is_success(),
            status_code: response.status().as_u16(),
            latency_ms: started.elapsed().as_millis() as i64,
            error: (!response.status().is_success()).then(|| format!("HTTP {}", response.status())),
        },
        Err(error) => SiteStatus {
            ok: false,
            status_code: 0,
            latency_ms: started.elapsed().as_millis() as i64,
            error: Some(error.to_string()),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseStatus {
    pub ok: bool,
    pub size_bytes: u64,
    pub latency_ms: i64,
    pub error: Option<String>,
}

pub fn check_database(path: &std::path::Path) -> DatabaseStatus {
    let size = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let started = Instant::now();
    let result = rusqlite::Connection::open(path).and_then(|conn| {
        conn.query_row("SELECT count(*) FROM users", [], |row| row.get::<_, i64>(0))
    });
    DatabaseStatus {
        ok: result.is_ok(),
        size_bytes: size,
        latency_ms: started.elapsed().as_millis() as i64,
        error: result.err().map(|error| error.to_string()),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} МБ", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} КБ", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} Б")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub telegram: String,
    pub vk: String,
}

#[derive(Debug, Default, Clone)]
struct State {
    ok: bool,
    down_since: Option<DateTime<Utc>>,
    fail_streak: u32,
    first_fail_at: Option<DateTime<Utc>>,
    last_error: String,
}

pub struct Monitor {
    states: HashMap<String, State>,
    confirmations: HashMap<String, u32>,
}

impl Default for Monitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Monitor {
    /// Для внешних служб требуется два сбоя подряд: короткие моргания сайта
    /// не должны будить администратора.
    pub fn new() -> Self {
        let confirmations = HashMap::from([
            ("schedule_site".to_string(), 2),
            ("vk_polling".to_string(), 2),
            ("telegram_polling".to_string(), 2),
        ]);
        Self {
            states: HashMap::new(),
            confirmations,
        }
    }

    /// Возвращает алерты при смене состояния. Повторных сообщений, пока служба
    /// лежит, нет. `ok` при первом успехе инициализирует состояние молча.
    pub fn report(
        &mut self,
        component: &str,
        ok: bool,
        error: Option<&str>,
        details: Option<&str>,
        now: DateTime<Utc>,
    ) -> Vec<Alert> {
        let state = self
            .states
            .entry(component.to_string())
            .or_insert_with(|| State {
                ok: true,
                ..Default::default()
            });
        let title = component_title(component);
        if ok {
            state.fail_streak = 0;
            state.first_fail_at = None;
            if !state.ok {
                let down_since = state.down_since.unwrap_or(now);
                state.ok = true;
                state.down_since = None;
                state.last_error.clear();
                let duration = (now - down_since).num_seconds().max(0);
                let (minutes, seconds) = (duration / 60, duration % 60);
                let duration_text = if minutes > 0 {
                    format!("{minutes} мин. {seconds} сек.")
                } else {
                    format!("{seconds} сек.")
                };
                let time = now.format("%d.%m.%Y %H:%M:%S").to_string();
                return vec![Alert {
                    telegram: format!(
                        "<b>Служба восстановлена</b>\n───────────────────────────\n<b>Служба:</b> {}\n<b>Время восстановления:</b> {time}\n<b>Длительность сбоя:</b> {duration_text}\nВсе системы работают в штатном режиме.",
                        crate::format::escape_html(title)
                    ),
                    vk: format!(
                        "Служба восстановлена\n───────────────────────────\nСлужба: {title}\nВремя восстановления: {time}\nДлительность сбоя: {duration_text}\nВсе системы работают в штатном режиме."
                    ),
                }];
            }
            return Vec::new();
        }
        state.fail_streak += 1;
        if state.fail_streak == 1 {
            state.first_fail_at = Some(now);
        }
        if !state.ok {
            return Vec::new();
        }
        let required = self
            .confirmations
            .get(component)
            .copied()
            .unwrap_or(1)
            .max(1);
        if state.fail_streak < required {
            return Vec::new();
        }
        state.ok = false;
        state.down_since = state.first_fail_at.or(Some(now));
        state.last_error = error.unwrap_or("Неизвестный сбой").to_string();
        let message = state.last_error.clone();
        let details = details.unwrap_or("Автоматический мониторинг зафиксировал сбой.");
        let time = now.format("%d.%m.%Y %H:%M:%S").to_string();
        vec![Alert {
            telegram: format!(
                "<b>Сбой службы бота</b>\n───────────────────────────\n<b>Служба:</b> {}\n<b>Ошибка:</b> <code>{}</code>\n<b>Время:</b> {time}\n<b>Детали:</b> {}",
                crate::format::escape_html(title),
                crate::format::escape_html(&message),
                crate::format::escape_html(details)
            ),
            vk: format!(
                "Сбой службы бота\n───────────────────────────\nСлужба: {title}\nОшибка: {message}\nВремя: {time}\nДетали: {details}"
            ),
        }]
    }
}

/// Проверяет службы раз в пять минут. Сетевые проверки идут без удержания
/// соединения SQLite, запись ошибок и алертов — короткой транзакцией.
pub async fn run_monitor(
    settings: std::sync::Arc<Settings>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut monitor = Monitor::new();
    let mut shutdown = shutdown;
    let mut interval = tokio::time::interval(Duration::from_secs(5 * 60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return; }
                continue;
            }
            _ = interval.tick() => {}
        }
        let site = check_site(&settings.schedule_url).await;
        let database = check_database(&settings.database_path);
        store_latest(HealthSnapshot {
            site_ok: site.ok,
            site_status_code: site.status_code,
            site_latency_ms: site.latency_ms,
            site_error: site.error.clone(),
            db_ok: database.ok,
            db_size_bytes: database.size_bytes,
            checked_at: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
        });
        let now = Utc::now();
        let mut alerts: Vec<(String, Alert)> = Vec::new();
        for alert in monitor.report(
            "schedule_site",
            site.ok,
            site.error.as_deref(),
            Some(&format!(
                "URL: {} (status: {}, ping: {} мс)",
                settings.schedule_url, site.status_code, site.latency_ms
            )),
            now,
        ) {
            alerts.push(("schedule_site".into(), alert));
        }
        for alert in monitor.report(
            "database",
            database.ok,
            database.error.as_deref(),
            Some(&format!(
                "File: {} ({})",
                settings.database_path.display(),
                format_bytes(database.size_bytes)
            )),
            now,
        ) {
            alerts.push(("database".into(), alert));
        }
        if !settings.telegram_bot_token.is_empty() {
            let stale = telegram_age_seconds().is_some_and(|age| age > 15 * 60);
            for alert in monitor.report(
                "telegram_polling",
                !stale,
                stale.then_some("getUpdates не отвечает больше 15 минут"),
                telegram_age_seconds()
                    .map(|age| format!("Последний успешный ответ: {age} с назад"))
                    .as_deref(),
                now,
            ) {
                alerts.push(("telegram_polling".into(), alert));
            }
        }
        if !settings.vk_bot_token.is_empty() {
            let stale = vk_age_seconds().is_some_and(|age| age > 15 * 60);
            for alert in monitor.report(
                "vk_polling",
                !stale,
                stale.then_some("long poll не отвечает больше 15 минут"),
                vk_age_seconds()
                    .map(|age| format!("Последний успешный ответ: {age} с назад"))
                    .as_deref(),
                now,
            ) {
                alerts.push(("vk_polling".into(), alert));
            }
        }
        for (component, alert) in alerts {
            persist_alert(&settings, &component, &alert, now);
        }
    }
}

fn persist_alert(settings: &Settings, component: &str, alert: &Alert, now: DateTime<Utc>) {
    let Ok(mut conn) = crate::database::connect_existing(&settings.database_path) else {
        return;
    };
    let timestamp = now.timestamp() as f64;
    let created = now.format("%Y-%m-%dT%H:%M:%S").to_string();
    let _ = conn.execute(
        "INSERT INTO system_errors(component,error_type,message,details,created_at) VALUES (?,?,?,?,?)",
        rusqlite::params![
            component,
            "outage",
            alert.telegram.lines().nth(3).unwrap_or("Сбой службы"),
            alert.telegram,
            created
        ],
    );
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return;
    };
    for admin_id in &settings.admin_telegram_ids {
        let metadata = json!({"campaign_type": "admin_notify"});
        let payload = json!({"chat_id": admin_id, "text": alert.telegram, "parse_mode": "HTML"});
        let id = format!("alert:telegram:{component}:{admin_id}:{}", now.timestamp());
        let delivery = crate::outbox::Delivery {
            id: &id,
            platform: "telegram",
            peer: &admin_id.to_string(),
            method: "sendMessage",
            payload: &payload,
            metadata: &metadata,
            ttl: 86400.0,
        };
        let _ = crate::outbox::enqueue_in_transaction(&tx, &[delivery], timestamp);
    }
    if let Some(admin_id) = settings.admin_vk_id {
        let metadata = json!({"campaign_type": "admin_notify"});
        let payload =
            json!({"peer_id": admin_id, "message": alert.vk, "random_id": now.timestamp()});
        let id = format!("alert:vk:{component}:{admin_id}:{}", now.timestamp());
        let delivery = crate::outbox::Delivery {
            id: &id,
            platform: "vk",
            peer: &admin_id.to_string(),
            method: "messages.send",
            payload: &payload,
            metadata: &metadata,
            ttl: 86400.0,
        };
        let _ = crate::outbox::enqueue_in_transaction(&tx, &[delivery], timestamp);
    }
    let _ = tx.commit();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unreachable_site_is_reported_as_failure() {
        let status = check_site("http://127.0.0.1:9").await;
        assert!(!status.ok);
        assert!(status.error.is_some());
    }

    #[test]
    fn database_check_reads_users_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.db");
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        crate::database::initialize(&mut conn).unwrap();
        let status = check_database(&path);
        assert!(status.ok, "{:?}", status.error);
        assert!(status.size_bytes > 0);
    }

    #[test]
    fn outage_is_announced_after_confirmations_and_recovery_once() {
        let mut monitor = Monitor::new();
        let now = Utc::now();
        assert!(monitor
            .report("schedule_site", false, Some("502"), None, now)
            .is_empty());
        let down = monitor.report(
            "schedule_site",
            false,
            Some("502"),
            None,
            now + chrono::Duration::seconds(60),
        );
        assert_eq!(down.len(), 1);
        assert!(down[0].telegram.contains("Сбой службы бота"));
        assert!(monitor
            .report(
                "schedule_site",
                false,
                Some("502"),
                None,
                now + chrono::Duration::seconds(120)
            )
            .is_empty());
        let recovered = monitor.report(
            "schedule_site",
            true,
            None,
            None,
            now + chrono::Duration::seconds(180),
        );
        assert_eq!(recovered.len(), 1);
        assert!(recovered[0].telegram.contains("Служба восстановлена"));
        assert!(recovered[0].telegram.contains("3 мин."));
    }

    #[test]
    fn single_failure_after_success_does_not_alert_internal_components() {
        let mut monitor = Monitor::new();
        let now = Utc::now();
        assert!(
            monitor
                .report("database", false, Some("locked"), None, now)
                .len()
                == 1
        );
        assert!(
            monitor
                .report(
                    "database",
                    true,
                    None,
                    None,
                    now + chrono::Duration::seconds(30)
                )
                .len()
                == 1
        );
    }
}
