//! Приём VK long poll в рабочем процессе: сеть без блокировки SQLite,
//! обработка события в транзакции и сдвиг позиции только после записи ответов.

use chrono::Utc;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashMap;
use tokio::sync::{watch, Mutex};

use crate::{
    config::Settings,
    database,
    group_catalog::{load_groups, GroupCatalog},
    notification::{ApiTransport, DeliveryFailure},
    parser::ScheduleParser,
    search::{load_targets, SearchCatalog},
    telegram_engine::EngineContext,
    telegram_ui::BotAction,
    vk_engine::{VkEngine, VkPrepared},
    vk_poll::{Deduplicator, PollResult, VkLongPoll},
};

#[derive(Clone, Copy)]
enum SchedulePrep {
    Snapshot,
    Variant {
        date: chrono::NaiveDate,
        variant: u8,
    },
}

fn schedule_prep(update: &Value) -> Option<(i64, SchedulePrep)> {
    let message = update
        .get("object")
        .and_then(|object| object.get("message").or(Some(object)))?;
    let peer_id = message.get("peer_id").and_then(Value::as_i64)?;
    let from_id = message.get("from_id").and_then(Value::as_i64)?;
    let actor = if peer_id >= crate::vk_engine::VK_CHAT_PEER_THRESHOLD {
        peer_id
    } else {
        from_id
    };
    let text = message
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let payload = message.get("payload").and_then(Value::as_str);
    let cmd = payload
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .and_then(|value| {
            value
                .get("cmd")
                .and_then(Value::as_str)
                .map(str::to_lowercase)
        });
    let effective = cmd.as_deref().unwrap_or(text.as_str());
    let snapshot = matches!(
        effective,
        "schedule:today"
            | "schedule:tomorrow"
            | "schedule:after"
            | "расписание на сегодня"
            | "расписание сегодня"
            | "сегодня"
            | "расписание на завтра"
            | "расписание завтра"
            | "завтра"
            | "расписание на 2 дня"
            | "послезавтра"
    );
    if snapshot {
        return Some((actor, SchedulePrep::Snapshot));
    }
    for (prefix, variant) in [
        ("числитель на ", 1_u8),
        ("знаменатель на ", 2_u8),
        ("актуальное на ", 0_u8),
    ] {
        if let Some(rest) = text.strip_prefix(prefix) {
            if variant == 0 {
                return None;
            }
            let date = chrono::NaiveDate::parse_from_str(rest.trim(), "%d.%m.%Y").ok()?;
            return Some((actor, SchedulePrep::Variant { date, variant }));
        }
    }
    None
}

fn university_url(user: &crate::UserRecord, parser: &ScheduleParser) -> Option<String> {
    if user.schedule_id.is_some_and(|id| id < 0) {
        return parser.build_schedule_url(user.schedule_id.unwrap()).ok();
    }
    user.subscription_url
        .as_deref()
        .filter(|url| crate::sources::university_kind(url).is_some())
        .map(str::to_string)
}

/// Скачивает снимок подписки и варианты недели до открытия транзакции:
/// сеть не должна держать SQLite.
async fn prepare_schedules(
    db: &Mutex<Connection>,
    settings: &Settings,
    parser: Option<&ScheduleParser>,
    updates: &[Value],
    now: chrono::NaiveDateTime,
) -> HashMap<i64, VkPrepared> {
    let Some(parser) = parser else {
        return HashMap::new();
    };
    let mut requests: HashMap<i64, Vec<SchedulePrep>> = HashMap::new();
    for update in updates {
        if let Some((actor, prep)) = schedule_prep(update) {
            requests.entry(actor).or_default().push(prep);
        }
    }
    if requests.is_empty() {
        return HashMap::new();
    }
    let users: HashMap<i64, crate::UserRecord> = {
        let db = db.lock().await;
        let mut users = HashMap::new();
        for actor in requests.keys() {
            if let Ok(Some(user)) = database::get_user(&db, "vk", *actor) {
                users.insert(*actor, user);
            }
        }
        users
    };
    let Ok(conn) = database::connect_existing(&settings.database_path) else {
        return HashMap::new();
    };
    let mut prepared: HashMap<i64, VkPrepared> = HashMap::new();
    for (actor, preps) in requests {
        let Some(user) = users.get(&actor) else {
            continue;
        };
        let entry = prepared.entry(actor).or_default();
        for prep in preps {
            match prep {
                SchedulePrep::Snapshot => {
                    if let Ok(Some(snapshot)) =
                        crate::snapshot_resolver::resolve(&conn, parser, user, now).await
                    {
                        entry.snapshot = Some(snapshot);
                    }
                }
                SchedulePrep::Variant { date, variant } => {
                    let Some(url) = university_url(user, parser) else {
                        continue;
                    };
                    if let Ok(snapshot) = parser.parse_university_variant(&url, variant, date).await
                    {
                        if let Some(day) = snapshot
                            .days
                            .into_iter()
                            // День варианта недели должен совпадать с датой кнопки.
                            .find(|day| day.date_iso == date.to_string())
                        {
                            entry.variant_days.insert(
                                VkPrepared::variant_key(&date.to_string(), variant as i64),
                                day,
                            );
                        }
                    }
                }
            }
        }
    }
    prepared
}

/// Номер сообщества берётся у самого токена: отдельная настройка не нужна и
/// не может разойтись с ботом, который отвечает пользователям.
pub fn group_id_from(value: &Value) -> Option<i64> {
    value
        .get("id")
        .and_then(Value::as_i64)
        .or_else(|| value.pointer("/0/id").and_then(Value::as_i64))
        .or_else(|| value.pointer("/groups/0/id").and_then(Value::as_i64))
        .or_else(|| value.pointer("/items/0/id").and_then(Value::as_i64))
}

pub async fn resolve_group_id(api: &ApiTransport) -> Result<i64, DeliveryFailure> {
    let response = api
        .send("vk", "groups.getById", &serde_json::json!({}))
        .await?;
    group_id_from(&response).ok_or(DeliveryFailure::InvalidResponse)
}

pub struct VkRuntime {
    pub poll: VkLongPoll,
    pub engine: VkEngine,
    pub dedup: Deduplicator,
}

impl VkRuntime {
    pub fn new(poll: VkLongPoll) -> Self {
        Self {
            poll,
            engine: VkEngine::default(),
            dedup: Deduplicator::new(2000),
        }
    }
}

pub enum VkPollError {
    Transport(DeliveryFailure),
    Checkpoint(std::io::Error),
    Database(rusqlite::Error),
    Handler(Box<dyn std::error::Error>),
}

impl std::fmt::Debug for VkPollError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "Transport({error:?})"),
            Self::Checkpoint(error) => write!(f, "Checkpoint({error})"),
            Self::Database(error) => write!(f, "Database({error})"),
            Self::Handler(error) => write!(f, "Handler({error})"),
        }
    }
}

pub struct VkPollResult {
    pub processed: usize,
    pub history_lost: bool,
}

fn inline_ttl(method: &str) -> f64 {
    if method.starts_with("messages.sendMessageEventAnswer") {
        8.0
    } else {
        86400.0
    }
}

fn enqueue_actions(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    actions: &[BotAction],
    now: f64,
) -> rusqlite::Result<()> {
    for (index, action) in actions.iter().enumerate() {
        let id = format!("vk-{key}:{index}");
        let peer = action
            .payload
            .get("peer_id")
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| format!("{}:{id}", action.method));
        let metadata = serde_json::json!({"campaign_type": "interactive"});
        let mut payload = action.payload.clone();
        if action.method == "messages.send" {
            payload["random_id"] =
                serde_json::json!(crate::notification::vk_random_id(&id, "send"));
        }
        let item = crate::outbox::Delivery {
            id: &id,
            platform: "vk",
            peer: &peer,
            method: &action.method,
            payload: &payload,
            metadata: &metadata,
            ttl: inline_ttl(&action.method),
        };
        crate::outbox::enqueue_in_transaction(tx, &[item], now)?;
    }
    Ok(())
}

/// Сетевой запрос выполняется до захвата общего подключения. Позиция VK
/// сдвигается только после коммита: при сбое события придут повторно.
/// Проверяет право на настройку беседы: нужен администратор или владелец.
/// Ошибка API считается отказом, чтобы чужой участник не перенастроил беседу.
async fn denied_group_setup(api: &ApiTransport, updates: &[Value]) -> Vec<bool> {
    let mut denied = vec![false; updates.len()];
    for (index, update) in updates.iter().enumerate() {
        let Some(message) = update
            .get("object")
            .and_then(|object| object.get("message").or(Some(object)))
        else {
            continue;
        };
        let Some(peer_id) = message.get("peer_id").and_then(Value::as_i64) else {
            continue;
        };
        if peer_id < crate::vk_engine::VK_CHAT_PEER_THRESHOLD {
            continue;
        }
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let setup = matches!(
            text.as_str(),
            "/startgroup"
                | "/group"
                | "startgroup"
                | "group"
                | "настройка группы"
                | "настройки группы"
                | "настроить группу"
                | "группа"
        ) || text.starts_with("/startgroup")
            || text.starts_with("/group ")
            || text.starts_with("startgroup ")
            || text.starts_with("group ")
            || text.starts_with("настройка группы")
            || text.starts_with("настройки группы")
            || text.starts_with("настроить группу")
            || text.starts_with("группа ")
            || text.starts_with("группа:")
            || text.starts_with("группа -")
            || text.starts_with("группа-");
        if !setup {
            continue;
        }
        let Some(from_id) = message.get("from_id").and_then(Value::as_i64) else {
            denied[index] = true;
            continue;
        };
        let allowed = api
            .send(
                "vk",
                "messages.getConversationMembers",
                &serde_json::json!({"peer_id": peer_id}),
            )
            .await
            .ok()
            .and_then(|response| response.get("items").and_then(Value::as_array).cloned())
            .is_some_and(|items| {
                items.iter().any(|item| {
                    item.get("member_id").and_then(Value::as_i64) == Some(from_id)
                        && (item.get("is_admin").and_then(Value::as_bool) == Some(true)
                            || item.get("is_owner").and_then(Value::as_bool) == Some(true))
                })
            });
        denied[index] = !allowed;
    }
    denied
}

pub async fn poll_once(
    runtime: &mut VkRuntime,
    api: &ApiTransport,
    db: &Mutex<Connection>,
    settings: &Settings,
    parser: Option<&ScheduleParser>,
) -> Result<VkPollResult, VkPollError> {
    let batch = runtime
        .poll
        .poll_once(api)
        .await
        .map_err(VkPollError::Transport)?;
    crate::health::mark_vk_ok();
    let (ts, updates) = match batch {
        PollResult::Batch { ts, updates } => (ts, updates),
        PollResult::Refreshed => {
            return Ok(VkPollResult {
                processed: 0,
                history_lost: false,
            })
        }
        PollResult::HistoryLost => {
            return Ok(VkPollResult {
                processed: 0,
                history_lost: true,
            })
        }
    };
    let mut processed = 0;
    if !updates.is_empty() {
        let timezone: chrono_tz::Tz = settings.app_timezone.parse().map_err(|_| {
            VkPollError::Handler(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid APP_TIMEZONE",
            )))
        })?;
        let now = Utc::now();
        let now_naive = now.with_timezone(&timezone).naive_local();
        let now_text = now_naive.format("%Y-%m-%dT%H:%M:%S").to_string();
        let prepared = prepare_schedules(db, settings, parser, &updates, now_naive).await;
        let denied = denied_group_setup(api, &updates).await;
        let mut db = db.lock().await;
        let groups = GroupCatalog::new(load_groups(&db).map_err(VkPollError::Database)?);
        let teachers = load_targets(&db, "teacher").map_err(VkPollError::Database)?;
        let audiences = load_targets(&db, "audience").map_err(VkPollError::Database)?;
        let search = SearchCatalog::new(&teachers, &audiences);
        let snapshots: Vec<_> = database::latest_group_snapshots(&db, "current")
            .map_err(VkPollError::Handler)?
            .into_iter()
            .map(|row| row.content)
            .collect();
        let context = EngineContext {
            settings,
            groups: &groups,
            search: &search,
            group_snapshots: &snapshots,
            now: now_naive,
            timestamp: now.timestamp() as f64,
        };
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(VkPollError::Database)?;
        let mut fresh = Vec::new();
        for (index, update) in updates.iter().enumerate() {
            if runtime.dedup.seen(update) {
                continue;
            }
            let key = crate::vk_poll::dedup_key(update)
                .unwrap_or_else(|| format!("batch-{ts}-{processed}"));
            if denied[index] {
                let peer_id = update
                    .pointer("/object/message/peer_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let action = crate::vk_engine::vk_send_message(
                    peer_id,
                    "Настройка беседы доступна только администраторам беседы или пользователю, добавившему бота.",
                    None,
                );
                enqueue_actions(&tx, &key, &[action], context.timestamp)
                    .map_err(VkPollError::Database)?;
                fresh.push(update.clone());
                processed += 1;
                continue;
            }
            let handled = runtime.engine.handle_with_prepared(
                &tx,
                update,
                &context,
                &now_text,
                update
                    .pointer("/object/message/peer_id")
                    .and_then(Value::as_i64)
                    .map(|peer_id| {
                        if peer_id >= crate::vk_engine::VK_CHAT_PEER_THRESHOLD {
                            peer_id
                        } else {
                            update
                                .pointer("/object/message/from_id")
                                .and_then(Value::as_i64)
                                .unwrap_or(peer_id)
                        }
                    })
                    .and_then(|actor| prepared.get(&actor)),
            );
            let actions = match handled {
                Ok(actions) => actions,
                Err(error) => {
                    if error.downcast_ref::<rusqlite::Error>().is_some() {
                        // Сбой хранилища нельзя подтверждать: повторяем событие.
                        return Err(VkPollError::Handler(error));
                    }
                    let message = error.to_string();
                    eprintln!("VK: ошибка обработки события: {message}");
                    let created = Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string();
                    tx.execute(
                        "INSERT INTO system_errors(component,error_type,message,details,created_at) VALUES ('vk','handler',?,'',?)",
                        rusqlite::params![message, created],
                    )
                    .map_err(VkPollError::Database)?;
                    for admin_id in &settings.admin_telegram_ids {
                        let id = format!("vk-handler-error:{key}:{admin_id}");
                        let payload = serde_json::json!({
                            "chat_id": admin_id,
                            "text": format!(
                                "<b>Ошибка обработки события VK</b>\n\n<code>{}</code>",
                                crate::format::escape_html(&message)
                            ),
                            "parse_mode": "HTML"
                        });
                        let metadata = serde_json::json!({"campaign_type": "admin_notify"});
                        let delivery = crate::outbox::Delivery {
                            id: &id,
                            platform: "telegram",
                            peer: &admin_id.to_string(),
                            method: "sendMessage",
                            payload: &payload,
                            metadata: &metadata,
                            ttl: 86400.0,
                        };
                        crate::outbox::enqueue_in_transaction(&tx, &[delivery], context.timestamp)
                            .map_err(VkPollError::Database)?;
                    }
                    if let Some(admin_id) = settings.admin_vk_id {
                        let id = format!("vk-handler-error:vk:{key}:{admin_id}");
                        let payload = serde_json::json!({
                            "peer_id": admin_id,
                            "message": format!("Ошибка обработки события VK\n\n{message}"),
                            "random_id": context.timestamp as i64,
                        });
                        let metadata = serde_json::json!({"campaign_type": "admin_notify"});
                        let delivery = crate::outbox::Delivery {
                            id: &id,
                            platform: "vk",
                            peer: &admin_id.to_string(),
                            method: "messages.send",
                            payload: &payload,
                            metadata: &metadata,
                            ttl: 86400.0,
                        };
                        crate::outbox::enqueue_in_transaction(&tx, &[delivery], context.timestamp)
                            .map_err(VkPollError::Database)?;
                    }
                    fresh.push(update.clone());
                    processed += 1;
                    continue;
                }
            };
            if let Some(actions) = actions {
                enqueue_actions(&tx, &key, &actions, context.timestamp)
                    .map_err(VkPollError::Database)?;
            }
            fresh.push(update.clone());
            processed += 1;
        }
        tx.commit().map_err(VkPollError::Database)?;
        for update in &fresh {
            runtime.dedup.remember(update);
        }
    }
    runtime
        .poll
        .acknowledge(&ts)
        .map_err(VkPollError::Checkpoint)?;
    Ok(VkPollResult {
        processed,
        history_lost: false,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum VkRuntimeStop {
    Shutdown,
    HandlerFailure,
    StorageFailure,
    Authentication,
    Transport,
}

/// Ошибка обработчика останавливает цикл: событие не подтверждается, а
/// позиция не сдвигается, чтобы его можно было обработать после исправления.
pub async fn run_until_shutdown(
    runtime: &mut VkRuntime,
    api: &ApiTransport,
    db: &Mutex<Connection>,
    settings: &Settings,
    parser: Option<&ScheduleParser>,
    shutdown: &mut watch::Receiver<bool>,
) -> VkRuntimeStop {
    let mut retry_seconds = 1_u64;
    loop {
        if *shutdown.borrow() {
            return VkRuntimeStop::Shutdown;
        }
        let result = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() { return VkRuntimeStop::Shutdown; }
                continue;
            }
            result = poll_once(runtime, api, db, settings, parser) => result,
        };
        let delay = match result {
            Ok(result) => {
                retry_seconds = 1;
                if result.processed == 0 {
                    std::time::Duration::from_millis(250)
                } else {
                    continue;
                }
            }
            Err(VkPollError::Handler(_)) => return VkRuntimeStop::HandlerFailure,
            Err(VkPollError::Checkpoint(_)) | Err(VkPollError::Database(_)) => {
                return VkRuntimeStop::StorageFailure
            }
            // Код 5 — ключ доступа отозван: повтор не поможет, нужен новый токен.
            Err(VkPollError::Transport(DeliveryFailure::Vk { code: 5, .. })) => {
                return VkRuntimeStop::Authentication
            }
            Err(VkPollError::Transport(_)) => {
                let delay = std::time::Duration::from_secs(retry_seconds);
                retry_seconds = retry_seconds.saturating_mul(2).min(60);
                delay
            }
        };
        tokio::select! {
            changed = shutdown.changed() => if changed.is_err() || *shutdown.borrow() { return VkRuntimeStop::Shutdown; },
            _ = tokio::time::sleep(delay) => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn assigns_a_vk_random_id_for_each_delivery() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(crate::outbox::SCHEMA).unwrap();
        let action = crate::vk_engine::vk_send_message(42, "Одинаковый ответ", None);
        let tx = db.transaction().unwrap();
        enqueue_actions(&tx, "first", std::slice::from_ref(&action), 100.0).unwrap();
        enqueue_actions(&tx, "second", &[action], 100.0).unwrap();
        tx.commit().unwrap();

        let random_id = |id| {
            let row = crate::outbox::get(&db, id).unwrap().unwrap();
            let payload: serde_json::Value = serde_json::from_str(&row.payload_json).unwrap();
            payload["random_id"].as_i64().unwrap()
        };
        let first = random_id("vk-first:0");
        let second = random_id("vk-second:0");
        let range = 1..=i64::from(i32::MAX);
        assert!(range.contains(&first));
        assert!(range.contains(&second));
        assert_ne!(first, second);
    }

    #[test]
    fn group_id_is_read_from_every_known_response_shape() {
        assert_eq!(group_id_from(&json!({"id": 1})), Some(1));
        assert_eq!(group_id_from(&json!([{"id": 2}])), Some(2));
        assert_eq!(group_id_from(&json!({"groups": [{"id": 3}]})), Some(3));
        assert_eq!(group_id_from(&json!({"items": [{"id": 4}]})), Some(4));
        assert_eq!(group_id_from(&json!({"error": {"error_code": 5}})), None);
    }

    #[tokio::test]
    async fn chat_group_setup_requires_chat_admin() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for admin in [true, false] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 8192];
                let _ = stream.read(&mut buffer).unwrap();
                let body = if admin {
                    r#"{"response":{"items":[{"member_id":7,"is_admin":true}]}}"#
                } else {
                    r#"{"response":{"items":[{"member_id":7,"is_admin":false}]}}"#
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let base = format!("http://{addr}");
        let api = ApiTransport::new(&base, &base, "".into(), "fake".into(), "5.199").unwrap();
        let update = json!({
            "type": "message_new",
            "object": {"message": {"peer_id": 2_100_000_001_i64, "from_id": 7, "text": "/startgroup"}}
        });
        let first = denied_group_setup(&api, std::slice::from_ref(&update)).await;
        assert_eq!(first, vec![false]);
        let second = denied_group_setup(&api, std::slice::from_ref(&update)).await;
        assert_eq!(second, vec![true]);
        server.join().unwrap();
    }

    #[test]
    fn interactive_answers_expire_quickly() {
        assert_eq!(inline_ttl("messages.sendMessageEventAnswer"), 8.0);
        assert_eq!(inline_ttl("messages.send"), 86400.0);
    }
}
